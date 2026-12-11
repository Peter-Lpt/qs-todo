//! 调度器热生效测试（ADR-0016 §5）：间隔从 local.db 设置读，改完不重启即变。
//!
//! 不访问外网：本地 mock GitLab；手动首轮拉取先种下 cursor，后台只续跑它。

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{MockResponse, MockServer};
use qs_serve::api::{Shared, StubState};
use qs_serve::{poller, scheduler};
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::settings as store_settings;
use qs_store::sources as store_sources;
use serde_json::json;

/// 任意一页 issue（有 `updated_at`，cursor 可以前进）。
const GITLAB_PAGE: &str = r#"[
  {"id": 101, "iid": 1, "title": "Fix login", "description": null,
   "state": "opened", "web_url": "https://gitlab.example.com/g/p/-/issues/1",
   "updated_at": "2026-12-01T10:00:00.000Z", "project_id": 3,
   "author": {"username": "alice"}, "labels": [], "assignees": [], "due_date": null}
]"#;

fn gitlab_mock() -> MockServer {
    MockServer::start(|request| {
        if request.path.starts_with("/api/v4/projects/") && request.path.ends_with("/issues") {
            return MockResponse::json(200, GITLAB_PAGE);
        }
        MockResponse::json(404, r#"{"message":"not found"}"#)
    })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-scheduler-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

fn issues_requests(server: &MockServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.path.ends_with("/issues"))
        .count()
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if check() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn poll_interval_hot_reloads_from_settings() {
    let server = gitlab_mock();
    let dir = temp_dir("hot");
    let qs_path = dir.join("qs.db");
    let local_path = dir.join("local.db");
    let db = Db::open(&qs_path).expect("open qs");
    migrate_qs(&db).expect("migrate qs");
    let local = Db::open(&local_path).expect("open local");
    migrate_local(&local).expect("migrate local");

    // 注册可拉取源（真 adapter + mock base_url）。
    let schema = qs_integrations::builtin_catalog()
        .get("gitlab")
        .expect("gitlab plugin")
        .schema()
        .clone();
    store_sources::create(
        &local,
        &json!({
            "id": "gitlab:hot",
            "kind": "gitlab",
            "name": "GitLab hot",
            "config_schema": schema,
            "config": { "base_url": server.url(), "project_id": "g/p" },
            "credentials": { "token": "good-token" },
            "enabled": true,
        }),
        &dir,
    )
    .expect("create source");

    // 手动首轮：种下 cursor（后台只续跑已经有 cursor 的源）。
    let shared: Shared = Arc::new(Mutex::new(StubState {
        db: Some(db),
        local_db: Some(local),
        data_dir: Some(dir.clone()),
        ..StubState::default()
    }));
    poller::poll_source(&shared, "gitlab:hot").expect("manual first poll");
    assert_eq!(issues_requests(&server), 1, "手动首轮只拉一页");

    // 控制连接：测试线程里改设置，调度线程另开连接读。
    let control = Db::open(&local_path).expect("control local");

    // 默认关闭：线程起来后不应发请求。
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let dir = dir.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let db = Db::open(dir.join("qs.db")).expect("worker qs");
            let local = Db::open(dir.join("local.db")).expect("worker local");
            scheduler::run(&db, &local, &dir, &stop);
        })
    };
    thread::sleep(Duration::from_millis(1_200));
    assert_eq!(issues_requests(&server), 1, "关闭时不应后台拉取");

    // 开启 1s：几秒内应连续拉取。
    store_settings::update(&control, &json!({ "poll_interval_seconds": 1 })).expect("enable 1s");
    assert!(
        wait_until(Duration::from_secs(8), || issues_requests(&server) >= 2),
        "开启后应按 1s 间隔拉取"
    );
    let after_first = issues_requests(&server);
    thread::sleep(Duration::from_millis(1_600));
    assert!(
        issues_requests(&server) > after_first,
        "1s 间隔应持续拉取（{} -> {}）",
        after_first,
        issues_requests(&server)
    );

    // 状态时间被后台轮询刷新（GUI「上次拉取」数据源）。
    let status = {
        let reader = Db::open(&local_path).expect("reader local");
        store_sources::get(&reader, "gitlab:hot")
            .expect("get")
            .expect("source")["status"]
            .clone()
    };
    let polled_at = status["last_polled_at"].as_str().expect("last_polled_at");
    let age = qs_core::time::parse_ts(polled_at).expect("parse ts");
    assert!(
        (qs_core::time::now() - age).whole_seconds().abs() < 60,
        "last_polled_at 应是最近的：{status}"
    );

    // 关闭：落定后不再拉取（不再有新的 /issues 请求）。
    store_settings::update(&control, &json!({ "poll_interval_seconds": 0 })).expect("disable");
    thread::sleep(Duration::from_millis(2_000));
    let stopped_at = issues_requests(&server);
    thread::sleep(Duration::from_millis(2_000));
    assert_eq!(
        issues_requests(&server),
        stopped_at,
        "关闭后不应继续拉取（{} 次）",
        stopped_at
    );

    // 再开启：关闭时的 5s 等待结束后应恢复（热生效，双向）。
    store_settings::update(&control, &json!({ "poll_interval_seconds": 1 })).expect("re-enable 1s");
    assert!(
        wait_until(Duration::from_secs(8), || issues_requests(&server)
            > stopped_at),
        "重新开启后应在 5s 等待期内恢复拉取"
    );

    stop.store(true, Ordering::SeqCst);
    worker.join().expect("scheduler thread");

    let _ = std::fs::remove_dir_all(&dir);
}
