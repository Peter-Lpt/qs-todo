//! GitLab adapter 集成测试：本地 mock server（不访问外网、不用真实 token）。
//!
//! 覆盖：测连成功/401、分页与 cursor 推进、`updated_after` 增量、坏条目 dropped、
//! 状态码映射（404=配置错、5xx=可重试）、超时=可重试、配置校验失败。

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use qs_integrations::{
    Adapter, Credentials, FailureKind, GitLabAdapter, HttpConfig, PageCursor, ReqwestTransport,
    Transport,
};

const TOKEN: &str = "glpat-test-token";

fn http_transport() -> Arc<dyn Transport> {
    Arc::new(
        ReqwestTransport::new(&HttpConfig {
            timeout: Duration::from_secs(5),
            no_proxy: true,
        })
        .expect("build reqwest transport"),
    )
}

fn adapter() -> GitLabAdapter {
    GitLabAdapter::with_transport(http_transport())
}

fn config(base_url: &str, per_page: i64) -> Value {
    json!({
        "base_url": base_url,
        "project_id": "group/project",
        "state": "opened",
        "per_page": per_page,
        // 整机高负载时 500ms 会把正常 mock 响应误判成 Retryable（已知偶发），放宽到 3s。
        "timeout_ms": 3000,
    })
}

fn credentials(token: &str) -> Credentials {
    Credentials::from_pairs([("token", token)])
}

/// 正常实例：校验 PRIVATE-TOKEN、/user、两页 issues（第 1 页带 x-next-page）。
fn gitlab_server() -> common::MockServer {
    common::MockServer::start(|request| {
        if request.header("private-token") != Some(TOKEN) {
            return common::MockResponse::json(401, r#"{"message":"401 Unauthorized"}"#);
        }
        match request.path.as_str() {
            "/api/v4/user" => {
                common::MockResponse::json(200, include_str!("fixtures/gitlab_user.json"))
            }
            "/api/v4/projects/group%2Fproject/issues" => match request.query("page").unwrap_or("1")
            {
                "1" => common::MockResponse::json(
                    200,
                    include_str!("fixtures/gitlab_issues_page1.json"),
                )
                .with_header("x-next-page", "2"),
                "2" => common::MockResponse::json(
                    200,
                    include_str!("fixtures/gitlab_issues_page2.json"),
                ),
                _ => common::MockResponse::json(404, r#"{"message":"404 Not Found"}"#),
            },
            _ => common::MockResponse::json(404, r#"{"message":"404 Not Found"}"#),
        }
    })
}

#[test]
fn test_connection_reports_current_user() {
    let server = gitlab_server();
    let outcome = adapter().test_connection(&config(server.url(), 20), Some(&credentials(TOKEN)));

    assert!(outcome.is_ok(), "unexpected outcome: {outcome:?}");
    assert!(
        outcome.detail.contains("@bob"),
        "detail: {}",
        outcome.detail
    );
    let body = outcome.to_json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["state"], json!("ok"));
    assert_eq!(body["error"], Value::Null);
    assert_eq!(body["message"], json!(outcome.detail));
    assert!(body["latency_ms"].as_u64().is_some());
}

#[test]
fn test_connection_with_bad_token_is_needs_auth() {
    let server = gitlab_server();
    let outcome = adapter().test_connection(&config(server.url(), 20), Some(&credentials("wrong")));

    assert_eq!(outcome.kind, Some(FailureKind::NeedsAuth));
    let body = outcome.to_json();
    assert_eq!(body["state"], json!("needs_auth"));
    assert_eq!(body["error"]["code"], json!("needs_auth"));
    assert!(body["message"].as_str().unwrap().contains("401"));
}

#[test]
fn poll_pages_then_advances_watermark_only_after_sweep() {
    let server = gitlab_server();
    let config = config(server.url(), 2);
    let credentials = credentials(TOKEN);

    let first = adapter()
        .poll(&config, Some(&credentials), None)
        .expect("poll page 1");
    assert_eq!(first.items.len(), 2);
    let item = &first.items[0];
    assert_eq!(item.external_id, "1001");
    assert_eq!(item.kind, "issue");
    assert_eq!(item.title, "修复登录接口 500");
    assert_eq!(item.summary.as_deref(), Some("登录偶发 500，需要排查。"));
    assert_eq!(item.status.as_deref(), Some("opened"));
    assert_eq!(
        item.url.as_deref(),
        Some("https://gitlab.example.com/group/project/-/issues/42")
    );
    assert_eq!(item.actor.as_deref(), Some("alice"));
    assert_eq!(item.tags, vec!["bug".to_owned(), "P1".to_owned()]);
    assert_eq!(item.priority, None, "GitLab 无优先级字段，不得编造");
    assert_eq!(item.due_at, None, "due_date 只有日期，不得塞 due_at");
    assert_eq!(item.ext["project_id"], json!(7));
    assert_eq!(item.ext["iid"], json!(42));
    assert_eq!(item.ext["due_date"], json!("2026-12-20"));
    assert_eq!(
        item.source_updated_at.as_deref(),
        Some("2026-12-07T09:15:00.000Z")
    );
    assert!(item.received_at.ends_with('Z'));
    assert!(first.dropped.is_empty());

    let cursor_page2 = first.next_cursor.expect("cursor after page 1");
    let decoded = PageCursor::decode(Some(&cursor_page2));
    assert_eq!(decoded.page, 2);
    assert_eq!(decoded.watermark, None, "逐页时不提交水位");

    let request = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/issues"))
        .expect("issues request recorded");
    assert_eq!(request.query("state"), Some("opened"));
    assert_eq!(request.query("order_by"), Some("updated_at"));
    assert_eq!(request.query("sort"), Some("asc"));
    assert_eq!(request.query("per_page"), Some("2"));
    assert_eq!(request.query("page"), Some("1"));
    assert_eq!(request.query("updated_after"), None);
    assert_eq!(request.header("private-token"), Some(TOKEN));

    let second = adapter()
        .poll(&config, Some(&credentials), Some(&cursor_page2))
        .expect("poll page 2");
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].external_id, "1003");

    let cursor_done = second.next_cursor.expect("cursor after page 2");
    let decoded = PageCursor::decode(Some(&cursor_done));
    assert_eq!(decoded.page, 1, "整轮结束后回第 1 页");
    assert_eq!(
        decoded.watermark.as_deref(),
        Some("2026-12-07T10:00:00.000Z"),
        "水位 = 本轮见过的最大 updated_at"
    );
}

#[test]
fn poll_with_watermark_sends_updated_after() {
    let server = gitlab_server();
    let mut cursor = PageCursor::start();
    cursor.watermark = Some("2026-12-07T10:00:00.000Z".to_owned());

    adapter()
        .poll(
            &config(server.url(), 2),
            Some(&credentials(TOKEN)),
            Some(&cursor.encode()),
        )
        .expect("poll with watermark");

    let request = server
        .requests()
        .into_iter()
        .find(|request| request.path.ends_with("/issues"))
        .expect("issues request recorded");
    assert_eq!(
        request.query("updated_after"),
        Some("2026-12-07T10%3A00%3A00.000Z"),
        "时间参数必须 percent-encode"
    );
}

#[test]
fn poll_drops_invalid_issues_instead_of_failing() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(200, include_str!("fixtures/gitlab_issues_invalid.json"))
    });

    let batch = adapter()
        .poll(&config(server.url(), 3), Some(&credentials(TOKEN)), None)
        .expect("poll");

    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].external_id, "1005");
    assert_eq!(batch.dropped.len(), 2);
    let reasons: Vec<&str> = batch
        .dropped
        .iter()
        .map(|drop| drop.reason.as_str())
        .collect();
    assert!(reasons.contains(&"schema:title"), "reasons: {reasons:?}");
    assert!(reasons.contains(&"schema:id"), "reasons: {reasons:?}");
}

#[test]
fn poll_maps_http_errors() {
    for (status, expected) in [
        (404_u16, FailureKind::Config),
        (500, FailureKind::Retryable),
    ] {
        let server = common::MockServer::start(move |_| {
            common::MockResponse::json(status, r#"{"message":"boom"}"#)
        });
        let error = adapter()
            .poll(&config(server.url(), 2), Some(&credentials(TOKEN)), None)
            .expect_err("must fail");
        assert_eq!(error.kind, expected, "status {status}: {error}");
    }
}

#[test]
fn poll_maps_timeout_to_retryable() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(200, "[]").with_delay(Duration::from_millis(600))
    });
    let mut config = config(server.url(), 2);
    config["timeout_ms"] = json!(100);

    let error = adapter()
        .poll(&config, Some(&credentials(TOKEN)), None)
        .expect_err("must time out");
    assert_eq!(error.kind, FailureKind::Retryable);
    assert!(
        error.message.contains("超时"),
        "message should mention timeout: {error}"
    );
}

#[test]
fn poll_rejects_bad_config_before_network() {
    let server = gitlab_server();
    let credentials = credentials(TOKEN);

    // 缺 base_url
    let error = adapter()
        .poll(&json!({ "project_id": "1" }), Some(&credentials), None)
        .expect_err("missing base_url");
    assert_eq!(error.kind, FailureKind::Config);

    // 未知字段
    let error = adapter()
        .poll(
            &json!({ "base_url": server.url(), "project_id": "1", "bogus": true }),
            Some(&credentials),
            None,
        )
        .expect_err("unknown field");
    assert_eq!(error.kind, FailureKind::Config);

    // 敏感字段进了 config（必须走凭据）
    let error = adapter()
        .poll(
            &json!({ "base_url": server.url(), "project_id": "1", "token": "leak" }),
            Some(&credentials),
            None,
        )
        .expect_err("token in config");
    assert_eq!(error.kind, FailureKind::Config);
    assert!(
        error.message.contains("凭据") || error.message.contains("credentials"),
        "message: {error}"
    );
}

#[test]
fn poll_without_credential_is_needs_auth() {
    let server = gitlab_server();
    let error = adapter()
        .poll(&config(server.url(), 2), None, None)
        .expect_err("missing credential");
    assert_eq!(error.kind, FailureKind::NeedsAuth);
    assert!(
        server.requests().is_empty(),
        "没有凭据时不应发请求（避免把空 token 打到上游）"
    );
}
