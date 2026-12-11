# ADR-0025 状态回写与对账：external_links + 规则化状态机

状态：已接受（2026-12-11）

## 背景

禅道/工单在外部已解决，本地任务还挂着；需要通用规则，不只为禅道，也不能覆盖用户手改。

## 决策

- **映射**：`external_links(source_id, external_id, task_id, last_task_updated_at, last_outcome, last_reason, last_synced_at)`；
  `(source_id, external_id)` 唯一；`task_id` 为空 = 软解绑（用户解绑/任务删除），不物理删。
  任务创建时若带 `source_id + external_id` 自动建映射；若该外部对象已指向别的活跃任务，**拒绝**（冲突）
  而不是抢走映射；已软解绑（`task_id IS NULL`）的链接可重绑。
- **外部状态**：canonical `open|closed|cancelled|other`，由插件 `status_map` 映射；`other` 不猜。
  ingest 时若 `state ∈ {closed, cancelled}` 触发对账。
- **规则（每源可配，走插件 schema）**：
  - `reconcile_mode`：`suggest`（默认，只记录建议）/ `complete`（自动完成）/ `ignore`；
  - `reconcile_guard`：`user_modified`（默认：上次同步后任务被手改过则跳过）/ `none`。
- **状态机**：`no_task`（无映射）→ `suggested` / `skipped_user` / `applied`（任务完成，`done_source=sync`）；
  已是 `done` → `already_done`；`policy_ignore`。用户手改优先（guard 打开时）。
- **基线**：`last_task_updated_at` 是「上次同步时的任务 rev 时间」。NULL（老链接/手工建链接）视为
  **保守跳过**（`skipped_user`），不把「无基线」当「没手改」；建链时基线取当前 task 时间，`applied`
  后刷新基线。
- **幂等**：系统批次 `mutation_id = rc-<stable_hash(source,external,state,updated_at,task_id)>`，
  重复拉取同状态不产生第二次变更；`already_done` 也写一条审计行（证明处理过）；对账审计写
  `reconciliations`（`INSERT OR IGNORE`，id 同指纹）。
- **失败隔离**：对账逐条 best-effort；单条失败收集进 poll 响应 `reconcile_errors`，不让整轮 ingest `?` 中断。
- **拉/推**：v1 用 pull 对账（够用、无公网入口）；webhook 留到后续版本，需鉴权（签名 + 时间窗）、
  幂等键、乱序处理（按 `external_updated_at` + 状态机拒绝旧状态回退），并复用同一 reconcile 函数。

## 后果

- 外部关闭不会静默覆盖用户操作；规则可按源配置；重复拉取安全。
- `done_source` 区分 `user|sync`，报表/审计可区分「谁完成的」。
