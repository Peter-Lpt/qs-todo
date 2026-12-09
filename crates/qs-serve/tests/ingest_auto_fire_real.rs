//! task-6 真库接线：ingest 后自动评估触发器（enabled && !dry_run），幂等重放不重复。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};

const TOKEN: &str = "test-token";
const SOURCE: &str = "script:todoist";

fn router() -> axum::Router {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

/// 真库模式下先注册推送源（local.db.sources）。
async fn register_source(app: axum::Router) {
    let (status, body) = send(
        app,
        "POST",
        "/v1/sources",
        Some(json!({
            "id": SOURCE,
            "kind": "push",
            "name": "Todoist 导入",
            "config_schema": { "type": "object", "properties": {} },
            "config": {},
            "enabled": true,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "register source: {body}");
}

async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&body).expect("serialize"))
        }
        None => Body::empty(),
    };
    let req = builder.body(body).expect("request");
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

fn trigger_body(dry_run: bool) -> Value {
    json!({
        "op": "trigger.create",
        "id": "trig-real-bug",
        "name": "真实库缺陷转待办",
        "enabled": true,
        "dry_run": dry_run,
        "when": { "source": SOURCE, "conditions": [
            { "field": "title", "op": "contains", "value": "缺陷" }
        ]},
        "then": { "action": "create_todo", "plan_template": {
            "title": "处理 {{item.title}}", "priority": "P1"
        }},
        "cooldown_s": 0,
        "max_per_batch": 5,
    })
}

fn ingest_body(mutation_id: &str) -> Value {
    json!({
        "mutation_id": mutation_id,
        "source": SOURCE,
        "items": [{
            "external_id": "zt-real-1",
            "kind": "bug",
            "title": "P0 缺陷：登录页 500",
            "received_at": "2026-12-08T16:00:00Z",
        }],
    })
}

#[tokio::test]
async fn ingest_auto_creates_task_and_is_idempotent() {
    let app = router();
    register_source(app.clone()).await;
    let (status, created) = send(
        app.clone(),
        "POST",
        "/v1/mutations",
        Some(json!({
            "mutation_id": "mut-1",
            "ops": [trigger_body(false)],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create trigger: {created}");

    let (status, first) = send(
        app.clone(),
        "POST",
        "/v1/ingest",
        Some(ingest_body("ing-real-1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {first}");
    assert_eq!(first["applied"]["created"], json!(1));

    let mut tasks = send(app.clone(), "GET", "/v1/views/tasks?limit=50", None)
        .await
        .1;
    assert_eq!(
        tasks["items"].as_array().map(Vec::len),
        Some(1),
        "task: {tasks}"
    );
    assert_eq!(
        tasks["items"][0]["title"],
        json!("处理 P0 缺陷：登录页 500")
    );
    assert_eq!(tasks["items"][0]["priority"], json!("P1"));

    let triggers = send(app.clone(), "GET", "/v1/views/triggers?limit=50", None)
        .await
        .1;
    assert_eq!(triggers["items"][0]["fire_count"], json!(1));
    assert!(triggers["items"][0]["last_fired_at"].is_string());

    let logs = send(
        app.clone(),
        "GET",
        "/v1/views/logs?category=trigger&limit=50",
        None,
    )
    .await
    .1;
    let log = &logs["items"][0];
    assert_eq!(log["category"], json!("trigger"));
    assert_eq!(log["trigger_id"], json!("trig-real-bug"));
    assert!(
        log["message"]
            .as_str()
            .unwrap_or_default()
            .contains("matched 1 item(s)"),
        "log: {log}"
    );
    assert!(
        log["batch_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("ing-real-1:"),
        "batch id derived from ingest mutation: {log}"
    );

    // 同 mutation_id 重放：不重复建任务、不重复 fire。
    let (status, replay) = send(
        app.clone(),
        "POST",
        "/v1/ingest",
        Some(ingest_body("ing-real-1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        replay["applied"]["created"],
        json!(1),
        "replay first outcome"
    );
    tasks = send(app.clone(), "GET", "/v1/views/tasks?limit=50", None)
        .await
        .1;
    assert_eq!(tasks["items"].as_array().map(Vec::len), Some(1));
    let triggers = send(app, "GET", "/v1/views/triggers?limit=50", None)
        .await
        .1;
    assert_eq!(triggers["items"][0]["fire_count"], json!(1));
}

#[tokio::test]
async fn dry_run_trigger_not_auto_executed_on_ingest() {
    let app = router();
    register_source(app.clone()).await;
    let (status, created) = send(
        app.clone(),
        "POST",
        "/v1/mutations",
        Some(json!({
            "mutation_id": "mut-dry",
            "ops": [trigger_body(true)],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create trigger: {created}");
    let (status, ingest) = send(
        app.clone(),
        "POST",
        "/v1/ingest",
        Some(ingest_body("ing-real-2")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {ingest}");
    let tasks = send(app.clone(), "GET", "/v1/views/tasks?limit=50", None)
        .await
        .1;
    assert_eq!(tasks["items"].as_array().map(Vec::len), Some(0), "{tasks}");
    let triggers = send(app, "GET", "/v1/views/triggers?limit=50", None)
        .await
        .1;
    assert_eq!(triggers["items"][0]["fire_count"], json!(0));
}
