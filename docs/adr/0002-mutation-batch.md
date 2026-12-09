# ADR-0002 唯一写入口：批次 Op + 事务（I2）

- 状态：已接受
- 日期：2026-12-08
- 对应：I2；幂等与 undo 语义见 ADR-0010

## 决策

**所有写操作只有一个入口**：`POST /v1/mutations`（进程内等价 `MutationService::apply`）。没有第二条写路径。

请求：

```json
{ "version": "qs.batch.v1",
  "id": "<uuidv7>",
  "dry_run": false,
  "ops": [
    {"op":"task.create","title":"写周报","group_id":"g_work","due_at":"2026-12-09T10:00:00+08:00"},
    {"op":"task.complete","id":"<uuidv7>"}
  ] }
```

响应：

```json
{ "version":"qs.batch.v1", "mutation_id":"…",
  "changes":[{"seq":42,"entity":"task","entity_id":"…","op":"task.completed",
              "fields":{"status":{"was":"todo","now":"done"}}}],
  "undo_hint":{"mutation_id":"…","undoable_until":"2026-12-15T…","kind":"undo"} }
```

规则：

1. **整批原子**：一个批次 = 一个 SQLite 事务；任一 op 校验/执行失败 → 整批回滚，无 changes、无事件。
2. **未知 op 整批拒绝**：先按 Op 注册表校验全部 op 名与参数（400 `unknown_op` / `invalid_argument`），再执行；不允许「边执行边发现未知」。
3. **dry_run**：只校验并计算将要产生的 changes，不落库、不产生 mutation 行、不产生事件；响应 `changes` 为预测值，`mutation_id` 为 null。
4. **一批一实体**：同一批次内同一 (entity, entity_id) 只允许一个 op（409 `duplicate_entity_op`）。需要「改字段 + 完成」时用单个 op 携带字段完成（见下）。这让 rev 与 undo 的语义保持唯一。
5. **Op 注册表（v1）**：
   `task.create | task.update | task.note | task.complete | task.reopen | task.delete | task.restore`、
   `group.create | group.update | group.delete`、
   `dimension.create | dimension.update | dimension.delete`、
   `item.upsert | item.read | triage | dispatch`。
   新增 Op = 注册表加法（schema + 实现 + fixture），不改旧路径、不改请求形状。
   `item.upsert` 只由 `/v1/ingest` 内部调用（不对外开放 `/v1/mutations` 入口）；`triage`/`dispatch` 的落库语义见 ADR-0015。
6. `task.complete` 同时写 `status=done` 与 `completed_at`；`task.reopen` 清 `completed_at`；`task.delete` 只写 `deleted_at`；`task.restore` 清 `deleted_at`。
7. 每个 op 成功后为该 (entity, op) 写**一条** change（字段级 diff），再由 changes 单向派生事件（ADR-0003）。
8. 幂等：`id` 由客户端生成；同 id 重放语义见 ADR-0010。`dry_run` 不参与幂等记录。
9. **设备态写入是另一条受控通道**：`local.db` 的写入（execution 心跳、ingest cursor、窗口/页面状态、用量采样）用同一套批次形状与校验，但**不写 changes、不涨 rev、不发事件**；只能由 `qs-store` 的 device 模块发起，不暴露成 `/v1/mutations` 的 op（心跳/cursor 各有专用端点，见 ADR-0011/0013）。

## 理由

- 撤销/幂等/审计/同步四个能力都依赖「先把写入建模成可描述、可重放的批次」；留第二条写路径就必然出现绕过 changes 的数据。
- 整批原子 + 先校验后执行，让「部分成功」不可能出现，客户端只需处理两个结果：成功 / 失败。
- 一实体一批次 op 的约束把 rev 递增次数与 changes 条数钉死，undo 反写时不会出现同一行多 op 交叠。

## 不变量（测试可断言）

- I2-1 任意 committed 批次默认 `changes` 非空；唯一例外是 ingest 的 no-op 批次（无字段实际变化 → `changes=[]`、无事件，但仍写 mutation 行以保幂等，ADR-0011）。每条 change 的字段均为该 op 白名单字段。
- I2-2 失败批次不留下任何行、changes、事件（事务回滚后全库 sha 与批次前一致）。
- I2-3 `dry_run=true` 前后库指纹一致；响应 changes 与真正执行同一请求得到的 changes 除 seq/at 外逐字段相等。
- I2-4 业务代码不出现直接 `INSERT/UPDATE/DELETE`（CI grep 白名单仅 `qs-store` mutation 模块与 migration）。
- I2-5 同一批次内不存在两条 changes 指向同一 (entity, entity_id)。

## 影响与代价

- 所有调用点（CLI/GUI/agent/ingest/tests）都要经 HTTP/进程内 mutation 服务；不能「顺便写一下库」。
- 一次 UI 交互 = 一批 op，批次粒度由调用方决定；批量操作上限 1000 op（超出 400 `too_many_ops`）。

## 备选（否决）

- 每个 API 各自写库（REST 资源式写）：changes/幂等/undo 会出现 N 套实现 —— 否决。
- 批次部分成功 + 返回逐 op 结果：客户端要处理第三种状态，undo 语义变复杂 —— 否决（见 ADR-0010）。