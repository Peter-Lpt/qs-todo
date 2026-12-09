# ADR-0005 双库边界：领域 `qs.db` / 设备 `local.db`（I5）

- 状态：已接受（含对 I5 表述的一次修订）
- 日期：2026-12-08
- 对应：I5

## 决策

**I5 措辞修订**：原文「单进程 + 本地 API」改为「**唯一持库 / 唯一写进程** + 本地 API」。
系统里可以有多个 OS 进程（`qs-serve`、`qs` CLI、GUI 客户端、adapter、agent 子进程），但**只有一个进程打开数据库并写库**（ADR-0006/0009）。

两个库，两个事务域，**禁止跨库事务**：

| 库 | 路径（同一数据目录，`0700`，文件 `0600`，WAL） | 内容 |
|---|---|---|
| 领域库 `qs.db` | `<data>/qs.db` | 行契约表：`tasks`、`groups`、`dimensions`、`items`、`triage`、`dispatches`、`summaries`、`executions`、`changes`、`mutations`、`subscriptions`；领域设置 |
| 设备库 `local.db` | `<data>/local.db` | `meta`、`cursors`、`execution_heartbeats`、`sources`（集成注册表，ADR-0012）、`window_state`/`page_state`、`usage_samples`、`system_samples`；设备设置（端口、token 引用、主题） |

数据目录：`QS_DATA_DIR` 覆盖，默认 `$HOME/.qs-todo`。测试必须用临时目录。

写入纪律：

1. 领域写：只经批次 Op（ADR-0002），同事务写 `mutations + changes + 数据行`。
2. 设备写：同构批次 Op（同一校验/幂等形状），但**不写 changes、不涨 rev、不发事件**（心跳、ingest cursor、窗口/页面状态、用量采样）。
3. 需要两库都写时（如 ingest、execution attach）：
   - 领域优先、设备尽力：先提交领域事务，再提交设备事务；设备失败只记日志并可重试；
   - 绝不把两库放进同一个事务，也不在持有一个库的写锁时等待另一个库。
4. 跨库**读**允许（如 executions 视图拼心跳、sources 视图拼 items 统计），但必须在响应里用 `as_of` 标明读取时刻，且两次读之间不假设一致性。

## 理由

- 同步的核心边界是「哪些数据可以离开本机」：任务/条目/执行/变更日志可同步，token、cursor、心跳、窗口状态不可同步。拆库比拆表彻底，避免以后同步时误带设备态。
- 进程边界：serve 是唯一持库进程；GUI/CLI 崩溃都不影响数据可用性，正需要「持库进程」与「UI 进程」分离。
- 跨库边界：items 在 `qs.db`、cursor 在 `local.db`，原子性不可能；安全性改由批次幂等兜底，因此更要把边界写死（见 ADR-0011）。

## 不变量（测试可断言）

- I5-1 任一时刻只有一个进程能打开 `qs.db` 写连接（flock + SQLite 独占写）；第二个 `qs-serve` 启动失败退出。
- I5-2 `local.db` 的任何写入不产生 `changes`、不改变 `changes.head`、不产生事件（测试：写 100 次心跳后 changes 行数不变）。
- I5-3 代码中不存在跨库事务：`qs-store` 的 transaction API 只接受单库连接；CI grep 禁止两库连接出现在同一事务块。
- I5-4 领域库迁移失败时 serve 不启动、不提供部分可用 API（避免半迁移状态对外可见）。
- I5-5 备份包含两库 + 版本清单；恢复时两库版本必须匹配，否则拒绝启动并提示。

## 影响与代价

- 跨库一致性需要应用层补偿（cursor 后写、心跳可丢），错误处理变多。
- 两套迁移、两套连接池、两套备份；`qs-store` 是唯一允许持有 rusqlite 的 crate。
- 设备库不进将来的同步；快照/备份仍包含它（本机恢复用）。

## 备选（否决）

- 单库 + 表前缀区分：同步时靠人工白名单排除，迟早带出 token/心跳 —— 否决。
- 设备态放内存/文件：崩溃丢配置与 cursor，且多进程无法共享 —— 否决。
- 允许第二个进程只读直连库：破坏「唯一写进程」与鉴权/幂等单一入口 —— 否决。