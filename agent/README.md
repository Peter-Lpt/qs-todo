# qs-todo agent 接入（ADR-0014）

给 Claude Code / DSH 用的接入层，一处放齐、两个 runner 共用：

```
agent/
  skills/qs-todo/SKILL.md       # agent 何时 claim / beat / note / done（只调 qs 命令）
  hooks/claude.settings.json    # Claude Code 原生 hooks 片段（合并进 ~/.claude/settings.json）
  scripts/qs-hook.sh            # hook 统一入口：qs hook <provider> <event>，stdin 读 JSON
  scripts/qs-run.sh             # DSH 包装器：qs run --task <id> --runner <r> -- <command...>
  README.md                     # 本文件：安装 / 卸载 / 调试
```

设计约束（ADR-0014 A1–A6）：

- agent 只是客户端，只调 `qs` 命令（本机 HTTP），**不直接读写存储**；
- 会话结束只 `detach`，**永不自动完成任务**（ADR-0013 E5）；
- hook **fail-open**：内部 300ms 超时，失败只记一行日志，不影响 agent 退出码；
- token 只在 `QS_TOKEN` 环境变量里，不写进 hook 配置、不打印、不出现在命令行。

## 1. 前置条件

1. `qs-serve` 常驻进程已启动（默认 `127.0.0.1:8787`）：
   - 仓库内开发：`cargo run -p qs-serve`
   - 已安装：直接运行 `qs-serve` 二进制
   - 自定义数据目录：`QS_DATA_DIR=/path/to/data qs-serve`
   - 自定义监听地址：`QS_ADDR=127.0.0.1:8787 qs-serve`
2. `qs` CLI 在 `PATH` 上（或用 `QS_BIN` 指定绝对路径）。
3. **`QS_TOKEN` 来源**：qs-serve 启动时决定鉴权 token——当前实现从环境变量读取
   （未设置则 API 不鉴权，仅限本机开发）；ADR-0014 约定后续由 serve 生成 `0600`
   凭据文件供读取。无论哪种来源，agent 侧只从 `QS_TOKEN` 环境变量取值：

   ```sh
   export QS_TOKEN='...'          # 当前 shell / agent 会话继承
   # 或从 0600 的 env 文件加载：
   # set -a; . ~/.qs-todo/agent.env; set +a
   ```

   不要把 token 写进 `~/.claude/settings.json`、hook JSON 或仓库文件。

## 2. 安装

### 2.1 拷贝到固定路径

hooks 里引用的是固定路径 `$HOME/.qs-todo/agent/scripts/qs-hook.sh`：

```sh
mkdir -p "$HOME/.qs-todo"
cp -R agent "$HOME/.qs-todo/agent"
chmod +x "$HOME/.qs-todo/agent/scripts/qs-hook.sh" "$HOME/.qs-todo/agent/scripts/qs-run.sh"
```

> 如果自定义了 `QS_DATA_DIR`，数据与 token 会在该目录；但 agent 脚本仍装在上面的
> 固定路径（hook 配置里写死，避免 Claude 找不到）。

### 2.2 合并 Claude Code hooks

`agent/hooks/claude.settings.json` 是**片段**，需要合并进 `~/.claude/settings.json`
的 `hooks` 字段（不要整文件覆盖，以免丢别的事件配置）。用下面的 python3 合并（幂等）：

```sh
python3 - <<'PY'
import json, pathlib

settings = pathlib.Path.home() / ".claude" / "settings.json"
fragment = pathlib.Path.home() / ".qs-todo" / "agent" / "hooks" / "claude.settings.json"

data = json.loads(settings.read_text()) if settings.exists() else {}
frag = json.loads(fragment.read_text())
hooks = data.setdefault("hooks", {})
for event, groups in frag["hooks"].items():
    bucket = hooks.setdefault(event, [])
    for group in groups:
        if group not in bucket:
            bucket.append(group)
settings.parent.mkdir(parents=True, exist_ok=True)
settings.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
print(f"merged into {settings}")
PY
```

合并后重启 Claude Code 会话生效。事件映射（qs CLI 负责具体动作）：

| Claude 事件 | hook 命令 | qs 动作 |
|---|---|---|
| `SessionStart` | `qs-hook.sh claude SessionStart` | claim（attach，任务进入执行中） |
| `Stop` / `PostToolUse` | `qs-hook.sh claude Stop` | beat（只刷心跳） |
| `SessionEnd` | `qs-hook.sh claude SessionEnd` | detach（结束执行，**不完成任务**） |

`QS_TASK_ID` 需要指向当前任务（由启动会话的人/脚本注入）；`session_id` 由 Claude
hook JSON 自带，`qs` CLI 从 stdin 读取。

### 2.3 DSH 包装器

DSH 没有原生 hooks，用 `qs-run.sh` 把一次 headless 会话包起来：

```sh
export QS_TASK_ID=<task_id>
export QS_SESSION_ID=<dsh_session_id>   # 可选；qs run 会记录到 execution
~/.qs-todo/agent/scripts/qs-run.sh <task_id> --runner dsh -- \
    dsh --profile headless --json "整理今天的待办"
```

- claim / stdout 逐字节透传 / 结束 detach 都由 `qs run` 负责；包装器**不吞 stdout**。
- 子进程结束只 detach，任务保持原状态（不自动 done）。
- 也可由 `qs task spawn <id> runner=dsh` 直接拉起子会话（CLI 负责同样的
  claim → 子会话 → detach 流程；可选 `session_id=` / `prompt=`）。

## 3. 环境变量

| 变量 | 用途 | 默认 |
|---|---|---|
| `QS_SERVER` | qs-serve 地址 | `http://127.0.0.1:8787` |
| `QS_TOKEN` | Bearer token；只从环境读，不打印 | 无（serve 不鉴权时可不设） |
| `QS_SESSION_ID` | 当前 runner 会话 id | 由 runner 注入 |
| `QS_TASK_ID` | 当前任务 id | 无 |
| `QS_BIN` | `qs` 可执行文件路径 | `qs`（走 `PATH`） |
| `QS_STATE_DIR` | hook 的 execution 缓存目录（session_id → execution_id） | `$TMPDIR/qs-agent` |
| `QS_AGENT_LOG_DIR` | hook 日志目录 | `$HOME/.qs-todo/agent/logs` |
| `QS_RUNNER` | `qs-run.sh` 默认 runner | `dsh` |

## 4. 调试

### 4.1 手动触发一次 hook

```sh
# 模拟 Claude 的 SessionStart（session_id 必填）
printf '{"session_id":"%s"}' "$QS_SESSION_ID" \
  | "$HOME/.qs-todo/agent/scripts/qs-hook.sh" claude SessionStart

# 看任务是否进入执行中（active_execution / executing 字段）
qs task show <task_id>
```

预期：SessionStart 后出现 running execution；Stop 只刷心跳；SessionEnd 后 execution
变 done，任务仍是 todo。

### 4.2 日志位置

- hook 日志：`$HOME/.qs-todo/agent/logs/qs-hook.log`（`QS_AGENT_LOG_DIR` 可覆盖）。
  每次失败追加一行，带时间戳；stderr 也会打同一行（agent 侧可见）。
- `qs` CLI 自己的错误（连接失败、鉴权失败、参数错）会写进上面的日志文件。
- 手动跑脚本时若日志目录不可写，就只输出到 stderr，不影响退出码。

### 4.3 常用自检

```sh
qs health                     # qs-serve 是否可达（退出码 7 = 连不上）
qs task list                  # 任务列表
qs task show <task_id>        # 任务详情 + 执行中状态
sh -n agent/scripts/*.sh      # 静态语法检查（仓库内）
python3 -m json.tool agent/hooks/claude.settings.json
```

## 5. 卸载

1. 从 `~/.claude/settings.json` 移除本项目的 hooks（只删 `qs-hook.sh` 相关命令）：

   ```sh
   python3 - <<'PY'
   import json, pathlib
   path = pathlib.Path.home() / ".claude" / "settings.json"
   data = json.loads(path.read_text())
   for event, groups in list(data.get("hooks", {}).items()):
       kept = []
       for group in groups:
           cmds = group.get("hooks", [])
           if any("qs-hook.sh" in c.get("command", "") for c in cmds):
               continue
           kept.append(group)
       if kept:
           data["hooks"][event] = kept
       else:
           data["hooks"].pop(event, None)
   path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
   print("removed qs-todo hooks")
   PY
   ```
2. 删除脚本目录：`rm -rf "$HOME/.qs-todo/agent"`。
3. 清掉 shell 里的 `QS_TOKEN` / `QS_TASK_ID` / `QS_SESSION_ID` 导出。
4. 重启 Claude Code 会话。已产生的 execution 会随心跳过期被服务端置 lost（不自动完成）。

## 6. 安全与失败语义

- **不落 transcript**：hook 只读 stdin 里的 `event/session_id`（及 `task_id`）字段，
  不保存对话内容。
- **不代填、不代提交**：只做 claim / beat / note / detach / done；不修改任务正文。
- **不自动 done**：会话结束、进程退出、心跳丢失都不会完成任务，只有显式
  `qs task done <id> done_source=agent` 才会。
- **hook 超时不影响会话**：`qs-hook.sh` 内部 300ms 硬超时（后台执行 + watchdog kill，
  不依赖 macOS 没有的 `timeout`），任何失败都 exit 0；Claude/DSH 不会被卡住。
- **token 不落地**：只从 `QS_TOKEN` 环境变量继承，不写配置、不打印、不出现在命令行。
- **execution 缓存**：`QS_STATE_DIR` 下只存 `session_id → execution_id` 的短文件，
  `SessionEnd` 读它做 detach；不含 token、不含对话。

## 7. 常见问题

| 现象 | 排查 |
|---|---|
| 任务一直不进入「执行中」 | `qs health` 是否通；`QS_TOKEN` 是否与服务端一致；hook 是否已合并并重启会话；`QS_TASK_ID` 是否设置 |
| hook 无任何反应 | 看 `~/.qs-todo/agent/logs/qs-hook.log`；手动执行 4.1 的命令；确认 `QS_BIN`/`PATH` 能找得到 `qs` |
| SessionEnd 后任务被执行完成 | 不应该发生（ADR-0013 E5）；只可能是外部显式调用了 `qs task done` |
| 执行中状态一直挂着 | 心跳停止 5 分钟后 qs-serve 的 sweeper 会置 lost；确认 serve 在跑 |
| `qs-hook.sh: qs not found` | 装 `qs` CLI 或 `export QS_BIN=/path/to/qs` |
| DSH 会话 stdout 丢失 | 正常应由 `qs run` 逐字节透传；若包装器走了 fail-open（日志有 `preflight failed`），命令仍直接执行、只是没有 execution 记录 |
| `qs hook` / `qs run` 报 unknown command | 需要带 `hook` / `run` 子命令的 `qs` CLI；旧版下脚本仍 fail-open，不会卡住会话 |