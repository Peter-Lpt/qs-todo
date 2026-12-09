//! 真库视图接线测试：`router_with_db` 下 `/v1/views` 走 qs.db，
//! json/md/text 三格式字段集合相等，错误码与契约一致。

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_core::error::ErrorCode;
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;

const TOKEN: &str = "test-token";

fn seeded_router() -> axum::Router {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    let local = Db::open_in_memory().expect("open local");
    qs_store::migrate::migrate_local(&local).expect("migrate local");
    let now = qs_core::now();
    create(
        &db,
        "01930f00-0000-7000-8000-0000000000a1",
        "写周报",
        &qs_core::format_ts(now - time::Duration::hours(1)),
    );
    create(
        &db,
        "01930f00-0000-7000-8000-0000000000a2",
        "改标题",
        &qs_core::format_ts(now + time::Duration::hours(48)),
    );
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

fn create(db: &Db, mutation: &str, title: &str, due_at: &str) {
    Mutations::new(db, "dev-a")
        .apply(
            mutation,
            &[json!({
                "op": "task.create",
                "title": title,
                "priority": "P2",
                "group_id": "g_work",
                "due_at": due_at,
            })],
            false,
        )
        .expect("create");
}

async fn call(app: axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let req = builder.body(Body::empty()).expect("request");
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes.to_vec())
}

async fn json_call(uri: &str) -> Value {
    json_call_with(seeded_router(), uri).await
}

async fn json_call_with(app: axum::Router, uri: &str) -> Value {
    let (status, body) = call(app, uri, Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}");
    serde_json::from_slice(&body).expect("json body")
}

#[test]
fn views_read_real_db_with_contract_envelope() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let body = json_call("/v1/views/tasks?filter.status=todo&limit=1").await;
        assert_eq!(body["version"], json!("qs.view.v1"));
        assert_eq!(body["view"], json!("tasks"));
        assert!(body["rev"].as_u64().unwrap() >= 2);
        assert_eq!(body["page"]["next_cursor"], Value::Null);
        assert_eq!(body["page"]["total"], json!(2));
        assert_eq!(body["stats"]["todo"], json!(2));
        assert_eq!(body["stats"]["done"], json!(0));
        assert_eq!(body["items"].as_array().unwrap().len(), 1);

        let today = json_call("/v1/views/today").await;
        assert_eq!(today["view"], json!("today"));
        assert_eq!(today["page"]["total"], json!(1), "只有过期任务在今天作用域");
        assert_eq!(today["stats"]["todo"], json!(1));
        assert_eq!(today["stats"]["overdue"], json!(1));
    });
}

#[test]
fn single_task_view_and_errors_match_contract() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = seeded_router();
        let list = json_call_with(app.clone(), "/v1/views/tasks").await;
        let id = list["items"][0]["id"].as_str().unwrap().to_owned();
        let single = json_call_with(app.clone(), &format!("/v1/views/task/{id}")).await;
        assert_eq!(single["view"], json!(format!("task/{id}")));
        assert_eq!(single["items"][0]["id"], json!(id));
        assert_eq!(single["stats"], json!({}));

        let (status, body) = call(
            seeded_router(),
            "/v1/views/task/01930f00-0000-7000-8000-0000000000ff",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(err["error"]["code"], json!(ErrorCode::NotFound.as_str()));

        let (status, body) = call(seeded_router(), "/v1/views/nope", Some(TOKEN)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::ViewNotFound.as_str())
        );

        let (status, body) = call(
            seeded_router(),
            "/v1/views/tasks?filter.nope=x",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::InvalidFilter.as_str())
        );

        let (status, _) = call(seeded_router(), "/v1/views/tasks", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn md_and_text_carry_the_same_field_set_as_json() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let body = json_call("/v1/views/tasks?limit=1").await;
        let json_keys: Vec<String> = body["items"][0]
            .as_object()
            .expect("row object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(json_keys.len(), 9, "默认字段集 9 列");

        let (status, md_bytes) = call(
            seeded_router(),
            "/v1/views/tasks?limit=1&format=md",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let md = String::from_utf8(md_bytes).expect("utf8");
        let header = md.lines().next().expect("header line");
        let md_fields: Vec<String> = header
            .trim_matches('|')
            .split('|')
            .map(|f| f.trim().to_owned())
            .collect();
        assert_eq!(
            md_fields.len(),
            json_keys.len(),
            "md 表头字段数 == json 字段数"
        );

        let (status, text_bytes) = call(
            seeded_router(),
            "/v1/views/tasks?limit=1&format=text",
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(text_bytes).expect("utf8");
        let text_fields: Vec<String> = text
            .lines()
            .next()
            .expect("header line")
            .split('\t')
            .map(str::to_owned)
            .collect();
        assert_eq!(text_fields, md_fields);

        let mut params = HashMap::new();
        params.insert("limit".to_owned(), "1".to_owned());
        let (status, bad) = call(seeded_router(), "/v1/views/tasks?format=yaml", Some(TOKEN)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_slice(&bad).expect("json");
        assert_eq!(
            err["error"]["code"],
            json!(ErrorCode::UnsupportedFormat.as_str())
        );
    });
}
