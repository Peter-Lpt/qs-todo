# ADR-0003 事件模型：名 + 带版本 payload，单向由 changes 派生（I3）

- 状态：已接受
- 日期：2026-12-08
- 对应：I3

## 决策

事件包（所有出口同一形状）：

```json
{ "version": "qs.event.v1",
  "name": "task.completed",
  "at": "2026-12-08T01:02:03.456Z",
  "entity": "task",
  "entity_id": "01930f…",
  "payload": { "seq": 42, "mutation_id": "01930f…", "op": "task.complete",
               "fields": {"status":{"was":"todo","now":"done"},
                          "completed_at":{"was":null,"now":"2026-12-08T01:02:03.456Z"}} } }
```

派生规则（唯一来源）：

1. **一条 change ⇒ 一个事件**：事件数恒等于 changes 条数；事件只从 `changes` 表读出来，不单独落库、不双写。
2. `name` 由 change 的 `(entity, op, fields)` 机械映射；映射表进代码注册表，`enum AppEvent ↔ 名字` 1:1，contract 测试双向校验（ADR-0007）。
3. `at` = change.at；`entity`/`entity_id` = change 同名列；`payload.seq` = change.seq；其余为 diff 与 `mutation_id`/`op`。
4. 消费者必须忽略未知 `name`、未知 payload 字段（只做加法）。

**v1 事件名（注册表）**：

| 实体 | 事件名 |
|---|---|
| task | `task.created` `task.updated` `task.noted` `task.completed` `task.reopened` `task.deleted` `task.restored` |
| item | `item.created` `item.updated` `item.deleted` |
| group | `group.created` `group.renamed` `group.archived` |
| dimension | `dimension.set` |
| execution | `execution.started` `execution.finished` `execution.lost` |

事件名与 Op 名机械对应：`task.create→task.created`、`group.rename→group.renamed`、`dimension.set→dimension.set`（单段动词不变）、`execution.attach→execution.started`、`execution.finish→execution.finished`、`execution.lost→execution.lost`。事件注册表与 `/v1/capabilities.events` 逐一相等（触发链事件见 ADR-0015）。

`summary.generated`（日报）属 v1.1，**v1 注册表不列**，capabilities 也不列；到时按 ADR-0007 加法新增。

`item.upsert` 的派生：`fields` 全为 `was=null` → `item.created`，否则 `item.updated`；ingest 的 deleted 标记 → `item.deleted`。

**不产事件的写入（明确排除）**：

- `sources`（集成注册表）在设备库 `local.db`，配置增删改与启停**不产 changes、不产事件**（ADR-0012）；所以 v1 没有 `source.*` 事件。
- ingest 的 `dropped[]` 只写进 `mutations.result` 供审计，不做无 changes 依据的事件（原计划的 `source.drop` 推迟）。
- execution 心跳只写 `local.db`（ADR-0013），不产 changes/事件；`execution.*` 事件只来自 running→done/lost 的状态迁移。

**投递**：

- SSE：`GET /v1/events`，`id:` 头 = `changes.seq`；客户端用 `Last-Event-ID` 续传，服务端从 `changes.seq > last_id` 回放；若 `last_id` 早于 changes 保留窗口，先发一条 `event: reset`（data: 当前 head seq），客户端重读视图。
- 历史：`GET /v1/events?since=<seq>&limit=` 返回最近 N 条（N≤500），用于调试与断线补读。
- webhook：`POST /v1/subscriptions`（url/events/filter/secret）；出站投递 HMAC-SHA256 + 时间戳，失败 3 次指数退避后进 dead-letter；投递在写事务**之外**异步进行，不得阻塞/回滚写。

## 理由

- 事件与 changes 双写是经典的「两份真相漂移」来源；单向派生让一致性从「需要维护」变成「结构上不可能不一致」。
- 事件名带版本化 payload 是唯一能让 CLI/GUI/agent/webhook 各自独立演进的契约形状；`/v1` 只加法（ADR-0007）依赖它。
- SSE 直接用 `changes.seq` 当 Last-Event-ID，省掉独立事件日志与独立保留策略。

## 不变量（测试可断言）

- I3-1 任意时刻：`SELECT count(*) FROM changes` == 回放的 `events` 条数（同一 since/until 区间内）。
- I3-2 每条事件的 `(entity, entity_id, name)` 与对应 change 可唯一还原；不存在无 change 的事件。
- I3-3 失败/回滚批次不产生事件。
- I3-4 `AppEvent` 枚举与 §上表名字 1:1；capabilities 的 `events` 与注册表逐项相等。
- I3-5 未知事件名/字段被消费者忽略（fixture 含一条「未来事件」用例）。

## 影响与代价

- 每条 change 都要生成事件：批量写（如 500 条 ingest）会产生 500 个事件；SSE 消费者需按 `mutation_id`/`entity` 自行折叠。
- 事件只反映 changes：运行态心跳、健康检查等不产生事件，订阅者需要靠视图补齐（ADR-0013）。
- 保留窗口 = changes 保留窗口（180 天），不做独立事件表。

## 备选（否决）

- 独立 events 表双写：多一份真相、需要补偿与对账 —— 否决。
- 事件由业务代码在各处 `publish`：必然漏发/乱序 —— 否决。
- 事件只给名字不带 payload：订阅者要回查库，跨进程消费者无法工作 —— 否决。