//! 禅道 adapter 集成测试：本地 mock server（不访问外网、不用真实 token）。
//!
//! 覆盖：测连成功/401、按执行分页、客户端增量过滤（API v1 无 `updated_after`）、
//! `errcode` 错误码、缺 `lastEditedDate` 时退回 `openedDate`、状态码映射。

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use qs_integrations::{
    Adapter, Credentials, FailureKind, HttpConfig, PageCursor, ReqwestTransport, Transport,
    ZentaoAdapter,
};

const TOKEN: &str = "zentao-test-token";
const EXECUTION_ID: i64 = 7;

fn http_transport() -> Arc<dyn Transport> {
    Arc::new(
        ReqwestTransport::new(&HttpConfig {
            timeout: Duration::from_secs(5),
            no_proxy: true,
        })
        .expect("build reqwest transport"),
    )
}

fn adapter() -> ZentaoAdapter {
    ZentaoAdapter::with_transport(http_transport())
}

fn config(base_url: &str, execution_id: i64, limit: i64) -> Value {
    json!({
        "base_url": base_url,
        "execution_id": execution_id,
        "limit": limit,
        "timeout_ms": 500,
    })
}

fn credentials(token: &str) -> Credentials {
    Credentials::from_pairs([("token", token)])
}

/// 正常实例：校验 Token 头、/user、按执行取两页任务。
fn zentao_server() -> common::MockServer {
    common::MockServer::start(|request| {
        if request.header("token") != Some(TOKEN) {
            return common::MockResponse::json(200, r#"{"errcode":401,"errmsg":"Unauthorized"}"#);
        }
        match request.path.as_str() {
            "/api.php/v1/user" => {
                common::MockResponse::json(200, include_str!("fixtures/zentao_user.json"))
            }
            "/api.php/v1/executions/7/tasks" => match request.query("page").unwrap_or("1") {
                "1" => common::MockResponse::json(
                    200,
                    include_str!("fixtures/zentao_tasks_page1.json"),
                ),
                "2" => common::MockResponse::json(
                    200,
                    include_str!("fixtures/zentao_tasks_page2.json"),
                ),
                _ => common::MockResponse::json(200, r#"{"errcode":404,"errmsg":"Not Found"}"#),
            },
            _ => common::MockResponse::json(200, r#"{"errcode":404,"errmsg":"Not Found"}"#),
        }
    })
}

#[test]
fn test_connection_reports_profile() {
    let server = zentao_server();
    let outcome = adapter().test_connection(
        &config(server.url(), EXECUTION_ID, 2),
        Some(&credentials(TOKEN)),
    );

    assert!(outcome.is_ok(), "unexpected outcome: {outcome:?}");
    assert!(
        outcome.detail.contains("bob") && outcome.detail.contains("Bob"),
        "detail: {}",
        outcome.detail
    );

    let request = server.requests().into_iter().next().expect("recorded");
    assert_eq!(request.path, "/api.php/v1/user");
    assert_eq!(request.header("token"), Some(TOKEN));
}

#[test]
fn test_connection_with_bad_token_is_needs_auth() {
    let server = zentao_server();
    let outcome = adapter().test_connection(
        &config(server.url(), EXECUTION_ID, 2),
        Some(&credentials("bad")),
    );
    assert_eq!(outcome.kind, Some(FailureKind::NeedsAuth));
    assert!(outcome.detail.contains("401"));
}

#[test]
fn poll_uses_execution_endpoint_and_maps_fields() {
    let server = zentao_server();
    let config = config(server.url(), EXECUTION_ID, 2);
    let credentials = credentials(TOKEN);

    let first = adapter()
        .poll(&config, Some(&credentials), None)
        .expect("poll page 1");
    assert_eq!(first.items.len(), 2);
    let item = &first.items[0];
    assert_eq!(item.external_id, "501");
    assert_eq!(item.kind, "task");
    assert_eq!(item.title, "实现导出接口");
    assert_eq!(item.summary.as_deref(), Some("导出 CSV。"));
    assert_eq!(item.status.as_deref(), Some("doing"));
    assert_eq!(item.priority.as_deref(), Some("1"));
    assert_eq!(item.actor.as_deref(), Some("bob"));
    assert_eq!(item.url, None, "API v1 未给任务页 URL 模板，不编造");
    assert_eq!(item.ext["project"], json!(11));
    assert_eq!(item.ext["execution"], json!(7));
    assert_eq!(item.ext["deadline"], json!("2026-12-15"));
    assert_eq!(
        item.source_updated_at.as_deref(),
        Some("2026-12-07T09:00:00.000Z")
    );
    assert_eq!(first.dropped.len(), 0);

    // 502 没有 lastEditedDate → 退回 openedDate（文档字段表里的字段）。
    let fallback = &first.items[1];
    assert_eq!(fallback.external_id, "502");
    assert_eq!(fallback.summary, None);
    assert_eq!(
        fallback.source_updated_at.as_deref(),
        Some("2026-12-05T06:30:00.000Z")
    );
    // assignedTo 兼容对象与账号字符串两种形态。
    assert_eq!(fallback.actor.as_deref(), Some("bob"));

    let request = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/tasks"))
        .expect("tasks request recorded");
    assert_eq!(request.path, "/api.php/v1/executions/7/tasks");
    assert_eq!(request.query("limit"), Some("2"));
    assert_eq!(request.query("page"), Some("1"));

    let cursor_page2 = first.next_cursor.expect("cursor after page 1");
    let decoded = PageCursor::decode(Some(&cursor_page2));
    assert_eq!(decoded.page, 2);
    assert_eq!(decoded.watermark, None);

    let second = adapter()
        .poll(&config, Some(&credentials), Some(&cursor_page2))
        .expect("poll page 2");
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].external_id, "503");

    let cursor_done = second.next_cursor.expect("cursor after page 2");
    let decoded = PageCursor::decode(Some(&cursor_done));
    assert_eq!(decoded.page, 1);
    assert_eq!(
        decoded.watermark.as_deref(),
        Some("2026-12-07T09:00:00.000Z")
    );
}

#[test]
fn poll_filters_tasks_not_newer_than_watermark() {
    let server = zentao_server();
    let config = config(server.url(), EXECUTION_ID, 2);
    let credentials = credentials(TOKEN);

    let mut cursor = PageCursor::start();
    cursor.watermark = Some("2026-12-07T09:00:00.000Z".to_owned());

    let first = adapter()
        .poll(&config, Some(&credentials), Some(&cursor.encode()))
        .expect("poll page 1");
    // 只有 501 的时间 == 水位（>= 保留，交集由内核去重键收敛）；502 早于水位被过滤。
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].external_id, "501");
    assert!(
        first.dropped.is_empty(),
        "增量过滤不是坏数据，不应进 dropped"
    );

    let cursor_page2 = first.next_cursor.expect("cursor");
    let second = adapter()
        .poll(&config, Some(&credentials), Some(&cursor_page2))
        .expect("poll page 2");
    assert!(second.items.is_empty(), "503 早于水位");
    let decoded = PageCursor::decode(second.next_cursor.as_deref());
    assert_eq!(
        decoded.watermark.as_deref(),
        Some("2026-12-07T09:00:00.000Z"),
        "本轮没有更新的时间，水位不前进"
    );
}

#[test]
fn poll_errcode_401_in_body_is_needs_auth() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(200, r#"{"errcode":401,"errmsg":"token 无效"}"#)
    });
    let error = adapter()
        .poll(
            &config(server.url(), EXECUTION_ID, 2),
            Some(&credentials(TOKEN)),
            None,
        )
        .expect_err("errcode 401");
    assert_eq!(error.kind, FailureKind::NeedsAuth);
    assert!(error.message.contains("token 无效"), "message: {error}");
}

#[test]
fn poll_unknown_execution_is_config_error() {
    let server = zentao_server();
    let error = adapter()
        .poll(&config(server.url(), 8, 2), Some(&credentials(TOKEN)), None)
        .expect_err("unknown execution");
    assert_eq!(error.kind, FailureKind::Config);
    assert!(error.message.contains("404"), "message: {error}");
}

#[test]
fn poll_maps_server_error_to_retryable() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(500, r#"{"errcode":500,"errmsg":"db down"}"#)
    });
    let error = adapter()
        .poll(
            &config(server.url(), EXECUTION_ID, 2),
            Some(&credentials(TOKEN)),
            None,
        )
        .expect_err("500");
    assert_eq!(error.kind, FailureKind::Retryable);
}

#[test]
fn poll_rejects_non_json_body_as_retryable() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::new(200, "<html>登录页</html>")
            .with_header("content-type", "text/html")
    });
    let error = adapter()
        .poll(
            &config(server.url(), EXECUTION_ID, 2),
            Some(&credentials(TOKEN)),
            None,
        )
        .expect_err("html body");
    assert_eq!(error.kind, FailureKind::Retryable);
    assert!(error.message.contains("JSON"), "message: {error}");
}

#[test]
fn poll_rejects_wrong_config_types() {
    let server = zentao_server();
    let credentials = credentials(TOKEN);
    let error = adapter()
        .poll(
            &json!({ "base_url": server.url(), "execution_id": "7" }),
            Some(&credentials),
            None,
        )
        .expect_err("execution_id must be integer");
    assert_eq!(error.kind, FailureKind::Config);
}
