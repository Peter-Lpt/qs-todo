//! HTTP 传输层：adapter 只依赖 [`Transport`] 抽象，测试可换成手写 mock server。
//!
//! 为什么抽一层：网络测试不得依赖外网/真实凭据（任务边界），也不许给 adapter 塞
//! `reqwest` 具体类型；`Transport` 是唯一出网点，超时/代理策略集中在 `HttpConfig`。

use std::collections::BTreeMap;
use std::time::Duration;

/// 一次 GET 请求。
#[derive(Debug, Clone, Copy)]
pub struct HttpRequest<'a> {
    /// 完整 URL（已含 query）。
    pub url: &'a str,
    /// 请求头（含凭据头；不得回显）。
    pub headers: &'a [(&'a str, &'a str)],
}

/// HTTP 响应（adapter 只看状态码/分页头/体）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// 状态码。
    pub status: u16,
    /// 响应头（名字小写）。
    pub headers: BTreeMap<String, String>,
    /// 响应体文本。
    pub body: String,
}

impl HttpResponse {
    /// 取响应头（大小写不敏感：本结构统一小写键）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// 2xx。
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// 传输失败类型：决定映射到可重试还是配置错。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// 超时（含连接超时）。可重试。
    Timeout,
    /// 连不上（DNS/拒绝连接/证书握手失败）。可重试。
    Connect,
    /// 其它（构造请求失败、读体失败）。可重试。
    Other,
}

/// 传输层错误（不含凭据；adapter 不许把它原样放进响应之前先脱敏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    /// 失败类型。
    pub kind: TransportErrorKind,
    /// 说明。
    pub message: String,
}

impl TransportError {
    fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// 可重试判定（三类都算可重试：超时/连接/其它瞬时问题）。
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            TransportErrorKind::Timeout | TransportErrorKind::Connect | TransportErrorKind::Other
        )
    }
}

/// 传输抽象：生产用 [`ReqwestTransport`]，测试用手写 mock。
pub trait Transport: Send + Sync {
    /// 发 GET；`timeout` 由 adapter 按 `timeout_ms` 配置传入（ADR-0011 单次 ≤30s）。
    fn get(
        &self,
        request: &HttpRequest<'_>,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError>;

    /// 发 POST（表单/JSON 由调用方在 headers 里声明 Content-Type）。
    ///
    /// 默认实现返回错误：只需要 GET 的 mock 传输层不必实现它。
    fn post(
        &self,
        request: &HttpRequest<'_>,
        body: &str,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let _ = (request, body, timeout);
        Err(TransportError::new(
            TransportErrorKind::Other,
            "this transport does not support POST",
        ))
    }
}

/// HTTP 客户端策略（非敏感，可随配置变化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpConfig {
    /// 连接超时（每个请求的 `timeout` 优先）。
    pub timeout: Duration,
    /// 是否绕开系统代理（本地 mock server 测试必须为 `true`）。
    pub no_proxy: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            no_proxy: false,
        }
    }
}

/// 基于 `reqwest::blocking` 的真实传输层（不引 tokio）。
pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    /// 构造客户端；TLS 初始化失败等属于环境/配置错。
    pub fn new(config: &HttpConfig) -> Result<Self, TransportError> {
        let mut builder = reqwest::blocking::Client::builder()
            .timeout(config.timeout)
            .user_agent(concat!("qs-integrations/", env!("CARGO_PKG_VERSION")));
        if config.no_proxy {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|err| TransportError::new(TransportErrorKind::Other, err.to_string()))?;
        Ok(Self { client })
    }
}

impl ReqwestTransport {
    fn send(
        builder: reqwest::blocking::RequestBuilder,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let response = builder.timeout(timeout).send().map_err(|err| {
            let kind = if err.is_timeout() {
                TransportErrorKind::Timeout
            } else if err.is_connect() {
                TransportErrorKind::Connect
            } else {
                TransportErrorKind::Other
            };
            TransportError::new(kind, err.to_string())
        })?;
        let status = response.status().as_u16();
        let mut response_headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                // 同名头可能重复（Set-Cookie 常见）：用换行保留全部，调用方自行拆分。
                response_headers
                    .entry(name.as_str().to_ascii_lowercase())
                    .and_modify(|existing: &mut String| {
                        existing.push('\n');
                        existing.push_str(text);
                    })
                    .or_insert_with(|| text.to_owned());
            }
        }
        let body = response.text().map_err(|err| {
            TransportError::new(TransportErrorKind::Other, format!("read body: {err}"))
        })?;
        Ok(HttpResponse {
            status,
            headers: response_headers,
            body,
        })
    }
}

impl Transport for ReqwestTransport {
    fn get(
        &self,
        request: &HttpRequest<'_>,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let headers = header_map(request.headers)?;
        Self::send(self.client.get(request.url).headers(headers), timeout)
    }

    fn post(
        &self,
        request: &HttpRequest<'_>,
        body: &str,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let headers = header_map(request.headers)?;
        Self::send(
            self.client
                .post(request.url)
                .headers(headers)
                .body(body.to_owned()),
            timeout,
        )
    }
}

fn header_map(headers: &[(&str, &str)]) -> Result<reqwest::header::HeaderMap, TransportError> {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        let header_name =
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                TransportError::new(
                    TransportErrorKind::Other,
                    format!("invalid header name: {err}"),
                )
            })?;
        let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
            // 不把 value 放进错误：它可能是 token（ADR-0012 N2）。
            TransportError::new(
                TransportErrorKind::Other,
                format!("invalid header value for {header_name}"),
            )
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

/// 拼接 `base + path`（去掉 base 尾部 `/`）。
pub fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// 拼 query（值按 RFC 3986 全量百分号编码；GitLab 要求路径段编码 `%2F`）。
pub fn url_with_query(base: &str, path: &str, query: &[(&str, &str)]) -> String {
    let mut url = join_url(base, path);
    if query.is_empty() {
        return url;
    }
    url.push('?');
    for (index, (name, value)) in query.iter().enumerate() {
        if index > 0 {
            url.push('&');
        }
        url.push_str(&encode_component(name));
        url.push('=');
        url.push_str(&encode_component(value));
    }
    url
}

/// RFC 3986 unreserved 之外全部编码（`:`→`%3A`、`/`→`%2F`）。
pub fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_path_segments_and_query_values() {
        assert_eq!(encode_component("group/project"), "group%2Fproject");
        assert_eq!(
            encode_component("2026-12-08T09:00:00.000Z"),
            "2026-12-08T09%3A00%3A00.000Z"
        );
    }

    #[test]
    fn builds_url_with_query() {
        let url = url_with_query(
            "http://127.0.0.1:8080/",
            "api/v4/projects/1/issues",
            &[("state", "opened"), ("page", "2")],
        );
        assert_eq!(
            url,
            "http://127.0.0.1:8080/api/v4/projects/1/issues?state=opened&page=2"
        );
    }
}
