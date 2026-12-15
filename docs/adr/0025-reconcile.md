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

## 补充（2026-12-15）：列表会丢条目，按 id 回查

- **事实**：禅道「我的 Bug / 指派给我」只列当前待办；Bug 一旦解决/关闭就从列表消失，
  `poll` 再也拿不到它，对账没有输入，本地待办一直挂着（实测 73462 / 73418 已关闭仍 todo）。
- **决策**：`Adapter` 增加可选能力 `refresh(config, credential, external_ids)`：按外部 id
  精确回查（禅道详情页 `m=bug&f=view&bugID=…&t=json`）。poll 完成后，对「已建链、本地未完成、
  本轮批次里没有」的 id 回查一次并把结果并入本批，再走同一套状态映射与对账。
  不支持的插件返回 `not_implemented`；回查失败不阻断 poll，响应里带 `refresh_error`。
- **不猜**：回查只补状态，不把「从列表消失」当成「已关闭」；查不到就本轮跳过、下轮再试。
- **后台轮询同口径**：`poll_once` 与手动 poll 共用状态映射（此前后台路径漏了 `status_map`，
  入库成 `external_state=other`，对账永远不会触发）。
- **规则选择**：对「外部状态即真相」的源（禅道 Bug）配 `reconcile_mode=complete` +
  `reconcile_guard=none`——本地手改/撤回不再阻止「外部已关闭 → 本地完成」。写回仍是
  `done_source=sync` 的普通 `task.complete`，可撤回、可 undo，不丢备注与截止日。
- **PIF 同款缺口**：PIF 处理后从待办盒子消失，项目脚本 `pif` 默认只列待办；「已办」盒子仍保留
  处理记录。PIF adapter 的 `refresh` 用脚本 `pif --history <编号...>` 回查已办，命中即按
  `closed` 并入本批（已办 = 我的处理节点已提交，PIF 本身可能仍在 Proof/Finash）；
  `status_map` 补上平台字典 `CS.PIF.STATUS` 的英文值（New/Accept/Execute/Proof/Finash/
  Closed/Cancel），避免状态落 `other`。PIF 源也配 `complete` + `none`。
