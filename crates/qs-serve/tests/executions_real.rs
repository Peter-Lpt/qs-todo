//! 执行/会话模型测试：一个任务挂多个会话 → 多条 execution；
//! 任一 running → 任务「执行中」；心跳超时 → lost；会话结束不自动完成任务。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::mutation::Mutations;

const TOKEN: &str = "test-token";

fn db() -> Db {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    db
}

fn router_with(db: Db) -> axum::Router {
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

async fn post(app: axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("serialize")))
        .expect("request");
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: axum::Router, uri: &str) -> Value {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("request");
    let resp = app.oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

async fn add_task(app: &axum::Router) -> String {
    let (status, batch) = post(
        app.clone(),
        "/v1/commands/task.add",
        json!({"args": {"title": "执行中的任务"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    batch["changes"][0]["entity_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn attach(app: &axum::Router, task_id: &str, session: &str, runner: &str) -> String {
    let (status, batch) = post(
        app.clone(),
        "/v1/commands/session.attach",
        json!({"args": {"task_id": task_id, "session_id": session, "runner": runner}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    batch["changes"][0]["entity_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn two_sessions_on_one_task_mark_it_executing() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router_with(db());
        let task_id = add_task(&app).await;
        let _first = attach(&app, &task_id, "session-a", "claude").await;
        let _second = attach(&app, &task_id, "session-b", "dsh").await;

        let executions = get(app.clone(), "/v1/views/executions").await;
        assert_eq!(
            executions["page"]["total"],
            json!(2),
            "N:M → 2 条 execution"
        );
        assert_eq!(executions["stats"]["running"], json!(2));
        assert_eq!(executions["items"][0]["status"], json!("running"));

        let tasks = get(app.clone(), "/v1/views/tasks").await;
        assert_eq!(
            tasks["items"][0]["executing"],
            json!(true),
            "任一 running 即执行中"
        );
    });
}

#[test]
fn session_detach_finishes_execution_but_never_completes_task() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router_with(db());
        let task_id = add_task(&app).await;
        let execution_id = attach(&app, &task_id, "session-a", "claude").await;

        let (status, body) = post(
            app.clone(),
            "/v1/commands/session.detach",
            json!({"args": {"execution_id": execution_id, "summary": "跑完了"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changes"][0]["op"], json!("execution.finished"));

        let executions = get(app.clone(), "/v1/views/executions").await;
        assert_eq!(executions["items"][0]["status"], json!("done"));
        assert_eq!(executions["items"][0]["summary"], json!("跑完了"));
        assert_eq!(executions["stats"]["running"], json!(0));

        let tasks = get(app.clone(), "/v1/views/tasks").await;
        assert_eq!(
            tasks["items"][0]["status"],
            json!("todo"),
            "会话结束不自动完成"
        );
        assert_eq!(tasks["items"][0]["executing"], json!(false));

        // 幂等：对已结束的执行再 detach 是 no-op（不报错、不重复记事件）。
        let (status, again) = post(
            app.clone(),
            "/v1/commands/session.detach",
            json!({"args": {"execution_id": executions["items"][0]["id"]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["changes"], json!([]));
    });
}

#[test]
fn stale_heartbeat_becomes_lost() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let db = db();
        let m = Mutations::new(&db, "dev-a");
        let batch = m
            .apply(
                "01930f00-0000-7000-8000-000000000901",
                &[json!({"op": "task.create", "title": "心跳任务"})],
                false,
            )
            .expect("task");
        let task_id = batch.changes[0]["entity_id"].as_str().unwrap().to_owned();
        m.apply(
            "01930f00-0000-7000-8000-000000000902",
            &[json!({
                "op": "execution.attach",
                "task_id": task_id,
                "session_id": "session-a",
                "runner": "claude",
            })],
            false,
        )
        .expect("attach");
        // 心跳回拨 10 分钟（超过 300s 阈值）。
        let old = qs_core::format_ts(qs_core::now() - ::time::Duration::minutes(10));
        db.conn()
            .execute("UPDATE executions SET heartbeat_at = ?1", [&old])
            .expect("backdate");

        let app = router_with(db);
        let executions = get(app.clone(), "/v1/views/executions").await;
        assert_eq!(
            executions["items"][0]["status"],
            json!("lost"),
            "超时判 lost"
        );
        assert_eq!(executions["stats"]["lost"], json!(1));

        let tasks = get(app.clone(), "/v1/views/tasks").await;
        assert_eq!(
            tasks["items"][0]["executing"],
            json!(false),
            "lost 不再算执行中"
        );
        assert_eq!(
            tasks["items"][0]["status"],
            json!("todo"),
            "lost 不改任务状态"
        );

        let events = get(app.clone(), "/v1/events?since=0").await;
        let names: Vec<&str> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"execution.started"), "{names:?}");
        assert!(names.contains(&"execution.lost"), "{names:?}");
    });
}

#[test]
fn explicit_done_records_done_source_agent() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router_with(db());
        let task_id = add_task(&app).await;
        let execution_id = attach(&app, &task_id, "session-a", "dsh").await;
        let (status, body) = post(
            app.clone(),
            "/v1/commands/task.done",
            json!({"args": {"id": task_id, "done_source": "agent", "summary": "会话里做完了"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["changes"][0]["fields"]["done_source"]["now"],
            json!("agent")
        );
        // done 不自动结束执行（执行由 session.detach 显式结束）。
        let executions = get(app.clone(), "/v1/views/executions").await;
        assert_eq!(executions["items"][0]["id"], json!(execution_id));
        assert_eq!(executions["items"][0]["status"], json!("running"));
    });
}
