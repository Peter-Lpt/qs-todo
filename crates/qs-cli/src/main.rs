//! `qs` 命令行入口：解析全局参数，子命令逻辑在 `qs_cli` lib。

use std::io::Read;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use qs_cli::agent;
use qs_cli::{Client, EXIT_UNREACHABLE, Unreachable};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(err) => {
            if err.downcast_ref::<Unreachable>().is_some() {
                eprintln!("qs: {err}");
                EXIT_UNREACHABLE
            } else {
                eprintln!("qs: {err}");
                1
            }
        }
    };
    if code != 0 {
        std::process::exit(code);
    }
}

fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut server =
        std::env::var("QS_SERVER").unwrap_or_else(|_| "http://127.0.0.1:8787".to_owned());
    let mut token = std::env::var("QS_TOKEN").ok();
    let mut help = false;
    let mut rest = Vec::new();
    let mut iter = args.drain(..);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => help = true,
            "--server" => {
                server = iter.next().ok_or_else(|| anyhow!("--server 需要参数"))?;
            }
            "--token" => {
                token = Some(iter.next().ok_or_else(|| anyhow!("--token 需要参数"))?);
            }
            other if other.starts_with("--server=") => {
                server = other.trim_start_matches("--server=").to_owned();
            }
            other if other.starts_with("--token=") => {
                token = Some(other.trim_start_matches("--token=").to_owned());
            }
            other => rest.push(other.to_owned()),
        }
    }

    let client = Client::new(&server, token);
    if help || rest.is_empty() {
        let registry = client.registry()?;
        println!("{}", qs_cli::help_text(&registry));
        return Ok(());
    }

    // 日报 = `summary-stats?format=md` 的消费者（不在客户端另算统计）。
    if rest.len() >= 2 && rest[0] == "report" && rest[1] == "daily" {
        let mut days = 7u32;
        let mut out: Option<String> = None;
        for arg in &rest[2..] {
            if let Some(value) = arg.strip_prefix("days=") {
                days = value
                    .parse()
                    .map_err(|_| anyhow!("days 需要整数: {value}"))?;
            } else if let Some(value) = arg.strip_prefix("out=") {
                out = Some(value.to_owned());
            } else {
                return Err(anyhow!(
                    "report daily 不认识的参数: {arg}（支持 days=/out=）"
                ));
            }
        }
        let md = client.get_text(&format!("/v1/views/summary-stats?format=md&days={days}"))?;
        match out {
            Some(path) => {
                std::fs::write(&path, &md).map_err(|err| anyhow!("写 {path} 失败: {err}"))?;
                println!("saved {path}");
            }
            None => print!("{md}"),
        }
        return Ok(());
    }

    // agent 接入：hook / spawn / run 是 CLI 的组合动作，不是注册表命令。
    if rest[0] == "hook" {
        if let Err(err) = cmd_hook(&client, &rest) {
            // fail-open：hook 失败只记日志，绝不影响 agent 主流程（ADR-0014）。
            eprintln!("qs hook fail-open: {err}");
        }
        return Ok(());
    }
    if rest[0] == "task" && rest.get(1).map(String::as_str) == Some("spawn") {
        return cmd_spawn(&client, &rest);
    }
    if rest[0] == "run" {
        return cmd_run(&client, &rest);
    }

    match rest[0].as_str() {
        "health" => {
            let body = client.get("/v1/health")?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(());
        }
        "capabilities" => {
            let body = client.get("/v1/capabilities")?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(());
        }
        _ => {}
    }

    let registry = client.registry()?;
    let (name, args) = qs_cli::resolve(&registry, &rest).map_err(|message| anyhow!(message))?;
    let output_schema = registry
        .iter()
        .find(|meta| meta.name == name)
        .map(|meta| meta.output_schema.clone())
        .unwrap_or_default();
    let mut args = args;
    // session 缺省取 QS_SESSION_ID（ADR-0014 命令约定）。
    if name == "task.claim"
        && args.get("session_id").is_none()
        && let Some(session_id) = env("QS_SESSION_ID")
        && let Some(map) = args.as_object_mut()
    {
        map.insert("session_id".to_owned(), json!(session_id));
    }
    let body = client.post(&format!("/v1/commands/{name}"), json!({ "args": args }))?;
    println!("{}", qs_cli::render(&body, &output_schema));
    Ok(())
}

/// `qs hook <provider> <event>`：stdin 读 hook JSON → claim / beat / detach。
fn cmd_hook(client: &Client, rest: &[String]) -> Result<()> {
    let provider = rest.get(1).map(String::as_str).unwrap_or("claude");
    let event = rest
        .get(2)
        .map(String::as_str)
        .ok_or_else(|| anyhow!("hook 需要事件名（SessionStart/SessionEnd/Stop）"))?;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok();
    let payload: Value = serde_json::from_str(&input).unwrap_or_else(|_| json!({}));
    let action = agent::hook_action(
        provider,
        event,
        &payload,
        env("QS_TASK_ID").as_deref(),
        env("QS_SESSION_ID").as_deref(),
    );
    match action {
        agent::HookAction::Claim {
            task_id,
            session_id,
            runner,
        } => {
            let batch = client.post(
                "/v1/commands/task.claim",
                json!({"args": {"id": task_id, "session_id": session_id, "runner": runner}}),
            )?;
            if let Some(execution_id) = agent::execution_id_of(&batch) {
                agent::write_execution(&session_id, &execution_id)?;
            }
        }
        agent::HookAction::Beat { task_id } => {
            client.post("/v1/commands/task.beat", json!({"args": {"id": task_id}}))?;
        }
        agent::HookAction::Detach { execution_id } => {
            if let Some(execution_id) = execution_id {
                client.post(
                    "/v1/commands/session.detach",
                    json!({"args": {"execution_id": execution_id}}),
                )?;
            }
        }
        agent::HookAction::Noop { reason } => eprintln!("qs hook noop: {reason}"),
    }
    Ok(())
}

/// `qs task spawn <id> [runner=dsh|claude] [session_id=..] [prompt=..]`：
/// claim → 拉起子会话 → 结束后 detach（不自动 done，ADR-0013 E5）。
fn cmd_spawn(client: &Client, rest: &[String]) -> Result<()> {
    let task_id = rest
        .get(2)
        .ok_or_else(|| anyhow!("task spawn 需要任务 id"))?
        .clone();
    let mut runner = "dsh".to_owned();
    let mut session_id = env("QS_SESSION_ID");
    let mut prompt = None;
    for arg in &rest[3..] {
        if let Some(value) = arg.strip_prefix("runner=") {
            runner = value.to_owned();
        } else if let Some(value) = arg.strip_prefix("session_id=") {
            session_id = Some(value.to_owned());
        } else if let Some(value) = arg.strip_prefix("prompt=") {
            prompt = Some(value.to_owned());
        } else {
            return Err(anyhow!(
                "task spawn 不认识的参数: {arg}（支持 runner=/session_id=/prompt=）"
            ));
        }
    }
    let session_id = session_id.unwrap_or_else(|| qs_core::new_id().to_string());
    let title = client
        .get(&format!("/v1/views/task/{task_id}"))?
        .pointer("/items/0/title")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| task_id.clone());
    let prompt = prompt.unwrap_or(title);
    let argv = agent::runner_argv(&runner, &prompt, &session_id)?;
    run_command_with_claim(client, &task_id, &runner, &session_id, argv)
}

/// `qs run --task <id> [--runner dsh] -- <command...>`：包装任意 agent 进程。
fn cmd_run(client: &Client, rest: &[String]) -> Result<()> {
    let mut task_id = env("QS_TASK_ID");
    let mut runner = "dsh".to_owned();
    let mut command: Vec<String> = Vec::new();
    let mut index = 1;
    while index < rest.len() {
        match rest[index].as_str() {
            "--" => {
                command = rest[index + 1..].to_vec();
                break;
            }
            "--task" => {
                index += 1;
                task_id = rest.get(index).cloned();
            }
            "--runner" => {
                index += 1;
                runner = rest.get(index).cloned().unwrap_or(runner);
            }
            other if other.starts_with("--task=") => {
                task_id = Some(other.trim_start_matches("--task=").to_owned());
            }
            other if other.starts_with("--runner=") => {
                runner = other.trim_start_matches("--runner=").to_owned();
            }
            other => {
                // 第一个非选项即命令起点（`qs run -- <cmd>` 的简写）。
                command = rest[index..].to_vec();
                let _ = other;
                break;
            }
        }
        index += 1;
    }
    if command.is_empty() {
        return Err(anyhow!("qs run 需要命令：qs run --task <id> -- <cmd...>"));
    }
    let Some(task_id) = task_id else {
        return Err(anyhow!("qs run 需要 --task <id> 或 QS_TASK_ID"));
    };
    let session_id = env("QS_SESSION_ID").unwrap_or_else(|| qs_core::new_id().to_string());
    run_command_with_claim(client, &task_id, &runner, &session_id, command)
}

/// claim → 子进程继承 stdio → 结束必 detach（不自动 done）。
fn run_command_with_claim(
    client: &Client,
    task_id: &str,
    runner: &str,
    session_id: &str,
    argv: Vec<String>,
) -> Result<()> {
    let batch = client.post(
        "/v1/commands/task.claim",
        json!({"args": {"id": task_id, "session_id": session_id, "runner": runner}}),
    )?;
    let execution_id = agent::execution_id_of(&batch)
        .ok_or_else(|| anyhow!("claim 未返回 execution id: {batch}"))?;
    agent::write_execution(session_id, &execution_id)?;
    println!(
        "qs: claimed task {task_id} session={session_id} execution={execution_id} runner={runner}"
    );
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .map_err(|err| anyhow!("拉起 {} 失败: {err}", argv[0]))?;
    // 子会话结束只 detach，不自动完成任务（ADR-0013 E5）。
    let detached = client.post(
        "/v1/commands/session.detach",
        json!({"args": {"execution_id": execution_id, "summary": format!("child exited: {status}")}}),
    );
    if let Err(err) = detached {
        eprintln!("qs: detach 失败（不影响子进程结果）: {err}");
    }
    if !status.success() {
        return Err(anyhow!("子会话退出码非 0: {status}"));
    }
    Ok(())
}
