# ADR-0013 执行/会话契约：任务↔会话 N:M、心跳与 lost、完成只显式触发（I10）

- 状态：已接受
- 日期：2026-12-08
- 对应：I10

## 决策

### 数据形状

`qs.db.executions`（领域库；行契约见 ADR-0001）：

```sql
executions(
  id          TEXT PRIMARY KEY,        -- UUIDv7
  task_id     TEXT NOT NULL,           -- 任务↔会话 N:M 由此展开：一个任务 N 条，一个会话对多个任务 N 条
  session_id  TEXT NOT NULL,           -- runner 侧会话 id（dsh/claude 的 session id）
  runner      TEXT NOT NULL,           -- dsh | claude | custom
  status      TEXT NOT NULL,           -- running | done | lost（三态，终态不可逆）
  started_at  TEXT NOT NULL,
  ended_at    TEXT NULL,
  summary     TEXT NULL,               -- ≤500 字；finish 时可空（detach）但 agent 完成时建议填
  device_id   TEXT NOT NULL,           -- 哪个设备发起的会话（v1 不同步，为将来留列）
  rev/created_at/updated_at/deleted_at/ext
)
-- 唯一约束：同一 (task_id, session_id, device_id) 同时只能有一条 running
```

`local.db.execution_heartbeats`（设备库）：

```sql
execution_heartbeats(execution_id TEXT PRIMARY KEY, device_id TEXT NOT NULL, last_beat_at TEXT NOT NULL)
```

`tasks` 增列：`done_source TEXT NULL`（`agent | user`，仅在 `task.complete` 时写入）。

### 生命周期

1. **attach / start**：创建 execution（`status=running`，`started_at=now`），同时写首条心跳（local.db）；幂等键 `(task_id, session_id, device_id, status=running)`——重复 attach 返回已有行。
2. **beat**：只写 `local.db.execution_heartbeats.last_beat_at = max(now, 旧值)`。**不写 `qs.db`、不产 changes、不涨 rev、不发事件**（心跳是设备易失态，不能淹没有意义的事件流）。
3. **lost**：`qs-serve` 的 sweeper 每 10s 扫本机 running executions：
   - 无心跳行且 `now - started_at > 5min` → lost；
   - 有心跳且 `now - last_beat_at > 5min` → lost；
   - 迁移是 `status: running→lost` 的普通 change（`op=execution.lose`）+ `execution.lost` 事件，**幂等可重入**（只对仍 running 的行生效）。
   - serve 启动时执行同一扫描（重启补扫，避免永久 running）。
4. **finish / detach**：`status: running→done`（change `op=execution.finish` + 事件），写 `ended_at`/可选 `summary`。**不触碰任务状态**（detach 只解除执行关系）。
5. **任务「执行中」是派生状态**：`tasks`/`today`/`executions` 视图里 `executing = exists(execution where task_id=? and status='running')`，`active_execution` 附 id/status/started_at/session_url。不新增 `tasks.executing` 列（避免第二真相）。
6. **任务完成只由显式 `task.complete` Op 触发**：CLI `qs task done` / agent `qs done` 传 `done_source=agent`；GUI/用户操作传 `done_source=user`。会话结束（detach/进程退出/心跳丢失/lost）**永不**自动完成任务。
7. **执行中状态可多会话并存**：同一任务挂 2 个会话 = 2 条 execution；任一 running → 任务执行中。多个会话之间不做互斥，也不合并状态。

## 理由

- 执行/会话是「任务被谁在做什么」的领域事实（日报、审计、将来跨设备都靠它），必须进 `qs.db` + changes + 事件，才能与 I3 的「事件只由 changes 派生」一致。
- 心跳是设备的 liveness 信号，每秒级高频、没有业务含义：放 `local.db`、不产 changes，既保住事件流的质量，也避免「心跳撤销/同步」这些无意义的想法。
- 完成/撤权分离（detach ≠ done）是「会话结束不等于任务完成」的直接落地，防止 agent 跑完一个会话就把任务标记完成。

## 不变量（测试可断言）

- E1 同一任务两个会话：`executions` 2 行；任务视图 `executing=true`；两个会话之一 finish 后仍 true，两个都结束才 false。
- E2 100 次 beat：`qs.db` 指纹不变（无 changes/rev/事件）；只有 `local.db` 心跳行变化。
- E3 心跳超 5min → sweeper 一次迁移为 lost 并产 1 条 change + 1 个事件；再跑 sweeper 无变化（幂等）。
- E4 serve 重启后，kill 前遗留的 running（心跳过期）被补扫为 lost；不存在永久 running。
- E5 `execution.finish/detach/lost` 均不改 `tasks.status/completed_at/done_source`（任务自动完成 = 0 次）。
- E6 `done_source ∈ {agent,user}` 且只在 `task.complete` 写入；`task.reopen` 清空它。
- E7 状态机：`running→done`、`running→lost` 合法；`done/lost` 不再变；重复 finish/lost 返回 409（`execution_not_running`）。
- E8 事件数 == changes 数（含 execution 变更），无心跳事件。

## 影响与代价

- 「执行中」是派生查询：`tasks` 列表要 LEFT JOIN executions（本机量级可接受；索引 `executions(task_id,status)`）。
- 心跳跨库读：展示「心跳距今」时两次读（qs.db 状态 + local.db 心跳），响应标 as_of；不引入跨库事务。
- 设备维度先写死单机语义（`device_id` 列存在但不参与逻辑）；多设备合并留到同步实现。

## 备选（否决）

- execution 放 `local.db`：事件流要放宽为双源（违反 I3）或放弃事件（UI 只能轮询）—— 否决。
- 心跳写 changes：事件流被淹没、撤销/幂等语义变怪 —— 否决。
- 会话结束自动完成任务：误判风险最高（用户明确要求「会话结束不自动完成」）—— 否决。