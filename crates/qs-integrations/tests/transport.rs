//! 真实传输层（`reqwest`）对着本地 mock server 的行为测试。
//!
//! 只验证「适配器依赖的那部分 HTTP 语义」：状态码、响应头小写化、超时/连接失败分类。

mod common;

use std::time::Duration;

use qs_integrations::{HttpConfig, HttpRequest, ReqwestTransport, Transport, TransportErrorKind};

fn transport(timeout: Duration) -> ReqwestTransport {
    ReqwestTransport::new(&HttpConfig {
        timeout,
        no_proxy: true,
    })
    .expect("build transport")
}

#[test]
fn reads_status_headers_and_body() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(200, r#"{"ok":true}"#)
            .with_header("X-Next-Page", "2")
            .with_header("X-Total-Pages", "3")
    });
    let transport = transport(Duration::from_secs(2));
    let url = format!("{}/api/v4/projects/1/issues", server.url());
    let headers: [(&str, &str); 1] = [("PRIVATE-TOKEN", "glpat-test")];

    let response = transport
        .get(
            &HttpRequest {
                url: &url,
                headers: &headers,
            },
            Duration::from_secs(2),
        )
        .expect("response");

    assert_eq!(response.status, 200);
    assert!(response.is_success());
    // 头名统一小写，adapter 直接按小写取。
    assert_eq!(response.header("x-next-page"), Some("2"));
    assert_eq!(response.header("X-NEXT-PAGE"), Some("2"));
    assert_eq!(response.body, r#"{"ok":true}"#);

    let request = server.requests().into_iter().next().expect("recorded");
    assert_eq!(request.method, "GET");
    assert_eq!(request.header("private-token"), Some("glpat-test"));
}

#[test]
fn maps_non_2xx_status_through() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(401, r#"{"message":"401 Unauthorized"}"#)
    });
    let transport = transport(Duration::from_secs(2));
    let url = format!("{}/api/v4/user", server.url());

    let response = transport
        .get(
            &HttpRequest {
                url: &url,
                headers: &[],
            },
            Duration::from_secs(2),
        )
        .expect("response");

    assert_eq!(response.status, 401);
    assert!(!response.is_success());
}

#[test]
fn maps_timeout() {
    let server = common::MockServer::start(|_| {
        common::MockResponse::json(200, "[]").with_delay(Duration::from_millis(500))
    });
    let transport = transport(Duration::from_secs(2));
    let url = format!("{}/slow", server.url());

    let error = transport
        .get(
            &HttpRequest {
                url: &url,
                headers: &[],
            },
            Duration::from_millis(100),
        )
        .expect_err("must time out");

    assert_eq!(error.kind, TransportErrorKind::Timeout);
    assert!(error.is_retryable());
}

#[test]
fn maps_refused_connection() {
    // 占一个端口再释放，得到一个「确定没人监听」的地址。
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe port");
    let address = listener.local_addr().expect("probe address");
    drop(listener);

    let transport = transport(Duration::from_secs(2));
    let url = format!("http://{address}/api/v4/user");
    let error = transport
        .get(
            &HttpRequest {
                url: &url,
                headers: &[],
            },
            Duration::from_secs(2),
        )
        .expect_err("connection refused");

    assert_eq!(error.kind, TransportErrorKind::Connect);
    assert!(error.is_retryable());
}
