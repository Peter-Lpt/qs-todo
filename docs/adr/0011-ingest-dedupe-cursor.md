# ADR-0011 入站去重键、cursor 与失败语义

- 状态：已接受（含「cursor 后写」一次修订）
- 日期：2026-12-08
- 对应：I1、I2、I5（跨库边界）

## 决策

### 请求与批次

```json
POST /v1/ingest
{ "version": "qs.batch.v1",
  "mutation_id": "<uuidv7>",          // 必填：客户端生成，重试复用 = 幂等
  "source": "example-a",              // 必须已注册（local.db.sources）
  "cursor": "<next cursor>",           // 适配器产出的下一游标；可为 null
  "items": [ <canonical item> ],
  "dropped": [ {"external_id":"…","reason":"…"} ] }
```

响应：

```json
{ "version":"qs.batch.v1", "mutation_id":"…",
  "applied": {"created":3,"updated":2,"skipped":1},
  "dropped": [ {"external_id":"…","reason":"stale"} ],
  "cursor_saved": true }
```

1. **一次 ingest = 一个 `kind=ingest` 批次**（`mutations` 行），整批在 `qs.db` 一个事务内完成。
2. **去重键固定** `(source, external_id)`：`items` 表唯一索引；同键 = 同一条目（v1 不做跨源合并）。
3. **字段归属**：每类 source 声明它拥有的 canonical 字段（`title/summary/url/status/priority/due_at/actor/tags/received_at/group_hint` 的子集；来源特有字段进 `ext.source`）。ingest **只覆盖 owned 字段**；本地自有字段（用户备注、分诊态等）永不进入 diff、永不被覆盖。未声明 ownership 的新 source → 400 `source_not_configured`。
4. **逐条校验**：单条 item schema 不合法 → 进 `dropped(reason=schema:<字段>)`，批次继续；信封级错误（版本/未知 source/超限/事务失败）才整批失败。`dropped` 汇总（调用方给的 + 服务端判定的）写入 `mutations.result`，可审计。
5. **stale 判定**：source 可声明 `has_updated_at=true`；此时 `item.source_updated_at < 已存 items.source_updated_at` → `dropped(stale)`（不覆盖）；**相等视为同一版本 → `applied.skipped`（no-op，不算 dropped）**；缺失 `source_updated_at` 的条目直接丢弃并记 `dropped(reason=missing_source_updated_at)`。未声明（无可靠 updated_at）→ 直接接受（last-write-wins），并记录 source 侧时间。`source_updated_at` 是 canonical item 的 v1 加法可选字段（ADR-0007 加法），落库为 `items.source_updated_at` 正式列。
6. **no-op 批次**：所有 item 均无字段变化 → 仍记 mutation（幂等需要），`changes=[]`、无事件、响应 `applied.skipped` 计数。
7. **硬限制**：单批 ≤500 items、请求体 ≤2 MiB；超出 → `413 batch_too_large`（适配器必须分页）。整批写事务目标 ≤30s；超时视为失败（整批回滚）。

### cursor（设备态）与崩溃窗口

1. cursor 存 `local.db.cursors(source TEXT PRIMARY KEY, cursor TEXT, updated_at)`；与 items **不同库，禁止跨库事务**。
2. 顺序：**先提交 `qs.db` 批次 → 再写 cursor（设备库）→ 返回 `cursor_saved=true`**。
3. 崩溃窗口（qs.db 已提交、cursor 未写）的安全网是**批次幂等**：适配器重试必须复用同一 `mutation_id` → 命中幂等直接返回首次结果 → 再补写 cursor。因此 `mutation_id` 必填，缺失 → `400 missing_mutation_id`。
4. 幂等命中时若请求里带 `cursor` 且比库中记录新 → 在返回前补写 cursor（可重复、不产生 changes）。
5. cursor 对内核不透明：服务端按原样存取；适配器负责单调前进。cursor 回退不报错（重复数据由去重键吞掉），但会记一条 `source.cursor_regressed` 日志。
6. `GET /v1/sources` 返回每源 `cursor`、`last_ingest_at`、`last_success_at`、`last_error`（脱敏）。

### 适配器协议（外部进程，v1 只定协议不内置实现）

- 单次运行 ≤30s；stdout 只输出一个 JSON（上述请求体形状）；退出码 `0=成功 / 1=可重试 / 2=配置错 / 3=需重新登录`。
- 必须输出 `cursor`（首轮可为 null）；不得直接读写数据库、不得调用 mutation 之外的写接口。
- 失败态映射：1 → 指数退避重试；2 → 源置 `status=config_error` 并停轮询；3 → `status=needs_auth`，提示用户重登（凭据只走 Keychain/0600，ADR-0012）。

## 理由

- 「一批一个 mutation_id + 整批一个事务」让重试路径只有两条：要么整批成功一次，要么整批没发生；配合幂等，跨库的 cursor 不再是正确性依赖。
- 去重键与字段归属把「外部数据」和「本地自有数据」隔开，避免 ingest 覆盖用户手改的备注/分诊态。
- stale 规则可关闭（source 不声明 updated_at），避免上游时间字段不可靠时永久丢数据。
- 跨库现实：cursor 与 items 异库时原子不可能，安全性只能由 mutation_id 幂等兜底，cursor 写入是提交后的独立可重复步骤。

## 不变量（测试可断言）

- G1 同 items 连续 ingest 两次（同 mutation_id）：items 行数不变、changes 行数不变、响应完全相同（含 applied 计数）。
- G2 同 items 用新 mutation_id 再 ingest：无 changes、无事件（no-op 批次），applied.skipped 正确。
- G3 去重键唯一索引存在；(source, external_id) 重复插入必失败。
- G4 未 owned 字段（如用户备注）在 ingest 前后不变，且不出现在 changes。
- G5 `has_updated_at=true` 时旧的 updated_at 被 dropped(stale)，且 dropped 可审计（mutations.result）。
- G6 单条坏 item 不导致整批失败；信封错误整批回滚（库指纹不变）。
- G7 cursor 写失败时响应 `cursor_saved=false` 且可重试；重试命中幂等后 cursor 被补写。
- G8 超 500 items / 2MiB → 413，库不变。

## 影响与代价

- 适配器必须自己保证分页与 cursor 单调；服务端不替它猜。
- 字段归属表要随 source 增加维护（配置数据，不是代码）；
- `items` 多一列 `source_updated_at`；`mutations.result` 存 dropped 明细，批次行变大。

## 备选（否决）

- item 级独立提交 + item 级 cursor（B）：changes 碎片化、撤销粒度变成单条，且「批次」语义消失 —— 否决。
- 全量快照替换（C）：上游过滤掉的条目会被误软删，changes 爆炸 —— 否决。
- cursor 与 items 同事务：跨库事务，违反 I5 —— 否决。