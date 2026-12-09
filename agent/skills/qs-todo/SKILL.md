---
name: qs-todo
description: 把正在做的工作同步到 qs-todo 本地待办（claim / beat / note / done / detach）。当 QS_TASK_ID 指向一个 qs-todo 任务、或用户要求认领/更新/完成某个待办时使用。只调用 qs 命令，禁止绕过契约直接读写存储。
---

# qs-todo 任务接入

qs-todo 的唯一写入口是 `qs` 命令（本机 HTTP 客户端，`qs-serve` 持有数据）。
本 skill 只允许执行下面列出的 `qs ...` 命令；**禁止直接改数据库或任何存储文件**，也不要绕过 `qs` 修改数据——那会绕开幂等、changes 与撤销（契约 A1 / I6）。

## 一、生命周期（按顺序）

### 1. 接到任务 → claim

```sh
qs task claim <task_id> session_id=$QS_SESSION_ID runner=dsh   # DSH 会话
qs task claim <task_id> session_id=$QS_SESSION_ID runner=claude # Claude Code 会话
```

- `<task_id>` 取 `QS_TASK_ID`；`session_id` 取 `QS_SESSION_ID`（缺省时由服务端按环境变量补）。
- 一个会话只 claim 一次：重复 claim 会新开一条执行记录（不是幂等操作）。
- 成功后任务进入「执行中」；claim 只表示开始，不代表进度或完成。
- claim 输出里 `changes[0].entity_id` 是 execution id（`entity=execution`），**记下来给 detach 用**。

### 2. 工作中 → 定期 beat

```sh
qs task beat <task_id>
```

- 建议每 1–2 分钟一次，或每完成一个较大的步骤后一次。
- 只刷新心跳：不产生 changes/事件、不改变任务状态。心跳丢失超过 5 分钟，服务端会把执行标记为 lost。

### 3. 有进展 → note

```sh
qs task note <task_id> "已完成登录接口联调，还剩错误分支"
```

- 文本务必加引号；可多次追加（append 语义在服务端原子完成）。
- 一句话说清「做了什么 / 卡在哪」，不要贴大段日志。

### 4. 任务真正完成 → done

```sh
qs task done <task_id> done_source=agent
qs task done <task_id> done_source=agent summary="验收项全部通过"
```

- 只在验收标准全部满足、且用户/任务明确要求完成时调用；不确定就写 note，**不要 done**。
- `done_source=agent` 必须显式传，表示由 agent 判定完成。

### 5. 会话结束 → detach（不是 done）

```sh
qs session detach execution_id=<eid>
```

- `<eid>` 来自 claim 输出（见上）。只结束「执行中」关系，**任务仍是 todo**。
- **会话结束 ≠ 任务完成**：聊天结束、进程退出、心跳丢失都绝不自动 done（ADR-0013 E5）。
- 拿不到 execution id 时可跳过；服务端会在心跳过期后自动置 lost，不会永久挂「执行中」。

## 二、环境变量

| 变量 | 用途 | 默认 |
|---|---|---|
| `QS_SERVER` | qs-serve 地址 | `http://127.0.0.1:8787` |
| `QS_TOKEN` | Bearer token（serve 开启鉴权时必需）；只从环境读，不要打印、不要写进任何文件 |
| `QS_SESSION_ID` | 当前 runner 的会话 id（Claude / DSH 提供） |
| `QS_TASK_ID` | 当前要处理的任务 id |

## 三、失败处理

- `qs` 返回退出码 7 = 连不上 qs-serve：记一行日志后**继续干活**，不要卡住会话，也不要连续重试；稍后恢复后补一次 `beat` / `note`。
- 返回其他错误（如 404 任务不存在）：把错误原样告诉用户，不要猜测 id；需要时用 `qs task show <task_id>` 核对。
- 永不「代替用户完成」：用户没有确认完成，最多 note 说明现状。

## 四、快速对照

| 场景 | 命令 |
|---|---|
| 开始任务 | `qs task claim <id> session_id=$QS_SESSION_ID runner=<dsh\|claude>` |
| 保持心跳 | `qs task beat <id>` |
| 记录进展 | `qs task note <id> "text"` |
| 明确完成 | `qs task done <id> done_source=agent` |
| 会话结束 | `qs session detach execution_id=<eid>` |
| 查看任务 | `qs task show <id>` |
| 列出任务 | `qs task list` |