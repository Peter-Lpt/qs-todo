//! 外部 command 插件运行时（ADR-0021 transport=command）。
//!
//! 进程契约（v1）：
//! - stdin：一行 JSON `{api_version, plugin_id, capability, config, credentials, cursor, limit, deadline_ms}`；
//! - stdout：一行 JSON（`{"items":[...],"next_cursor":...,"dropped":[...],"note":...}`）；
//! - stderr：只进日志（截断 4KiB，不落盘）；
//! - 退出码：0=成功、2=配置错、3=需登录、其它=可重试；
//! - 环境：白名单（PATH/HOME/LANG/LC_ALL/TMPDIR/TZ + manifest.env_allow）；
//! - 超时：kill 整个进程组（插件起的子进程一并回收）；
//! - 凭据只走 stdin，不出现在命令行参数/环境变量里。

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{Config, Credentials};
use crate::error::{AdapterError, FailureKind, TestOutcome};
use crate::item::PollBatch;
use crate::plugin::{
    API_VERSION, Manifest, Transport, failure_kind_from_state, poll_batch_from_json,
};

/// 基础环境白名单（插件要别的变量必须在 manifest.env_allow 声明）。
const ENV_ALLOW: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"];
/// stderr 进错误消息的最大字节数。
const MAX_STDERR_BYTES: usize = 4096;
/// 等待 stdout/stderr 读完的额外时间（进程退出后管道应立刻关闭）。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// 轮询子进程状态间隔。
const WAIT_INTERVAL: Duration = Duration::from_millis(10);

/// 测连：跑 `capability=test`，把插件自报状态映射成 [`TestOutcome`]。
pub fn test(
    manifest: &Manifest,
    dir: Option<&Path>,
    config: &Config,
    credential: Option<&Credentials>,
) -> TestOutcome {
    let started = Instant::now();
    match invoke(manifest, dir, "test", config, credential, None) {
        Ok(value) => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("插件可用")
                .to_owned();
            if ok {
                TestOutcome::ok(started.elapsed().as_millis() as u64, message)
            } else {
                let state = value
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let kind = failure_kind_from_state(state).unwrap_or(FailureKind::Retryable);
                TestOutcome::failed(
                    started.elapsed().as_millis() as u64,
                    AdapterError { kind, message },
                )
            }
        }
        Err(error) => TestOutcome::failed(started.elapsed().as_millis() as u64, error),
    }
}

/// 拉取一页：跑 `capability=poll`，把 stdout 转成 [`PollBatch`]。
pub fn poll(
    manifest: &Manifest,
    dir: Option<&Path>,
    config: &Config,
    credential: Option<&Credentials>,
    cursor: Option<&str>,
) -> Result<PollBatch, AdapterError> {
    let value = invoke(manifest, dir, "poll", config, credential, cursor)?;
    let mut batch = poll_batch_from_json(manifest, &value)?;
    if batch.next_cursor.is_none() {
        // 插件可以选择不续跑；没有 cursor 时内核按「已完成」处理，这里不伪造。
        batch
            .note
            .get_or_insert_with(|| "插件未返回 next_cursor".to_owned());
    }
    Ok(batch)
}

/// 执行一次插件进程并解析 stdout JSON。
fn invoke(
    manifest: &Manifest,
    dir: Option<&Path>,
    capability: &str,
    config: &Config,
    credential: Option<&Credentials>,
    cursor: Option<&str>,
) -> Result<Value, AdapterError> {
    let (program_key, env_allow) = match &manifest.transport {
        Transport::Command {
            program, env_allow, ..
        } => (program.clone(), env_allow.clone()),
        Transport::Builtin { .. } => {
            return Err(AdapterError::config("builtin 插件不能走 command 运行时"));
        }
    };
    let program = config
        .get(&program_key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            AdapterError::config(format!(
                "本机路径未配置：{program_key}（在 machine.json 的 locators 里设置）"
            ))
        })?
        .to_owned();

    let timeout = manifest.command_timeout();
    let limit = manifest.poll_limit();
    let args = expand_args(manifest, dir, limit)?;
    let payload = json!({
        "api_version": API_VERSION,
        "plugin_id": manifest.id,
        "capability": capability,
        "config": config,
        "credentials": credential.map(Credentials::to_json),
        "cursor": cursor,
        "limit": limit,
        "deadline_ms": timeout.as_millis() as u64,
    });
    let stdin_bytes = serde_json::to_vec(&payload)
        .map_err(|error| AdapterError::config(format!("插件输入序列化失败：{error}")))?;

    let started = Instant::now();
    let mut command = Command::new(&program);
    command
        .args(&args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in ENV_ALLOW
        .iter()
        .copied()
        .chain(env_allow.iter().map(String::as_str))
    {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec 里只调用 async-signal-safe 的 setsid；失败通过 io::Error 返回。
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .map_err(|error| AdapterError::config(format!("无法启动插件程序 {program}：{error}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AdapterError::config("插件 stdin 不可用"))?;
    thread::spawn(move || {
        let _ = stdin.write_all(&stdin_bytes);
    });

    let (tx, rx) = mpsc::channel::<(bool, Result<Vec<u8>, String>)>();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        let cap = manifest.limits.max_stdout_bytes;
        thread::spawn(move || {
            let mut buffer = Vec::new();
            let result = stdout
                .take(cap as u64 + 1)
                .read_to_end(&mut buffer)
                .map(|_| buffer)
                .map_err(|error| error.to_string());
            let _ = tx.send((true, result));
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut buffer = Vec::new();
            let result = stderr
                .take(MAX_STDERR_BYTES as u64 * 4)
                .read_to_end(&mut buffer)
                .map(|_| buffer)
                .map_err(|error| error.to_string());
            let _ = tx.send((false, result));
        });
    }
    drop(tx);

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_process_group(&mut child);
                    let _ = child.wait();
                    return Err(AdapterError::retryable(format!(
                        "插件执行超时（{}ms）",
                        timeout.as_millis()
                    )));
                }
                thread::sleep(WAIT_INTERVAL);
            }
            Err(error) => {
                kill_process_group(&mut child);
                return Err(AdapterError::retryable(format!(
                    "等待插件进程失败：{error}"
                )));
            }
        }
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok((true, Ok(mut bytes))) => stdout.append(&mut bytes),
            Ok((true, Err(error))) => {
                return Err(AdapterError::retryable(format!(
                    "读取插件 stdout 失败：{error}"
                )));
            }
            Ok((false, Ok(mut bytes))) => stderr.append(&mut bytes),
            Ok((false, Err(_))) => {}
            Err(_) => break,
        }
    }

    let code = status.code().unwrap_or(-1);
    let stderr_text = clip(&String::from_utf8_lossy(&stderr), MAX_STDERR_BYTES);
    if code != 0 {
        let kind = match code {
            2 => FailureKind::Config,
            3 => FailureKind::NeedsAuth,
            _ => FailureKind::Retryable,
        };
        let message = parse_message(&stdout)
            .filter(|message| !message.trim().is_empty())
            .or_else(|| (!stderr_text.trim().is_empty()).then_some(stderr_text))
            .unwrap_or_else(|| format!("插件退出码 {code}"));
        return Err(AdapterError { kind, message });
    }
    if stdout.len() > manifest.limits.max_stdout_bytes {
        return Err(AdapterError::config(format!(
            "插件 stdout 超过上限 {} 字节",
            manifest.limits.max_stdout_bytes
        )));
    }
    let text =
        String::from_utf8(stdout).map_err(|_| AdapterError::config("插件 stdout 不是 UTF-8"))?;
    parse_json(&text)
}

fn expand_args(
    manifest: &Manifest,
    dir: Option<&Path>,
    limit: usize,
) -> Result<Vec<String>, AdapterError> {
    let Transport::Command { args, .. } = &manifest.transport else {
        return Ok(Vec::new());
    };
    let dir_text = dir
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut expanded = Vec::with_capacity(args.len());
    for arg in args {
        if arg.contains("{plugin_dir}") && dir_text.is_empty() {
            return Err(AdapterError::config(
                "manifest 用了 {plugin_dir} 但不是从目录加载的插件",
            ));
        }
        expanded.push(
            arg.replace("{plugin_dir}", &dir_text)
                .replace("{limit}", &limit.to_string()),
        );
    }
    Ok(expanded)
}

fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // 负 pid = 整个进程组（pre_exec 里的 setsid 让它自成一个组）。
        let pid = child.id() as i32;
        // SAFETY: kill 只接收合法 pid 与信号常量；失败被忽略（进程可能已退出）。
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

fn parse_json(text: &str) -> Result<Value, AdapterError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AdapterError::config("插件 stdout 为空"));
    }
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok(value);
    }
    let last_line = trimmed
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(trimmed);
    serde_json::from_str(last_line)
        .map_err(|error| AdapterError::config(format!("插件 stdout 不是合法 JSON：{error}")))
}

fn parse_message(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let value = parse_json(&text).ok()?;
    for key in ["message", "error"] {
        if let Some(message) = value.get(key).and_then(Value::as_str) {
            return Some(message.to_owned());
        }
    }
    None
}

fn clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{Manifest, Plugin};
    use serde_json::json;

    fn write_script(body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "qs-plugin-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).expect("temp dir");
        let script = base.join("run.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat >/dev/null\n{body}\n")).expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        (base, script)
    }

    fn demo_manifest(dir: &std::path::Path, timeout_ms: u64) -> Manifest {
        let mut manifest = Manifest::builtin(
            "demo.command",
            "Demo",
            "demo",
            json!({
                "type": "object",
                "properties": {
                    "python": { "type": "string", "x-locator": true, "default": "python3" }
                }
            }),
        );
        manifest.requires.locator = vec!["python".to_owned()];
        manifest.transport = Transport::Command {
            program: "python".to_owned(),
            args: vec!["{plugin_dir}/run.sh".to_owned()],
            env_allow: vec![],
            timeout_ms: Some(timeout_ms),
        };
        let _ = dir;
        manifest
    }

    #[test]
    fn runs_plugin_and_parses_items() {
        let (base, script) = write_script(
            r#"echo '{"items":[{"external_id":"1","title":"hello","status":"opened"}],"next_cursor":null}'"#,
        );
        let manifest = demo_manifest(&base, 5000);
        let plugin = Plugin::external(manifest.clone(), Some(base.clone())).expect("plugin");
        let mut config = json!({});
        config["python"] = json!(script.to_string_lossy());
        let batch = plugin
            .poll(&config, None, None)
            .expect("poll should succeed");
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].title, "hello");
        // status_map 为空时状态归 other（不猜）。
        assert_eq!(batch.items[0].state.as_deref(), Some("other"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn maps_exit_codes_and_timeout() {
        let (base, script) = write_script("echo '{\"message\":\"token expired\"}' >&2; exit 3");
        let manifest = demo_manifest(&base, 5000);
        let plugin = Plugin::external(manifest, Some(base.clone())).expect("plugin");
        let mut config = json!({});
        config["python"] = json!(script.to_string_lossy());
        let error = plugin.poll(&config, None, None).expect_err("needs auth");
        assert_eq!(error.kind, FailureKind::NeedsAuth);
        assert!(error.message.contains("token expired"));
        let _ = std::fs::remove_dir_all(base);

        let (base, script) = write_script("sleep 2; echo '{}'");
        let manifest = demo_manifest(&base, 100);
        let plugin = Plugin::external(manifest, Some(base.clone())).expect("plugin");
        let mut config = json!({});
        config["python"] = json!(script.to_string_lossy());
        let error = plugin.poll(&config, None, None).expect_err("timeout");
        assert_eq!(error.kind, FailureKind::Retryable);
        assert!(error.message.contains("超时"), "{}", error.message);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn missing_locator_is_config_error() {
        let (base, _script) = write_script("true");
        let manifest = demo_manifest(&base, 5000);
        let plugin = Plugin::external(manifest, Some(base.clone())).expect("plugin");
        let error = plugin.poll(&json!({}), None, None).expect_err("missing");
        assert_eq!(error.kind, FailureKind::Config);
        let _ = std::fs::remove_dir_all(base);
    }
}
