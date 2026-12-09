//! 服务端部分：task.claim / task.beat 命令（agent 接入只走 HTTP）。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_store::{Db, migrate};

const TOKEN: &str = "test-token";

fn router() -> axum::Router {
    let db = Db::open_in_memory().expect("open qs");
    migrate::migrate_qs(&db).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate::migrate_local(&local).expect("migrate local");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"));
    let payload = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(payload).expect("request"))
        .await
        .expect("oneshot");
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&text).into_owned())
}

async fn add_task(app: &axum::Router, title: &str) -> String {
    let (status, body) = request(
        app,
        "POST",
        "/v1/commands/task.add",
        Some(json!({"args": {"title": title}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch: Value = serde_json::from_str(&body).expect("json");
    batch["changes"][0]["entity_id"]
        .as_str()
        .expect("entity_id")
        .to_owned()
}

#[tokio::test]
async fn claim_and_beat_keep_task_in_progress() {
    let app = router();
    let task_id = add_task(&app, "agent 任务").await;

    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/task.claim",
        Some(json!({"args": {"id": task_id, "session_id": "sess-1", "runner": "dsh"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch: Value = serde_json::from_str(&body).expect("json");
    let execution_id = batch["changes"][0]["entity_id"]
        .as_str()
        .expect("execution id")
        .to_owned();

    let (status, body) = request(&app, "GET", "/v1/views/executions", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: Value = serde_json::from_str(&body).expect("json");
    let row = &view["items"][0];
    assert_eq!(row["id"], json!(execution_id));
    assert_eq!(row["session_id"], json!("sess-1"));
    assert_eq!(row["runner"], json!("dsh"));
    assert_eq!(row["status"], json!("running"));

    // beat 只刷心跳：任务仍「执行中」，不自动完成（ADR-0013 E5）。
    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/task.beat",
        Some(json!({"args": {"id": task_id}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (_, body) = request(&app, "GET", &format!("/v1/views/task/{task_id}"), None).await;
    let task: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(task["items"][0]["status"], json!("todo"));
}

#[tokio::test]
async fn beat_without_running_execution_is_404() {
    let app = router();
    let task_id = add_task(&app, "无会话任务").await;
    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/task.beat",
        Some(json!({"args": {"id": task_id}})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let err: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err["error"]["code"], json!("not_found"));
}

#[tokio::test]
async fn note_appends_and_emits_task_noted_event() {
    let app = router();
    let task_id = add_task(&app, "写备注").await;
    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/task.note",
        Some(json!({"args": {"id": task_id, "text": "已经联调一半"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(batch["changes"][0]["op"], json!("task.note"));
    assert_eq!(
        batch["changes"][0]["fields"]["note"]["now"],
        json!("已经联调一半")
    );

    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/events.tail",
        Some(json!({"args": {"since": 0}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events: Value = serde_json::from_str(&body).expect("json");
    let noted = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .find(|event| event["name"] == json!("task.noted"))
        .expect("task.noted event");
    assert_eq!(
        noted["payload"]["fields"]["note"]["now"],
        json!("已经联调一半")
    );
}
