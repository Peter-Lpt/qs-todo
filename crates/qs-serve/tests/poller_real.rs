//! 适配层 ↔ 内核接线测试（ADR-0016）：`poller` 的 test/poll 走真库 + 本地 mock GitLab。
//!
//! 不访问外网、不需要真实凭据：mock server 用 `tests/common` 的手写 `TcpListener`。

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{MockResponse, MockServer};
use serde_json::{Value, json};

use qs_core::ErrorCode;
use qs_serve::api::{Shared, StubState};
use qs_serve::poller;
use qs_store::Db;
use qs_store::ingest::read_cursor;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::mutation::Mutations;
use qs_store::sources as store_sources;

/// 一页两条 issue（id 101/102），带 `x-next-page: 2`。
const GITLAB_PAGE_1: &str = r#"[
  {"id": 101, "iid": 1, "title": "Fix login", "description": "login broken",
   "state": "opened", "web_url": "https://gitlab.example.com/g/p/-/issues/1",
   "updated_at": "2026-12-01T10:00:00.000Z", "project_id": 3,
   "author": {"username": "alice"}, "labels": ["bug"], "assignees": [], "due_date": null},
  {"id": 102, "iid": 2, "title": "Add retry", "description": null,
   "state": "opened", "web_url": "https://gitlab.example.com/g/p/-/issues/2",
   "updated_at": "2026-12-02T10:00:00.000Z", "project_id": 3,
   "author": {"username": "bob"}, "labels": [], "assignees": [], "due_date": null}
]"#;

/// 第二页：102 是上一页的重复（用于验证 `(source, external_id)` 去重），103 是新增。
const GITLAB_PAGE_2: &str = r#"[
  {"id": 102, "iid": 2, "title": "Add retry", "description": null,
   "state": "opened", "web_url": "https://gitlab.example.com/g/p/-/issues/2",
   "updated_at": "2026-12-02T10:00:00.000Z", "project_id": 3,
   "author": {"username": "bob"}, "labels": [], "assignees": [], "due_date": null},
  {"id": 103, "iid": 3, "title": "Ship it", "description": null,
   "state": "opened", "web_url": "https://gitlab.example.com/g/p/-/issues/3",
   "updated_at": "2026-12-03T10:00:00.000Z", "project_id": 3,
   "author": {"username": "carol"}, "labels": ["chore"], "assignees": [], "due_date": null}
]"#;

fn gitlab_mock() -> MockServer {
    MockServer::start(|request| {
        // 坏 token 对所有端点都 401（GitLab 的真实行为）；好 token 才走脚本。
        if request.header("private-token") == Some("bad-token") {
            return MockResponse::json(401, r#"{"message":"401 Unauthorized"}"#);
        }
        if request.path == "/api/v4/user" {
            return MockResponse::json(200, r#"{"id":7,"username":"alice","name":"Alice"}"#);
        }
        if request.path.starts_with("/api/v4/projects/") && request.path.ends_with("/issues") {
            return match request.query("page") {
                Some("2") => MockResponse::json(200, GITLAB_PAGE_2),
                _ => MockResponse::json(200, GITLAB_PAGE_1).with_header("x-next-page", "2"),
            };
        }
        MockResponse::json(404, r#"{"message":"not found"}"#)
    })
}

fn gitlab_config(server: &MockServer, project: &str) -> Value {
    json!({ "base_url": server.url(), "project_id": project })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-poller-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

/// 真库 fixture：内存连接持有在 `StubState` 里；断言时另开连接读同一文件（WAL）。
struct Fixture {
    shared: Shared,
    data_dir: PathBuf,
    qs_path: PathBuf,
    local_path: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let data_dir = temp_dir(tag);
        let qs_path = data_dir.join("qs.db");
        let local_path = data_dir.join("local.db");
        let db = Db::open(&qs_path).expect("open qs");
        migrate_qs(&db).expect("migrate qs");
        let local = Db::open(&local_path).expect("open local");
        migrate_local(&local).expect("migrate local");
        let shared = Arc::new(Mutex::new(StubState {
            db: Some(db),
            local_db: Some(local),
            data_dir: Some(data_dir.clone()),
            ..StubState::default()
        }));
        Self {
            shared,
            data_dir,
            qs_path,
            local_path,
        }
    }

    fn add_source(&self, id: &str, kind: &str, config: Value, credentials: Option<Value>) {
        let schema = qs_integrations::builtin_catalog()
            .get(kind)
            .map(|plugin| plugin.schema().clone())
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        // 模拟服务端建源：locator/secret 拆到机器层，项目层只留普通配置。
        let (config, machine, split_credential) =
            qs_serve::integrations::split_config(Some(&schema), &config, credentials.as_ref(), id);
        if let Some(machine) = machine.as_object().filter(|values| !values.is_empty()) {
            qs_serve::integrations::update_machine_values(
                &self.data_dir,
                id,
                &Value::Object(machine.clone()),
            )
            .expect("machine values");
        }
        let credentials = split_credential.or(credentials);
        let mut body = json!({
            "id": id,
            "kind": kind,
            "name": id,
            "config_schema": schema,
            "config": config,
            "enabled": true,
        });
        if let Some(credentials) = credentials {
            body["credentials"] = credentials;
        }
        let state = self.shared.lock().expect("shared lock");
        let local = state.local_db.as_ref().expect("local db");
        store_sources::create(local, &body, &self.data_dir).expect("create source");
    }

    fn source(&self, id: &str) -> Value {
        let db = Db::open(&self.local_path).expect("reopen local");
        store_sources::get(&db, id)
            .expect("get source")
            .expect("source exists")
    }

    fn cursor(&self, id: &str) -> Option<String> {
        let db = Db::open(&self.local_path).expect("reopen local");
        read_cursor(&db, id).expect("read cursor")
    }

    fn item_count(&self) -> i64 {
        let db = Db::open(&self.qs_path).expect("reopen qs");
        db.conn()
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .expect("count items")
    }
}

#[test]
fn gitlab_test_connection_ok_and_401() {
    let server = gitlab_mock();
    let fixture = Fixture::new("test-conn");

    fixture.add_source(
        "gitlab:ok",
        "gitlab",
        gitlab_config(&server, "g/p"),
        Some(json!({ "token": "good-token" })),
    );
    let outcome = poller::test_source(&fixture.shared, "gitlab:ok").expect("structured outcome");
    assert_eq!(outcome["version"], json!("qs.source_test.v1"));
    assert_eq!(outcome["ok"], json!(true), "{outcome}");
    assert_eq!(outcome["state"], json!("ok"));
    assert!(outcome["latency_ms"].is_number(), "{outcome}");
    assert_eq!(fixture.source("gitlab:ok")["status"]["state"], json!("ok"));
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.path == "/api/v4/user"
                && request.header("private-token") == Some("good-token")),
        "测连应请求 /api/v4/user 并带 PRIVATE-TOKEN"
    );

    fixture.add_source(
        "gitlab:bad",
        "gitlab",
        gitlab_config(&server, "g/p"),
        Some(json!({ "token": "bad-token" })),
    );
    let outcome = poller::test_source(&fixture.shared, "gitlab:bad").expect("structured outcome");
    assert_eq!(outcome["ok"], json!(false), "{outcome}");
    assert_eq!(outcome["state"], json!("needs_auth"));
    assert_eq!(outcome["error"]["code"], json!("needs_auth"));
    assert!(
        !outcome.to_string().contains("bad-token"),
        "响应不得回显凭据"
    );
    assert_eq!(
        fixture.source("gitlab:bad")["status"]["state"],
        json!("needs_auth")
    );
}

#[test]
fn gitlab_poll_two_pages_dedupes_and_saves_cursor() {
    let server = gitlab_mock();
    let fixture = Fixture::new("poll-pages");
    fixture.add_source(
        "gitlab:demo",
        "gitlab",
        gitlab_config(&server, "g/p"),
        Some(json!({ "token": "good-token" })),
    );

    let first = poller::poll_source(&fixture.shared, "gitlab:demo").expect("poll page 1");
    assert_eq!(first["polled"], json!(2), "{first}");
    assert_eq!(first["ingested"], json!(2), "{first}");
    assert_eq!(first["dropped"], json!(0), "{first}");
    assert_eq!(first["cursor_saved"], json!(true), "{first}");
    let first_cursor = first["next_cursor"].as_str().expect("cursor").to_owned();
    assert_eq!(fixture.item_count(), 2);
    assert_eq!(fixture.cursor("gitlab:demo"), Some(first_cursor));

    let second = poller::poll_source(&fixture.shared, "gitlab:demo").expect("poll page 2");
    assert_eq!(second["polled"], json!(2), "{second}");
    assert_eq!(
        second["ingested"],
        json!(1),
        "同 external_id 应去重: {second}"
    );
    assert_eq!(second["cursor_saved"], json!(true), "{second}");
    assert_eq!(fixture.item_count(), 3);
    assert_eq!(
        fixture.source("gitlab:demo")["status"]["state"],
        json!("ok")
    );

    let requests = server.requests();
    let pages: Vec<&str> = requests
        .iter()
        .filter(|request| request.path.ends_with("/issues"))
        .filter_map(|request| request.query("page"))
        .collect();
    assert_eq!(pages, vec!["1", "2"], "两页应按 cursor 顺序请求");
    let headers: Vec<&str> = requests
        .iter()
        .filter(|request| request.path.ends_with("/issues"))
        .filter_map(|request| request.header("private-token"))
        .collect();
    assert!(
        headers.iter().all(|token| *token == "good-token"),
        "{headers:?}"
    );
}

#[test]
fn bridge_poll_reports_missing_cli_as_config_error() {
    let fixture = Fixture::new("bridge-missing");
    fixture.add_source(
        "pif:missing",
        "pif",
        json!({ "aws_pif_script": "/nonexistent/aws.py", "python": "python3" }),
        None,
    );

    let error = poller::poll_source(&fixture.shared, "pif:missing").expect_err("missing cli");
    assert_eq!(error.into_qs_error().code, ErrorCode::InvalidConfig);
    // status.state 记的是失败类别（FailureKind::Config → "config_error"），不是笼统 error。
    assert_eq!(
        fixture.source("pif:missing")["status"]["state"],
        json!("config_error")
    );

    // 测连也走结构化失败（不 panic、不假装成功）。
    let tested = poller::test_source(&fixture.shared, "pif:missing").expect("structured outcome");
    assert_eq!(tested["ok"], json!(false), "{tested}");
}

#[test]
fn unknown_kind_and_missing_source_are_not_found() {
    let fixture = Fixture::new("unknown");
    fixture.add_source("custom:demo", "custom", json!({}), None);

    let error = poller::poll_source(&fixture.shared, "custom:demo").expect_err("no adapter");
    assert_eq!(error.into_qs_error().code, ErrorCode::NotFound);
    let error = poller::test_source(&fixture.shared, "custom:demo").expect_err("no adapter");
    assert_eq!(error.into_qs_error().code, ErrorCode::NotFound);

    let error = poller::poll_source(&fixture.shared, "missing").expect_err("missing source");
    assert_eq!(error.into_qs_error().code, ErrorCode::NotFound);
}

#[test]
fn gitlab_poll_401_marks_needs_auth() {
    let server = gitlab_mock();
    let fixture = Fixture::new("poll-401");
    fixture.add_source(
        "gitlab:bad",
        "gitlab",
        gitlab_config(&server, "g/p"),
        Some(json!({ "token": "bad-token" })),
    );

    let error = poller::poll_source(&fixture.shared, "gitlab:bad").expect_err("401");
    assert_eq!(error.into_qs_error().code, ErrorCode::Unauthorized);

    let status = fixture.source("gitlab:bad")["status"].clone();
    assert_eq!(status["state"], json!("needs_auth"), "{status}");
    assert_eq!(
        status["last_error"]["code"],
        json!("needs_auth"),
        "{status}"
    );
    assert_eq!(fixture.item_count(), 0);
    assert_eq!(fixture.cursor("gitlab:bad"), None);
}

#[test]
fn poll_enabled_once_skips_sources_without_cursor() {
    let server = gitlab_mock();
    let fixture = Fixture::new("bg-scan");
    fixture.add_source(
        "gitlab:demo",
        "gitlab",
        gitlab_config(&server, "g/p"),
        Some(json!({ "token": "good-token" })),
    );
    // 桥接源：配置合法即可（这里只验证「无 cursor 不自动拉」，不会真执行 CLI）。
    fixture.add_source(
        "pif:default",
        "pif",
        json!({ "python": "python3", "aws_pif_script": "/nonexistent/aws.py" }),
        None,
    );

    // 首轮扫描：还没有 cursor，后台不擅自发起全量拉取。
    let scanned = {
        let state = fixture.shared.lock().expect("shared lock");
        let db = state.db.as_ref().expect("qs db");
        let local = state.local_db.as_ref().expect("local db");
        poller::poll_enabled_once(db, local, &fixture.data_dir)
    };
    assert!(scanned.is_empty(), "{scanned:?}");

    // 用户手动拉过一页后，后台只续跑这个有 cursor 的源。
    poller::poll_source(&fixture.shared, "gitlab:demo").expect("manual first poll");
    let scanned = {
        let state = fixture.shared.lock().expect("shared lock");
        let db = state.db.as_ref().expect("qs db");
        let local = state.local_db.as_ref().expect("local db");
        poller::poll_enabled_once(db, local, &fixture.data_dir)
    };
    assert_eq!(scanned.len(), 1, "{scanned:?}");
    assert_eq!(scanned[0].0, "gitlab:demo");
    assert!(scanned[0].1.is_ok(), "{scanned:?}");
}

/// 单条已关闭 issue：对账必须写领域库、幂等、且用户手改过的任务不被覆盖。
const GITLAB_CLOSED: &str = r#"[
  {"id": 501, "iid": 7, "title": "Fix crash", "description": null,
   "state": "closed", "web_url": "https://gitlab.example.com/g/p/-/issues/7",
   "updated_at": "2026-12-04T10:00:00.000Z", "project_id": 3,
   "author": {"username": "alice"}, "labels": [], "assignees": [], "due_date": null}
]"#;

fn closed_mock() -> MockServer {
    MockServer::start(|request| {
        if request.path == "/api/v4/user" {
            return MockResponse::json(200, r#"{"id":7,"username":"alice","name":"Alice"}"#);
        }
        if request.path.starts_with("/api/v4/projects/") && request.path.ends_with("/issues") {
            return MockResponse::json(200, GITLAB_CLOSED);
        }
        MockResponse::json(404, r#"{"message":"not found"}"#)
    })
}

fn seed_linked_task(fixture: &Fixture, task_id: &str, external_id: &str) {
    let db = Db::open(&fixture.qs_path).expect("open qs");
    let ops = vec![json!({
        "op": "task.create",
        "id": task_id,
        "title": "外部已解决的 bug",
        "source_id": "gitlab:demo",
        "external_id": external_id,
    })];
    Mutations::new(&db, "test")
        .apply("m-link", &ops, false)
        .expect("create linked task");
}

fn task_status(fixture: &Fixture, task_id: &str) -> (String, Option<String>) {
    let db = Db::open(&fixture.qs_path).expect("open qs");
    db.conn()
        .query_row(
            "SELECT status, done_source FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read task")
}

#[test]
fn poll_reconciles_closed_item_once_and_keeps_status_ok() {
    let server = closed_mock();
    let fixture = Fixture::new("poll-reconcile");
    let mut config = gitlab_config(&server, "g/p");
    config["reconcile_mode"] = json!("complete");
    fixture.add_source(
        "gitlab:demo",
        "gitlab",
        config,
        Some(json!({ "token": "good-token" })),
    );
    seed_linked_task(&fixture, "t1", "501");

    let first = poller::poll_source(&fixture.shared, "gitlab:demo").expect("first poll");
    assert_eq!(
        first["reconciled"][0]["outcome"],
        json!("applied"),
        "{first}"
    );
    assert_eq!(
        first["reconcile_errors"],
        json!([]),
        "对账不能因库/权限错误静默失败: {first}"
    );
    assert_eq!(
        task_status(&fixture, "t1"),
        ("done".to_owned(), Some("sync".to_owned())),
        "外部关闭应写回完成（done_source=sync）"
    );
    assert_eq!(
        fixture.source("gitlab:demo")["status"]["state"],
        json!("ok")
    );

    let second = poller::poll_source(&fixture.shared, "gitlab:demo").expect("second poll");
    assert_eq!(
        second["reconciled"][0]["outcome"],
        json!("already_done"),
        "重复拉取必须幂等: {second}"
    );
}

#[test]
fn poll_reconcile_skips_task_modified_after_link() {
    let server = closed_mock();
    let fixture = Fixture::new("poll-reconcile-guard");
    let mut config = gitlab_config(&server, "g/p");
    config["reconcile_mode"] = json!("complete");
    fixture.add_source(
        "gitlab:demo",
        "gitlab",
        config,
        Some(json!({ "token": "good-token" })),
    );
    seed_linked_task(&fixture, "t2", "501");
    // 用户在本地改过标题：should guard 生效（默认 user_modified）。
    {
        let db = Db::open(&fixture.qs_path).expect("open qs");
        Mutations::new(&db, "test")
            .apply(
                "m-edit",
                &[json!({"op": "task.update", "id": "t2", "title": "我改过的标题"})],
                false,
            )
            .expect("edit task");
    }

    let polled = poller::poll_source(&fixture.shared, "gitlab:demo").expect("poll");
    assert_eq!(
        polled["reconciled"][0]["outcome"],
        json!("skipped_user"),
        "{polled}"
    );
    assert_eq!(
        task_status(&fixture, "t2").0,
        "todo",
        "用户手改过 → 默认不被外部完成覆盖"
    );
}
