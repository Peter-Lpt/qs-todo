//! 真库 ingest/事件/订阅/测连接线测试（走 `router_with_db`，HTTP 级）。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use qs_serve::api;
use qs_store::ingest::ensure_source;
use qs_store::{Db, migrate};

const TOKEN: &str = "test-token";

fn router() -> axum::Router {
    let db = Db::open_in_memory().expect("open qs");
    migrate::migrate_qs(&db).expect("migrate qs");
    let local = Db::open_in_memory().expect("open local");
    migrate::migrate_local(&local).expect("migrate local");
    ensure_source(&local, "script:cron", "push", "cron/push adapter").expect("seed source");
    api::router_with_db(Some(TOKEN.to_owned()), db, local)
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TOKEN}"));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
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

fn item(external_id: &str, title: &str, source_updated_at: &str) -> Value {
    json!({
        "version": "qs.item.v1",
        "source": "script:cron",
        "external_id": external_id,
        "kind": "message",
        "title": title,
        "summary": "摘要",
        "url": "https://example.com/x",
        "status": "open",
        "priority": "P1",
        "due_at": null,
        "actor": "ci",
        "tags": ["ci"],
        "received_at": "2026-12-08T08:00:00.000Z",
        "source_updated_at": source_updated_at,
        "group_hint": null,
        "ext": {},
    })
}

fn batch(mutation_id: &str, items: Vec<Value>) -> Value {
    json!({
        "version": "qs.batch.v1",
        "mutation_id": mutation_id,
        "source": "script:cron",
        "cursor": "c-1",
        "items": items,
    })
}

#[test]
fn ingest_creates_updates_replays_and_dedupes() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let first = batch(
            "01930f00-0000-7000-8000-0000000000e1",
            vec![item("n-1", "构建失败", "2026-12-08T07:59:00.000Z")],
        );
        let (status, body) = request(&app, "POST", "/v1/ingest", Some(first.clone()), &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let value: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(value["version"], json!("qs.batch.v1"));
        assert_eq!(value["applied"]["created"], json!(1));
        assert_eq!(value["applied"]["updated"], json!(0));
        assert_eq!(value["cursor_saved"], json!(true));

        // 同 mutation_id 重放：响应一致、无新增行
        let (status, again) = request(&app, "POST", "/v1/ingest", Some(first), &[]).await;
        assert_eq!(status, StatusCode::OK);
        let again: Value = serde_json::from_str(&again).expect("json");
        assert_eq!(again["applied"], value["applied"]);

        // 新 mutation_id 重发同 item（同 source_updated_at）→ no-op skipped
        let noop = batch(
            "01930f00-0000-7000-8000-0000000000e2",
            vec![item("n-1", "构建失败", "2026-12-08T07:59:00.000Z")],
        );
        let (_, body) = request(&app, "POST", "/v1/ingest", Some(noop), &[]).await;
        let noop: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(noop["applied"]["skipped"], json!(1));
        assert_eq!(noop["applied"]["updated"], json!(0));

        // 更新的 source_updated_at → updated
        let newer = batch(
            "01930f00-0000-7000-8000-0000000000e3",
            vec![item("n-1", "构建失败 v2", "2026-12-08T08:05:00.000Z")],
        );
        let (_, body) = request(&app, "POST", "/v1/ingest", Some(newer), &[]).await;
        let newer: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(newer["applied"]["updated"], json!(1));

        // 过期条目 → dropped stale
        let stale = batch(
            "01930f00-0000-7000-8000-0000000000e4",
            vec![item("n-1", "旧标题", "2026-12-08T08:01:00.000Z")],
        );
        let (_, body) = request(&app, "POST", "/v1/ingest", Some(stale), &[]).await;
        let stale: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(stale["applied"]["updated"], json!(0));
        assert_eq!(stale["dropped"][0]["reason"], json!("stale"));

        // 单条坏 item 只丢弃该条
        let mut bad = item("n-9", "缺标题", "2026-12-08T08:00:00.000Z");
        bad.as_object_mut().unwrap().remove("title");
        let mixed = batch(
            "01930f00-0000-7000-8000-0000000000e5",
            vec![bad, item("n-2", "周报提醒", "2026-12-08T08:01:00.000Z")],
        );
        let (_, body) = request(&app, "POST", "/v1/ingest", Some(mixed), &[]).await;
        let mixed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(mixed["applied"]["created"], json!(1));
        assert_eq!(mixed["dropped"][0]["external_id"], json!("n-9"));
        assert_eq!(mixed["dropped"][0]["reason"], json!("schema:title"));
    });
}

#[test]
fn ingest_envelope_errors() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let (status, body) = request(
            &app,
            "POST",
            "/v1/ingest",
            Some(json!({ "source": "script:cron", "items": [] })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("missing_mutation_id"));
        assert_eq!(err["error"]["details"], Value::Null);

        let (status, body) = request(
            &app,
            "POST",
            "/v1/ingest",
            Some(json!({ "mutation_id": "m-1", "source": "nope", "items": [] })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("source_not_configured"));

        let items: Vec<Value> = (0..501)
            .map(|i| item(&format!("n-{i}"), "批量", "2026-12-08T08:00:00.000Z"))
            .collect();
        let (status, body) = request(
            &app,
            "POST",
            "/v1/ingest",
            Some(batch("01930f00-0000-7000-8000-0000000000e9", items)),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("batch_too_large"));
        assert_eq!(err["error"]["details"]["max_items"], json!(500));
    });
}

#[test]
fn events_replay_and_sse_use_changes_seq() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let body = batch(
            "01930f00-0000-7000-8000-0000000000f1",
            vec![item("n-1", "构建失败", "2026-12-08T07:59:00.000Z")],
        );
        request(&app, "POST", "/v1/ingest", Some(body), &[]).await;

        let (status, history) = request(&app, "GET", "/v1/events?since=0", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let history: Value = serde_json::from_str(&history).expect("json");
        assert_eq!(history["version"], json!("qs.events.v1"));
        assert!(history["head"].as_u64().unwrap() >= 1);
        let events = history["events"].as_array().expect("events");
        assert!(!events.is_empty());
        assert_eq!(events[0]["name"], json!("item.created"));
        assert_eq!(events[0]["payload"]["op"], json!("item.created"));
        assert!(events[0]["payload"]["seq"].as_u64().unwrap() >= 1);

        let (status, sse) = request(
            &app,
            "GET",
            "/v1/events",
            None,
            &[("accept", "text/event-stream"), ("last-event-id", "0")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(sse.starts_with("id: "), "SSE 首帧带 id：{sse}");
        assert!(sse.contains("event: item.created"));
        let frame_id = sse
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("id: "))
            .and_then(|v| v.parse::<u64>().ok())
            .expect("id line");

        // 从最后 id 重连：不再重复该事件
        let (status, again) = request(
            &app,
            "GET",
            "/v1/events",
            None,
            &[
                ("accept", "text/event-stream"),
                ("last-event-id", &frame_id.to_string()),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(again.is_empty(), "cursor 之后无新事件：{again}");
    });
}

#[test]
fn subscriptions_and_source_test() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let app = router();
        let (status, body) = request(
            &app,
            "POST",
            "/v1/subscriptions",
            Some(json!({
                "url": "https://example.com/qs-hook",
                "events": ["item.created", "item.updated"],
                "secret": "s3cr3t",
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sub: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(sub["version"], json!("qs.subscriptions.v1"));
        assert_eq!(sub["url"], json!("https://example.com/qs-hook"));
        assert_eq!(sub["secret_set"], json!(true));
        assert!(sub["id"].as_str().unwrap().len() >= 32);

        let (status, body) = request(
            &app,
            "POST",
            "/v1/subscriptions",
            Some(json!({ "url": "ftp://example.com/x", "events": [] })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("invalid_argument"));
        assert_eq!(err["error"]["details"]["field"], json!("url"));

        let (status, body) = request(
            &app,
            "POST",
            "/v1/subscriptions",
            Some(json!({ "url": "https://example.com/x", "events": ["task.exploded"] })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("invalid_event"));

        let (status, body) = request(&app, "POST", "/v1/sources/script:cron/test", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let test: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(test["version"], json!("qs.source_test.v1"));
        assert_eq!(test["ok"], json!(true));
        assert_eq!(test["error"], Value::Null);

        let (status, body) = request(&app, "POST", "/v1/sources/nope/test", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let err: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(err["error"]["code"], json!("not_found"));
    });
}
