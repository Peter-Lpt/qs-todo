//! Agent 接入：hook 事件映射、runner 命令构造、execution 缓存。
//!
//! 这里只做「把 agent 生命周期事件翻译成 qs 命令」与「拉起子进程」的纯逻辑，
//! 不直连数据库（ADR-0014 A1：只出现 `qs ...` 命令与 HTTP）。

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use serde_json::Value;

/// hook 一次事件要执行的 qs 动作。
#[derive(Debug, Clone, PartialEq)]
pub enum HookAction {
    /// 会话开始：claim（execution.attach）。
    Claim {
        task_id: String,
        session_id: String,
        runner: String,
    },
    /// 会话进行中：beat（execution.heartbeat）。
    Beat { task_id: String },
    /// 会话结束：detach（execution.finish，不完成任务）。
    Detach { execution_id: Option<String> },
    /// 不认识的事件：fail-open 的空操作。
    Noop { reason: String },
}

/// 从 hook stdin JSON + 环境变量解析事件映射。
///
/// - 任务 id 优先取 JSON 的 `task_id`，其次环境变量 `QS_TASK_ID`；
/// - 会话 id 优先取 JSON 的 `session_id`，其次环境变量 `QS_SESSION_ID`；
/// - 事件名按小写前缀匹配，兼容 Claude 版本差异（SessionStart/SessionEnd/Stop/PostToolUse）。
pub fn hook_action(
    provider: &str,
    event: &str,
    payload: &Value,
    task_env: Option<&str>,
    session_env: Option<&str>,
) -> HookAction {
    let lower = event.to_ascii_lowercase();
    let task_id = payload["task_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| task_env.map(str::to_owned));
    let session_id = payload["session_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| session_env.map(str::to_owned));

    if lower.contains("sessionstart") || lower == "start" {
        let Some(task_id) = task_id else {
            return HookAction::Noop {
                reason: "missing task id (QS_TASK_ID)".to_owned(),
            };
        };
        let Some(session_id) = session_id else {
            return HookAction::Noop {
                reason: "missing session id (QS_SESSION_ID)".to_owned(),
            };
        };
        return HookAction::Claim {
            task_id,
            session_id,
            runner: provider.to_owned(),
        };
    }
    if lower.contains("sessionend") || lower == "end" {
        return HookAction::Detach {
            execution_id: session_id.and_then(|sid| read_execution(&sid)),
        };
    }
    if lower.contains("stop") || lower.contains("posttooluse") || lower == "beat" {
        let Some(task_id) = task_id else {
            return HookAction::Noop {
                reason: "missing task id (QS_TASK_ID)".to_owned(),
            };
        };
        return HookAction::Beat { task_id };
    }
    HookAction::Noop {
        reason: format!("unmapped event: {event}"),
    }
}

/// 子进程命令：默认 dsh / claude 的原生调用；测试与自定义用 `QS_SPAWN_CMD`（`sh -c`）覆盖。
pub fn runner_argv(runner: &str, prompt: &str, session_id: &str) -> Result<Vec<String>> {
    if let Ok(command) = std::env::var("QS_SPAWN_CMD")
        && !command.trim().is_empty()
    {
        return Ok(vec!["sh".to_owned(), "-c".to_owned(), command]);
    }
    match runner {
        "dsh" => Ok(vec![
            "dsh".to_owned(),
            "--profile".to_owned(),
            "headless".to_owned(),
            "--json".to_owned(),
            prompt.to_owned(),
        ]),
        "claude" => Ok(vec![
            "claude".to_owned(),
            "-p".to_owned(),
            prompt.to_owned(),
            "--session-id".to_owned(),
            session_id.to_owned(),
        ]),
        other => Err(anyhow!("unknown runner: {other}（支持 dsh / claude）")),
    }
}

/// claim 结果 → execution id（批次 changes 里 entity=execution 的 entity_id）。
pub fn execution_id_of(batch: &Value) -> Option<String> {
    batch["changes"]
        .as_array()?
        .iter()
        .find(|change| change["entity"] == Value::String("execution".to_owned()))
        .and_then(|change| change["entity_id"].as_str())
        .map(str::to_owned)
}

/// 会话 → execution 缓存（hook SessionStart 写、SessionEnd 读；fail-open 由调用方兜底）。
fn exec_cache_path(session_id: &str) -> PathBuf {
    let base = std::env::var("QS_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("qs-agent"));
    base.join(format!("exec-{session_id}"))
}

pub fn write_execution(session_id: &str, execution_id: &str) -> Result<()> {
    let path = exec_cache_path(session_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| anyhow!("create state dir failed: {err}"))?;
    }
    std::fs::write(&path, execution_id).map_err(|err| anyhow!("write exec cache failed: {err}"))
}

pub fn read_execution(session_id: &str) -> Option<String> {
    std::fs::read_to_string(exec_cache_path(session_id))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_start_maps_to_claim_with_runner() {
        let payload = json!({"session_id": "sess-9"});
        let action = hook_action("claude", "SessionStart", &payload, Some("task-1"), None);
        assert_eq!(
            action,
            HookAction::Claim {
                task_id: "task-1".to_owned(),
                session_id: "sess-9".to_owned(),
                runner: "claude".to_owned()
            }
        );
    }

    #[test]
    fn stop_and_post_tool_use_map_to_beat() {
        let payload = json!({"task_id": "task-1"});
        for event in ["Stop", "PostToolUse"] {
            assert_eq!(
                hook_action("claude", event, &payload, None, None),
                HookAction::Beat {
                    task_id: "task-1".to_owned()
                }
            );
        }
    }

    #[test]
    fn session_end_maps_to_detach_and_missing_task_is_noop() {
        write_execution("sess-x", "exec-x").expect("write");
        let payload = json!({"session_id": "sess-x"});
        assert_eq!(
            hook_action("claude", "SessionEnd", &payload, None, None),
            HookAction::Detach {
                execution_id: Some("exec-x".to_owned())
            }
        );
        assert!(matches!(
            hook_action("claude", "SessionStart", &json!({}), None, None),
            HookAction::Noop { .. }
        ));
    }

    #[test]
    fn runner_defaults() {
        let dsh = runner_argv("dsh", "写周报", "s1").expect("dsh");
        assert_eq!(dsh[0], "dsh");
        assert_eq!(dsh[4], "写周报");
        let claude = runner_argv("claude", "写周报", "s1").expect("claude");
        assert_eq!(claude[0], "claude");
        assert!(runner_argv("nope", "x", "s").is_err());
    }
}
