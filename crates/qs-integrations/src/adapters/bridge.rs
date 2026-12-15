//! 本机 CLI 桥接：阻塞执行命令、解析 JSON、按 stderr 归类失败。
//!
//! 三个 pull adapter（`zentao_bugs`/`pif`/`wps`）共用这套执行器：本机已有登录态
//! （禅道 cookie、AWS sid、WPS token），adapter 不新增任何密钥字段，只调用既有 CLI。
//!
//! 失败分类（ADR-0011 退出码语义）：
//! - 超时 → `retryable`（并 kill 子进程，不留僵尸）；
//! - 非零退出 → stderr/`stdout` 命中登录/鉴权关键字 → `needs_auth`，否则 `config`；
//! - 输出不是 JSON → `config`（CLI 契约变了/打到了帮助文本）；
//! - 命令不存在/无法执行 → `config`（配置里的路径写错）。
//!
//! 超时不用新依赖：`try_wait` 轮询 + 读线程把管道读空（子进程写满 pipe 不会卡死）。

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::AdapterError;

/// 一条本机命令的执行结果（stdout/stderr 原样，未裁剪）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// 标准输出。
    pub stdout: String,
    /// 标准错误。
    pub stderr: String,
    /// 退出码（超时/信号终止时可能为 -1）。
    pub code: i32,
}

/// 执行本机命令并等到结束；超过 `timeout` 则 kill 并返回 `retryable`。
pub fn run(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<CommandOutput, AdapterError> {
    run_inner(program, args, None, timeout)
}

/// 执行本机命令，把 `input` 从 stdin 送入（用于项目内置脚本，不落临时文件）。
pub fn run_with_stdin(
    program: &str,
    args: &[String],
    input: &str,
    timeout: Duration,
) -> Result<CommandOutput, AdapterError> {
    run_inner(program, args, Some(input), timeout)
}

fn run_inner(
    program: &str,
    args: &[String],
    stdin_text: Option<&str>,
    timeout: Duration,
) -> Result<CommandOutput, AdapterError> {
    let program = expand_tilde(program);
    let mut command = Command::new(&program);
    command
        .args(args)
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        AdapterError::config(format!(
            "无法执行本机命令 {program}: {error}（检查配置里的路径）"
        ))
    })?;

    let (sender, receiver) = mpsc::channel::<(u8, String)>();
    if let Some(stdout) = child.stdout.take() {
        read_async(stdout, 0, sender.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        read_async(stderr, 1, sender);
    }
    if let Some(text) = stdin_text
        && let Some(mut pipe) = child.stdin.take()
    {
        let text = text.to_owned();
        // 单独写线程：子进程不读 stdin 或提前退出时不会卡住主流程。
        thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                // 超时：kill 后仍要 wait，避免僵尸；读线程不 join（可能有孙进程占着管道）。
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                let _ = child.kill();
                return Err(AdapterError::config(format!(
                    "等待本机命令 {program} 失败: {error}"
                )));
            }
        }
    };

    let (stdout, stderr) = collect_output(receiver);
    let Some(status) = status else {
        return Err(AdapterError::retryable(format!(
            "本机命令 {program} 超时（{} ms），已终止",
            timeout.as_millis()
        )));
    };
    let output = CommandOutput {
        stdout,
        stderr,
        code: status.code().unwrap_or(-1),
    };
    if !status.success() {
        return Err(classify_exit(&program, &output));
    }
    Ok(output)
}

/// 执行命令并把 stdout 解析成 JSON。
pub fn run_json(program: &str, args: &[String], timeout: Duration) -> Result<Value, AdapterError> {
    let output = run(program, args, timeout)?;
    parse_json(program, &output)
}

/// 从 stdin 送入脚本文本并解析 stdout JSON。
pub fn run_json_with_stdin(
    program: &str,
    args: &[String],
    input: &str,
    timeout: Duration,
) -> Result<Value, AdapterError> {
    let output = run_with_stdin(program, args, input, timeout)?;
    parse_json(program, &output)
}

fn parse_json(program: &str, output: &CommandOutput) -> Result<Value, AdapterError> {
    let text = output.stdout.trim();
    if text.is_empty() {
        return Err(AdapterError::config(format!(
            "{program} 没有输出 JSON（stderr: {}）",
            clip(&output.stderr, 200)
        )));
    }
    serde_json::from_str(text).map_err(|error| {
        AdapterError::config(format!(
            "{program} 输出不是合法 JSON: {error}；开头: {}",
            clip(text, 160)
        ))
    })
}

/// CLI 常见的 `{"code": 0|401|... , "msg": ...}` 信封：非 0 映射失败态。
///
/// 只认数字 `code`（禅道 `--raw` 是裸数组、PIF 输出没有 `code`，都在这里跳过）。
pub fn ensure_success(body: &Value, service: &str) -> Result<(), AdapterError> {
    let Some(code) = body.get("code").and_then(Value::as_i64) else {
        return Ok(());
    };
    if code == 0 {
        return Ok(());
    }
    let message = body
        .get("msg")
        .or_else(|| body.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("未给出错误信息");
    Err(match code {
        401 | 403 => AdapterError::needs_auth(format!("{service} 返回 code {code}：{message}")),
        400 | 404 => AdapterError::config(format!("{service} 返回 code {code}：{message}")),
        _ => AdapterError::retryable(format!("{service} 返回 code {code}：{message}")),
    })
}

/// 展开 `~/` 前缀（`std::process::Command` 不经过 shell，不会自动展开）。
pub fn expand_tilde(path: &str) -> String {
    let path = path.trim();
    if path == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| path.to_owned());
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    path.to_owned()
}

/// stderr 命中登录/鉴权关键字 → `needs_auth`；其余非零退出按配置错（不猜成网络错）。
fn classify_exit(program: &str, output: &CommandOutput) -> AdapterError {
    let detail = if output.stderr.trim().is_empty() {
        output.stdout.as_str()
    } else {
        output.stderr.as_str()
    };
    let message = format!(
        "{program} 退出码 {}：{}",
        output.code,
        clip(detail.trim(), 400)
    );
    if looks_like_auth(detail) {
        AdapterError::needs_auth(message)
    } else {
        AdapterError::config(message)
    }
}

/// 登录态失效的典型措辞（中英混排）；命中即让用户重新登录，而不是无限重试。
fn looks_like_auth(text: &str) -> bool {
    let lower = text.to_lowercase();
    const NEEDLES: [&str; 20] = [
        "401",
        "403",
        "unauthorized",
        "forbidden",
        "login",
        "log in",
        "sign in",
        "auth",
        "credential",
        "token",
        "sid",
        "session",
        "未登录",
        "请登录",
        "登录失效",
        "登录过期",
        "重新登录",
        "认证失败",
        "授权失败",
        "密码",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// 起一个线程把管道读空；结果通过 channel 回传（超时后不 join，避免被孙进程卡住）。
fn read_async<R: Read + Send + 'static>(mut reader: R, tag: u8, sender: Sender<(u8, String)>) {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = reader.read_to_end(&mut buffer);
        let _ = sender.send((tag, String::from_utf8_lossy(&buffer).into_owned()));
    });
}

/// 收 stdout/stderr；最多等 1 秒（正常退出时管道已关闭，读线程随即结束）。
fn collect_output(receiver: mpsc::Receiver<(u8, String)>) -> (String, String) {
    let mut stdout = None;
    let mut stderr = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while (stdout.is_none() || stderr.is_none()) && Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(left) {
            Ok((0, text)) => stdout = Some(text),
            Ok((_, text)) => stderr = Some(text),
            Err(_) => break,
        }
    }
    (stdout.unwrap_or_default(), stderr.unwrap_or_default())
}

/// 错误信息里截断长输出；按字符截断，避免切在 UTF-8 中间 panic。
fn clip(text: &str, max_chars: usize) -> String {
    let mut clipped: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        clipped.push('…');
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn script(body: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("qs-bridge-unit-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("fake.sh");
        fs::write(&path, body).expect("write script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        path
    }

    #[test]
    fn parses_json_and_expands_tilde() {
        let path = script("#!/bin/sh\nprintf '{\"items\":[1,2]}'\n");
        let value = run_json(
            "sh",
            &[path.to_string_lossy().into_owned()],
            Duration::from_secs(5),
        )
        .expect("json");
        assert_eq!(value["items"].as_array().map(Vec::len), Some(2));
        assert!(expand_tilde("~/x").ends_with("/x"));
    }

    #[test]
    fn feeds_stdin_to_command() {
        let args = ["-c".to_owned(), "cat".to_owned()];
        let value = run_json_with_stdin("sh", &args, r#"{"items":[1,2]}"#, Duration::from_secs(5))
            .expect("json from stdin");
        assert_eq!(value["items"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn classifies_auth_and_config_exits() {
        let auth = script("#!/bin/sh\necho '请重新登录：sid 已过期' >&2\nexit 1\n");
        let error = run(
            "sh",
            &[auth.to_string_lossy().into_owned()],
            Duration::from_secs(5),
        )
        .expect_err("must fail");
        assert_eq!(error.kind, crate::error::FailureKind::NeedsAuth);

        let config = script("#!/bin/sh\necho '参数不支持' >&2\nexit 2\n");
        let error = run(
            "sh",
            &[config.to_string_lossy().into_owned()],
            Duration::from_secs(5),
        )
        .expect_err("must fail");
        assert_eq!(error.kind, crate::error::FailureKind::Config);
    }

    #[test]
    fn times_out_as_retryable() {
        let slow = script("#!/bin/sh\nsleep 3\n");
        let started = Instant::now();
        let error = run(
            "sh",
            &[slow.to_string_lossy().into_owned()],
            Duration::from_millis(150),
        )
        .expect_err("must time out");
        assert_eq!(error.kind, crate::error::FailureKind::Retryable);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "超时应在 150ms 左右返回，而不是等子进程"
        );
    }

    #[test]
    fn rejects_invalid_json_and_missing_command() {
        let invalid = script("#!/bin/sh\necho 'not json'\n");
        let error = run_json(
            "sh",
            &[invalid.to_string_lossy().into_owned()],
            Duration::from_secs(5),
        )
        .expect_err("invalid json");
        assert_eq!(error.kind, crate::error::FailureKind::Config);

        let error = run_json("definitely-not-a-real-command", &[], Duration::from_secs(1))
            .expect_err("missing command");
        assert_eq!(error.kind, crate::error::FailureKind::Config);
    }

    #[test]
    fn maps_cli_envelope_codes() {
        assert!(ensure_success(&serde_json::json!({ "code": 0 }), "wps").is_ok());
        assert_eq!(
            ensure_success(&serde_json::json!({ "code": 401 }), "wps")
                .expect_err("401")
                .kind,
            crate::error::FailureKind::NeedsAuth
        );
        assert_eq!(
            ensure_success(&serde_json::json!({ "code": 500 }), "wps")
                .expect_err("500")
                .kind,
            crate::error::FailureKind::Retryable
        );
        assert!(ensure_success(&serde_json::json!({ "code": "x" }), "wps").is_ok());
    }
}
