# ADR-0010 幂等 id 与 undo 冲突语义

- 状态：已接受
- 日期：2026-12-08
- 对应：I2、I5（幂等与 undo 语义）

## 决策

### 幂等

1. `mutations.id` 由客户端生成（UUIDv7）；服务端以 `(id, sha256(规范化 JSON 请求体))` 判等。
   - 同 id + 同体：**返回首次结果原样**（存于 `mutations.result`，含当时的 `changes`/`rev`/时间戳），不重放、不重算；即使数据此后已变。
   - 同 id + 不同体：`409 idempotency_conflict`（details 给 `mutation_id`）。
2. 规范化：键排序、去除无意义空白、`null` 与缺省区分（缺省字段按 schema 默认值补齐后再哈希）。
3. **幂等记录与 mutation 同库同事务**（都在 `qs.db`）：插入 mutation 行与写数据在同一事务提交；不存在「数据已写、幂等没记」的窗口。
4. 幂等记录保留：不删（≥90 天是契约下限，实际永久保留，行很小）。
5. `dry_run` 不写幂等记录、不产生 mutation 行。

### undo

1. **undo 是普通写入**：生成一个**新的补偿批次**（新 `mutation_id`、`kind=undo`、`undo_of=<被撤批次>`），写新 `changes`、`rev` 递增、事件正常派生。原批次与其 changes 一行不改。
2. **只允许撤 `kind=user` 的批次**；`ingest/system` 批次返回 `403 undo_unsupported`（要撤内容就发普通 Op）。
3. **每批次只能被撤一次**：`mutations.undone_by` 唯一写入；重复撤同一批次 → `409 already_undone`（details 给首次 undo 批次 id）。
4. **撤销窗口**（按 UTC）：`create` 类批次 7 天内；`update/delete/complete/reopen/restore` 批次 90 天内；超窗 → `409 undo_expired`（与 `undo_conflict` 分码，客户端可分别提示）。
5. **冲突 = 整批拒绝（严格原子）**：撤销前逐字段检查——若该实体字段被之后任何 committed 批次改过（即使值又改回），返回 `409 undo_conflict`，details 为 `[{entity, entity_id, field, conflicting_mutation_id, at}]`；不部分撤销、不跳过（契约保留 `skipped:[]` 字段，v1 恒为空，为将来宽松模式留位）。
6. **逃生口**（写进契约文档）：冲突时客户端读取当前值，改发普通 `Op`（`task.update` 等）表达用户意图；不提供「强制撤销」。
7. **反写映射**（内部 op，复用审计与事件）：
   `task.create→task.delete`、`task.delete→task.restore`、`task.complete→task.reopen`、
   `task.update→task.update(字段取原批 was 值)`、`item.upsert→item.upsert(was 值)/item.delete(原批为新建时)`、
   `group.*/dimension.*` 同理。
8. **undo 也可被 undo**（=重做）：对 undo 批次再 undo 一次，规则同上（窗口 90 天），且该 undo 批次同样 `undone_by` 唯一。原批次保持 `undone_by` 不变，因此不能「再次撤销原批次」。
9. undo 响应：`{version:"qs.batch.v1", mutation_id:<新批次>, undoed:[{entity,entity_id}], skipped:[]}`。
10. `POST /v1/mutations/{id}/undo` 本身不参与客户端幂等（它是普通写）；重复调用由第 3 条保证只生效一次。

## 理由

- 撤销必须是批次，才能保住「数据只经批次+changes 变更、rev 单调」这条将来同步的地基；原地标记（C）不写 changes，直接破坏 I1/I3。
- 严格原子（A）让重复 undo、并发 undo 的结果唯一可推理；逐字段尽力（B）会留下「部分撤销」状态，客户端无法描述「撤到了哪里」。
- 冲突检查按「字段被之后批次动过」而非「值不同」，避免「改回去又撤」的歧义（保守但可解释）。
- 幂等与 mutation 同库同事务，是因为禁跨库事务（I5）：分开写等于幂等随时可失效。

## 不变量（测试可断言）

- U1 同 id 同体重放 N 次：数据、changes、rev 与首次完全相同，响应逐字节相同（忽略响应中的 `at` 若首次已固定——实际应完全相同）。
- U2 同 id 不同体 → 409 `idempotency_conflict`，库不变。
- U3 撤 `create` 后实体被软删（`deleted_at` 非空）、`rev` 比撤销前大 1、views 默认不再返回。
- U4 撤 `delete` 后实体回活，其余字段与删除前一致。
- U5 撤 `update` 后仅原批涉及字段回到 `was` 值，未涉及字段不动。
- U6 二次 undo 同批次 → 409 `already_undone`，库不变。
- U7 超窗 → 409 `undo_expired`；字段被后续批次改过 → 409 `undo_conflict`（整批不落库）。
- U8 undo 批次写入后 `changes.head` 递增，事件数 == changes 数；原批次 changes 行 sha 不变。
- U9 撤销链（撤 undo 批次）功能可用，且同一批次不会被撤两次。

## 影响与代价

- undo 需要额外的冲突查询（按 entity+field 扫 changes），v1 数据量下 <1ms；需索引 `changes(entity, entity_id)`。
- 7/90 天窗口 + 冲突拒绝，用户可能遇到「想撤但撤不了」；用普通 Op 的逃生口必须在 CLI/GUI 文案里给出。
- `mutations.result` 存响应副本，行变大（单批 ≤ 几十 KB），可接受。

## 备选（否决）

- 原地标记 `undone_at`、不写 changes/不涨 rev：违反 I1/I3，撤销无法同步 —— 否决。
- 部分撤销 + skipped：客户端状态不可推理，撤销链无法定义 —— 否决。
- 只允许撤最近一个批次：与「撤回某次误操作」需求冲突，且窗口语义失效 —— 否决。