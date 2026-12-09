//! 本地 mock HTTP/1.1 server（任务边界：网络测试不碰外网、不要真实凭据）。
//!
//! 手写 `TcpListener` 而非起服务框架：只服务于「一个请求一条连接」的同步客户端，
//! 行为一眼可读、断言的是真实字节（状态行/头/体），避免测试与被测都依赖同一个框架。

#![allow(dead_code)] // 每个集成测试各自 `mod common;`，用不到的辅助函数会重复告警。

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 服务器记录的请求（断言用：URL、方法、头）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequest {
    /// 方法（GET）。
    pub method: String,
    /// 路径（不含 query）。
    pub path: String,
    /// query 参数（已 percent-decode 的简化版：不解码，按原样保存）。
    pub query: BTreeMap<String, String>,
    /// 请求头（名字小写）。
    pub headers: BTreeMap<String, String>,
}

impl RecordedRequest {
    /// 取请求头（大小写不敏感）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// 取 query 参数。
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

/// 脚本化响应。
#[derive(Debug, Clone)]
pub struct MockResponse {
    /// 状态码。
    pub status: u16,
    /// 额外响应头。
    pub headers: Vec<(String, String)>,
    /// 响应体。
    pub body: String,
    /// 延迟（模拟超时）。
    pub delay: Option<Duration>,
}

impl MockResponse {
    /// 构造响应。
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            delay: None,
        }
    }

    /// JSON 响应。
    pub fn json(status: u16, body: &str) -> Self {
        Self::new(status, body).with_header("content-type", "application/json")
    }

    /// 加响应头。
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// 加延迟（配合适配器 `timeout_ms` 触发超时路径）。
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

/// 后台 mock server；`Drop` 时停线程。
pub struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// 启动；`handler` 对每个请求返回响应。
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock port");
        let address = listener.local_addr().expect("mock address");
        listener
            .set_nonblocking(true)
            .expect("mock listener nonblocking");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let requests_in_thread = requests.clone();
        let stop_in_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_in_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        if let Some(request) = read_request(&mut stream) {
                            requests_in_thread
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(request.clone());
                            let response = handler(&request);
                            write_response(&mut stream, &response);
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{address}"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// base URL（`http://127.0.0.1:<port>`）。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 已收到的请求（按到达顺序）。
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 读一个请求（头部读到空行为止，GET 无体）。
fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut lines = text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let (path, query) = split_target(&target);
    let mut headers = BTreeMap::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some(RecordedRequest {
        method,
        path,
        query,
        headers,
    })
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, query_text) = match target.split_once('?') {
        Some((path, query_text)) => (path, Some(query_text)),
        None => (target, None),
    };
    let mut query = BTreeMap::new();
    if let Some(query_text) = query_text {
        for pair in query_text.split('&') {
            if let Some((name, value)) = pair.split_once('=') {
                query.insert(name.to_owned(), value.to_owned());
            }
        }
    }
    (path.to_owned(), query)
}

fn write_response(stream: &mut TcpStream, response: &MockResponse) {
    if let Some(delay) = response.delay {
        thread::sleep(delay);
    }
    let reason = match response.status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Response",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(response.body.as_bytes());
    let _ = stream.flush();
}
