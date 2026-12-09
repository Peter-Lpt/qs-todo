//! `/v1/settings` 契约 + 持久化测试：版本化响应、0..=86400 校验、落 local.db。
//!
//! 走内存路由（不联网、不启动 qs-app）；持久化用“另开连接读同一文件”验证 WAL 可见。

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::settings as store_settings;
use serde_json::{Value, json};
use tower::ServiceExt;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "qs-settings-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

async fn call(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    // 路由默认不校验 token；仍带上一个，确保中间件路径被覆盖。
    builder = builder.header(header::AUTHORIZATION, "Bearer test-token");
    let request = builder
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
async fn settings_roundtrip_and_validation() {
    let dir = temp_dir("api");
    let qs_path = dir.join("qs.db");
    let local_path = dir.join("local.db");
    let db = Db::open(&qs_path).expect("open qs");
    migrate_qs(&db).expect("migrate qs");
    let local = Db::open(&local_path).expect("open local");
    migrate_local(&local).expect("migrate local");
    let router = api::router_with_db_at(None, db, local, Some(dir.clone()));

    // 默认关闭。
    let (status, body) = call(&router, "GET", "/v1/settings", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["version"], "qs.settings.v1");
    assert_eq!(body["poll_interval_seconds"], 0);

    // PATCH 合法值 → 返回完整设置。
    let (status, body) = call(
        &router,
        "PATCH",
        "/v1/settings",
        Some(json!({ "poll_interval_seconds": 300 })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["version"], "qs.settings.v1");
    assert_eq!(body["poll_interval_seconds"], 300);

    // GET 读回；空 PATCH 不改值。
    let (_, body) = call(&router, "GET", "/v1/settings", None).await;
    assert_eq!(body["poll_interval_seconds"], 300);
    let (status, body) = call(&router, "PATCH", "/v1/settings", Some(json!({}))).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["poll_interval_seconds"], 300);

    // 越界 / 类型错误 → 400 invalid_argument。
    for bad in [
        json!({ "poll_interval_seconds": -1 }),
        json!({ "poll_interval_seconds": 86_401 }),
        json!({ "poll_interval_seconds": "300" }),
        json!({ "poll_interval_seconds": 3.5 }),
    ] {
        let (status, body) = call(&router, "PATCH", "/v1/settings", Some(bad.clone())).await;
        assert_eq!(status, 400, "{bad} -> {body}");
        assert_eq!(body["version"], "qs.error.v1");
        assert_eq!(body["error"]["code"], "invalid_argument", "{body}");
    }

    // 非对象 body → 400。
    let (status, body) = call(&router, "PATCH", "/v1/settings", Some(json!([1, 2]))).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], "invalid_argument");

    // 持久化：另开连接（WAL）能看到 300。
    let reopened = Db::open(&local_path).expect("reopen local");
    assert_eq!(
        store_settings::get(&reopened)
            .expect("get")
            .poll_interval_seconds,
        300
    );

    // 边界值 86400 可写，写回 0 关闭。
    let (status, body) = call(
        &router,
        "PATCH",
        "/v1/settings",
        Some(json!({ "poll_interval_seconds": 86_400 })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["poll_interval_seconds"], 86_400);
    let (status, body) = call(
        &router,
        "PATCH",
        "/v1/settings",
        Some(json!({ "poll_interval_seconds": 0 })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["poll_interval_seconds"], 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn settings_patch_requires_real_database() {
    // 契约桩状态没有 local.db：GET 返回默认值，PATCH 明确 501。
    let bare = std::sync::Arc::new(std::sync::Mutex::new(api::StubState::default()));
    let bare_router = api::router(bare);
    let (status, body) = call(&bare_router, "GET", "/v1/settings", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["poll_interval_seconds"], 0);
    let (status, body) = call(
        &bare_router,
        "PATCH",
        "/v1/settings",
        Some(json!({ "poll_interval_seconds": 60 })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED.as_u16(), "{body}");
    assert_eq!(body["error"]["code"], "not_implemented");
}
