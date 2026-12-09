//! 日报接线测试：summary-stats 视图、md 渲染复用、命令派生、同 rev 一致。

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
    let req = builder.body(payload).expect("request");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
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
async fn daily_view_md_equals_json_rendering_and_rev_matches() {
    let app = router();
    let first = add_task(&app, "写周报").await;
    let _second = add_task(&app, "改标题").await;
    let (status, body) = request(
        &app,
        "POST",
        "/v1/commands/task.done",
        Some(json!({"args": {"id": first}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 同一 view 的 json 与 md：md 必须等于用 json 行 + 字段顺序重渲染的结果。
    let (status, json_body) = request(&app, "GET", "/v1/views/summary-stats?days=7", None).await;
    assert_eq!(status, StatusCode::OK, "{json_body}");
    let view: Value = serde_json::from_str(&json_body).expect("json");
    assert_eq!(view["version"], json!("qs.view.v1"));
    assert_eq!(view["view"], json!("summary-stats"));
    let items = view["items"].as_array().expect("items");
    assert_eq!(items.len(), 7, "7 天窗口每天一行");
    // json 对象的键序由 serde_json 排序；列序以视图注册表为准（md/text 同序）。
    let fields: Vec<&str> = qs_core::views::view("summary-stats")
        .expect("view registered")
        .default_fields
        .to_vec();
    assert_eq!(
        fields,
        vec!["date", "created", "done", "reopened", "deleted"]
    );
    let page = &view["page"];
    assert_eq!(page["total"], json!(7));
    assert_eq!(view["stats"]["created"], json!(2));
    assert_eq!(view["stats"]["done"], json!(1));
    assert_eq!(view["stats"]["todo"], json!(1));

    let (status, md) = request(
        &app,
        "GET",
        "/v1/views/summary-stats?days=7&format=md",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{md}");
    let rows: Vec<serde_json::Map<String, Value>> = items
        .iter()
        .filter_map(|row| row.as_object().cloned())
        .collect();
    assert_eq!(
        md,
        qs_api::render::render_md(&fields, &rows),
        "日报 md 复用同一渲染器"
    );

    // 同 rev：日报与任务视图读同一 changes 游标（无写入时相等）。
    let (status, tasks_body) = request(&app, "GET", "/v1/views/tasks?limit=10", None).await;
    assert_eq!(status, StatusCode::OK, "{tasks_body}");
    let tasks_view: Value = serde_json::from_str(&tasks_body).expect("json");
    assert_eq!(view["rev"], tasks_view["rev"], "CLI/GUI/日报同 rev");

    // 命令派生：summary.stats → 同一视图。
    let (status, command_body) = request(
        &app,
        "POST",
        "/v1/commands/summary.stats",
        Some(json!({"args": {"days": 2}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{command_body}");
    let command_view: Value = serde_json::from_str(&command_body).expect("json");
    assert_eq!(command_view["version"], json!("qs.view.v1"));
    assert_eq!(command_view["view"], json!("summary-stats"));
    assert_eq!(command_view["items"].as_array().expect("items").len(), 2);
}

#[tokio::test]
async fn summary_rejects_bad_days_and_filter() {
    let app = router();
    let (status, body) = request(&app, "GET", "/v1/views/summary-stats?days=0", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let err: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err["error"]["code"], json!("invalid_argument"));

    let (status, body) = request(
        &app,
        "GET",
        "/v1/views/summary-stats?filter.status=todo",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let err: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(err["error"]["code"], json!("invalid_filter"));
}
