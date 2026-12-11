//! 任务来源字段（tags/source_id/external_id/url）端到端测试。
//!
//! 走真实路由 + 真实文件库（临时目录，绝不碰 `~/.qs-todo`）：
//! `POST /v1/commands/task.add|task.update` 写入 → `/v1/views/...?fields=` 回读一致。

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use serde_json::{Value, json};
use tower::ServiceExt;

/// 隔离数据目录（对齐 `QS_DATA_DIR` 语义；每个用例独立，避免并行测试互踩）。
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-task-fields-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

fn router(tag: &str) -> axum::Router {
    let dir = temp_dir(tag);
    let db = Db::open(dir.join("qs.db")).expect("open qs.db");
    let version = migrate_qs(&db).expect("migrate qs.db");
    assert_eq!(
        version,
        qs_store::migrate::QS_SCHEMA_VERSION,
        "升级后 qs.db 应为最新 schema"
    );
    let local = Db::open(dir.join("local.db")).expect("open local.db");
    migrate_local(&local).expect("migrate local.db");
    api::router_with_db_at(None, db, local, Some(dir))
}

async fn call(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer test-token")
        .body(match body {
            Some(body) => Body::from(serde_json::to_vec(&body).expect("json")),
            None => Body::empty(),
        })
        .expect("request");
    let response = router.clone().oneshot(request).await.expect("route");
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    (status, value)
}

#[tokio::test]
async fn task_add_persists_source_fields_and_views_read_them_back() {
    let app = router("add");
    let (status, batch) = call(
        &app,
        "POST",
        "/v1/commands/task.add",
        Some(json!({"args": {
            "title": "分诊转待办：登录页 500",
            "tags": ["zentao", "bug"],
            "source_id": "zentao_bugs:mine",
            "external_id": "73378",
            "url": "  https://zentao.example.com/bug-view-73378.html  ",
            "priority": "P1",
        }})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    assert_eq!(batch["version"], json!("qs.batch.v1"));
    let id = batch["changes"][0]["entity_id"]
        .as_str()
        .expect("task id")
        .to_owned();

    let (status, view) = call(
        &app,
        "GET",
        "/v1/views/tasks?fields=id,title,tags,source_id,external_id,url",
        None,
    )
    .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["page"]["total"], json!(1));
    let row = &view["items"][0];
    assert_eq!(row["id"], json!(id));
    assert_eq!(row["tags"], json!(["zentao", "bug"]), "tags 是 JSON 数组");
    assert_eq!(row["source_id"], json!("zentao_bugs:mine"));
    assert_eq!(row["external_id"], json!("73378"));
    assert_eq!(
        row["url"],
        json!("https://zentao.example.com/bug-view-73378.html"),
        "url 去首尾空白后落库"
    );

    // 单实体视图同字段一致。
    let (status, single) = call(
        &app,
        "GET",
        &format!("/v1/views/task/{id}?fields=id,tags,source_id,external_id,url"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{single}");
    assert_eq!(single["items"][0]["tags"], json!(["zentao", "bug"]));
    assert_eq!(single["items"][0]["external_id"], json!("73378"));
}

#[tokio::test]
async fn task_update_rewrites_tags_and_url() {
    let app = router("update");
    let (status, batch) = call(
        &app,
        "POST",
        "/v1/commands/task.add",
        Some(json!({"args": {
            "title": "改标签的任务",
            "tags": ["work"],
            "url": "https://example.com/a",
        }})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    let id = batch["changes"][0]["entity_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, batch) = call(
        &app,
        "POST",
        "/v1/commands/task.update",
        Some(json!({"args": {
            "id": id,
            "tags": ["errand"],
            "url": "https://example.com/b",
        }})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    assert_eq!(batch["changes"][0]["op"], json!("task.update"));
    assert_eq!(
        batch["changes"][0]["fields"]["tags"],
        json!({"was": ["work"], "now": ["errand"]})
    );

    let (status, view) = call(&app, "GET", "/v1/views/tasks?fields=id,tags,url", None).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["items"][0]["tags"], json!(["errand"]));
    assert_eq!(view["items"][0]["url"], json!("https://example.com/b"));

    // 空串/空白 url 清空为 null。
    let (status, _) = call(
        &app,
        "POST",
        "/v1/commands/task.update",
        Some(json!({"args": {"id": id, "url": "   "}})),
    )
    .await;
    assert_eq!(status, 200);
    let (_, view) = call(&app, "GET", "/v1/views/tasks?fields=id,url", None).await;
    assert_eq!(view["items"][0]["url"], Value::Null);
}

#[tokio::test]
async fn task_add_rejects_non_string_tags() {
    let app = router("reject");
    let (status, body) = call(
        &app,
        "POST",
        "/v1/commands/task.add",
        Some(json!({"args": {"title": "坏标签", "tags": "work,urgent"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST.as_u16(), "{body}");
    assert_eq!(body["error"]["code"], json!("invalid_argument"));
    assert_eq!(body["error"]["details"]["field"], json!("tags"));

    // 参数非法时整批不落库。
    let (_, view) = call(&app, "GET", "/v1/views/tasks", None).await;
    assert_eq!(view["page"]["total"], json!(0));
}

async fn add_task(app: &axum::Router, title: &str) -> String {
    let (status, batch) = call(
        app,
        "POST",
        "/v1/commands/task.add",
        Some(json!({"args": {"title": title}})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    batch["changes"][0]["entity_id"]
        .as_str()
        .expect("task id")
        .to_owned()
}

async fn manual_order(app: &axum::Router) -> Vec<(String, i64)> {
    let (status, view) = call(
        app,
        "GET",
        "/v1/views/tasks?order=manual&fields=id,title,sort&limit=50",
        None,
    )
    .await;
    assert_eq!(status, 200, "{view}");
    view["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            (
                item["id"].as_str().expect("id").to_owned(),
                item["sort"].as_i64().expect("sort"),
            )
        })
        .collect()
}

#[tokio::test]
async fn task_reorder_sets_manual_order_and_undo_restores_it() {
    let app = router("reorder");
    let first = add_task(&app, "甲").await;
    let second = add_task(&app, "乙").await;
    let third = add_task(&app, "丙").await;

    let (status, batch) = call(
        &app,
        "POST",
        "/v1/commands/task.reorder",
        Some(json!({"args": {"ids": [third, first, second]}})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    assert_eq!(batch["changes"].as_array().expect("changes").len(), 3);
    assert!(
        batch["changes"]
            .as_array()
            .expect("changes")
            .iter()
            .all(|change| change["op"] == json!("task.reorder"))
    );
    let mutation_id = batch["mutation_id"]
        .as_str()
        .expect("mutation id")
        .to_owned();

    assert_eq!(
        manual_order(&app).await,
        vec![(third.clone(), 0), (first.clone(), 1), (second.clone(), 2),]
    );

    // undo 一次重排 = 整批回到旧 sort（全 0 → 按 created_at,id 回到创建顺序）。
    let (status, _) = call(
        &app,
        "POST",
        &format!("/v1/mutations/{mutation_id}/undo"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        manual_order(&app).await,
        vec![(first.clone(), 0), (second.clone(), 0), (third.clone(), 0),]
    );

    // 再排一次；同一目标顺序重复提交：幂等，顺序不变。
    let (status, again) = call(
        &app,
        "POST",
        "/v1/commands/task.reorder",
        Some(json!({"args": {"ids": [third, first, second]}})),
    )
    .await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(
        manual_order(&app).await,
        vec![(third.clone(), 0), (first.clone(), 1), (second.clone(), 2),]
    );
}

#[tokio::test]
async fn task_update_description_and_order_param_validation() {
    let app = router("desc-order");
    let id = add_task(&app, "写周报").await;

    let (status, batch) = call(
        &app,
        "POST",
        "/v1/commands/task.update",
        Some(json!({"args": {"id": id, "description": "第一版：本周进展"}})),
    )
    .await;
    assert_eq!(status, 200, "{batch}");
    assert_eq!(
        batch["changes"][0]["fields"]["description"]["now"],
        json!("第一版：本周进展")
    );

    let (status, view) = call(
        &app,
        "GET",
        &format!("/v1/views/task/{id}?fields=id,description,sort"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let item = &view["items"][0];
    assert_eq!(item["description"], json!("第一版：本周进展"));
    assert_eq!(item["sort"], json!(0));

    // 非法 order 值 → 400 invalid_argument；其他视图不支持 order。
    let (status, body) = call(&app, "GET", "/v1/views/tasks?order=bogus", None).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], json!("invalid_argument"));
    let (status, body) = call(&app, "GET", "/v1/views/today?order=manual", None).await;
    assert_eq!(status, 200, "today 也支持 manual：{body}");

    // reorder 里有不存在 id → 404 not_found，原有顺序不变。
    let (status, body) = call(
        &app,
        "POST",
        "/v1/commands/task.reorder",
        Some(json!({"args": {"ids": [id, "01a2597f-0000-7000-8000-000000000000"]}})),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], json!("not_found"));
}
