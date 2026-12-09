# ADR-0014 Agent 接入契约：skill / hook / spawn 只调 HTTP/CLI（I11）

- 状态：已接受（已实现）
- 日期：2026-12-08
- 对应：I11

## 决策

### 目录（一处放齐，dsh 与 claude code 共用）

```
agent/
  skills/qs-todo/SKILL.md       # 何时 claim / beat / note / done；禁止直接改库
  hooks/claude.settings.json    # Claude Code 原生 hooks 片段（合并进 ~/.claude/settings.json）
  scripts/qs-hook.sh            # 统一入口：qs hook <provider> <event>，stdin 读 hook JSON
  scripts/qs-run.sh             # DSH 包装器：qs run --runner dsh -- dsh --profile headless --json "<task>"
  README.md                     # 安装 / 卸载 / 调试
```

### 命令约定（全部只走本地 HTTP，不直连库）

| 命令 | 语义 |
|---|---|
| `qs task claim <id> [--runner] [--session-id]` | 创建/复用 execution（running），任务进入「执行中」；session_id 缺省取 `QS_SESSION_ID` |
| `qs task beat <id>` | 刷新该任务 running execution 的心跳（写 `local.db`，无 changes/事件） |
| `qs task note <id> "<text>"` | 追加进度备注（Op `task.note`，产 change + 事件，append 语义在服务端原子完成） |
| `qs task done <id> [--summary]` | 显式完成（`task.complete`，`done_source=agent`） |
| `qs session attach/detach` | attach = claim 的会话形态；detach = `execution.finish(status=done)`，**不完成任务** |
| `qs hook <provider> <event>` | hook 统一入口：从 stdin 读 JSON，按事件映射到上述动作 |
| `qs task spawn <id> --runner dsh\|claude` | 用任务标题/描述拼 prompt 拉起子会话，记录 session_id → execution |

### 事件映射

- **Claude Code（有原生 hooks，2.1.306 已核实）**：`~/.claude/settings.json` 的 `hooks`，command hook 从 stdin 收 JSON（含 `session_id`）。
  `SessionStart → attach`、`Stop/PostToolUse → beat`、`SessionEnd → detach`（优先精确事件名，版本差异时按前缀匹配；映射表集中在 `qs-hook.sh`）。
- **DSH（无原生 hooks，已核实 `dsh --dump-config-schema` 无 hook 项）**：用包装器 `scripts/qs-run.sh` 包住 `dsh --profile headless --json`，读 NDJSON 事件流判定会话开始/结束（`--session-id` 可续会话）→ attach/detach；包装器**不吞 stdout**（逐字节透传）。

### 安全与失败语义

1. hook/包装器只读 stdin 的必要字段（event/session_id/cwd），**不落 transcript、不代填、不代提交**。
2. hook 失败 **fail-open**：内部超时 300ms，失败只记日志，不影响 agent 主流程；不能因为 qs 不可用卡住会话。
3. 凭据来自 `QS_TOKEN` 环境变量（serve 启动时写入 `0600` 文件供读取），不写进 hook 配置、不打印。
4. spawn 的子进程结束 → detach；**不自动 done**（ADR-0013 E5）。
5. 同一任务可 spawn 多个会话，互不影响（N:M）。

## 理由

- agent 是「客户端」，必须和 CLI/GUI 走同一个 HTTP 契约；允许它改库就等于绕开幂等/changes/撤销（I6 无例外）。
- DSH 与 Claude 的 hook 能力不同（一个有原生 hooks、一个只能包进程），统一到 `qs-hook.sh` 一个入口，差异留在映射表里，不污染内核。
- detach 与 done 分离，避免「会话结束 = 任务完成」的错误推断——这是产品语义（执行中 ≠ 已完成）。

## 不变量（测试可断言）

- A1 skill/hook/包装器代码中不出现 SQL 或数据库路径；只出现 `qs ...` 命令与 HTTP。
- A2 Claude `SessionStart` 在真实会话里触发 attach 后，`executions` 出现 running 行；`SessionEnd` 后 done，任务仍 todo（除非显式 done）。
- A3 DSH 包装器结束子进程后 detach；子进程 stdout 行数与内容不变（透传测试）。
- A4 hook 进程被杀/超时不影响 Agent 会话退出码。
- A5 `qs task spawn` 后 `executions.session_id` 与子进程实际 session id 一致。
- A6 token 不出现在 hook 配置、stdin 日志、子进程命令行。

## 影响与代价

- 契约先定、实现随后，避免返工。
- Claude hook 事件名/JSON 字段随版本变化，需要每次升级核对官方文档（风险已登记）。
- DSH 包装器要解析 NDJSON，事件流格式变化会脆（用「找不到 session 就 no-op + 日志」降级）。

## 备选（否决）

- agent 直连数据库/SQLite：绕开契约与幂等，且与「以后换存储」冲突 —— 否决。
- 为 DSH 写原生 hook 插件：上游无 hook 机制，等上游 —— 否决（包装器足够）。
- 会话结束自动 done：违反 ADR-0013 的产品语义 —— 否决。