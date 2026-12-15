# ADR-0029 消息页历史与来源信息（inbox history）

状态：已接受（2026-12-15）

## 背景

用户反馈「消息」页没用、无法知道每条消息来自哪个数据源、没有历史。现状：

- GUI 消息页只调 `GET /v1/views/inbox?limit=50`，而 `inbox` 视图在 `qs-store/src/query.rs`
  用 `NOT EXISTS (SELECT 1 FROM triage ...)` 硬编码排除已分诊消息；
- `InboxItem` 只有来源 id（`source`），没有分诊结果、去向与处理时间；
- 真实数据里待分诊经常是 0 条，已处理消息查不到，页面看起来是空的。

## 决策

### 1. 接口：`GET /v1/views/inbox` 增加 `history` 参数（只做加法）

- `history=1`（或 `true`）：**历史模式**。返回全部未删除消息（待分诊 + 已分诊），每条带最新一条
  未删除分诊记录的结果/去向/处理时间。默认 `inbox`（不带 `history`、`history=` 空值或 `0/false`）行为完全不变：
  仍只返回待分诊、原排序、原默认字段、`stats: {}`。
- 非法取值返回 400 `invalid_argument`；`history=1` 用于非 `inbox` 视图同样 400 `invalid_argument`。
- `filter.*`（`source`/`kind`/`status`/`priority`）与 `fields=` 收窄在历史模式同样生效。
- 历史模式缺省字段 = 原默认 12 字段 + `triaged` 与 `triage_*`（显式传 `fields=` 时以 `fields` 为准）。
- 默认模式请求 `triage_*` / `triaged` 字段时不报错：返回 `null` / `false`（当时必未分诊）。

### 2. 排序：统一按「处理时间」倒序，稳定

`ORDER BY COALESCE(最新未删除 triage.created_at, items.received_at) DESC, items.id`：

- 已分诊 = 处理时间（`triage.created_at`）；
- 未分诊 = 收到时间（`received_at`）；
- `items.id` 兜底保证同秒稳定。

分诊行软删（`triage.deleted_at IS NOT NULL`）不算已分诊，与默认 `inbox` 的 `NOT EXISTS` 口径一致；
同一消息多条分诊时取 `created_at DESC, id DESC` 的最新一条。

### 3. 新增字段（`inbox` 字段白名单，`qs-core::views`）

| 字段 | 含义 |
|---|---|
| `triaged` | 是否已分诊（bool） |
| `triage_id` | 最新未删除分诊行 id |
| `triage_state` | 分诊结果/去向：`valid`(转待办) / `invalid`(忽略) / `done`(已完成) / `other` |
| `triage_task_id` | 转出的待办 id |
| `triage_dispatch_id` | 转出的派发 id |
| `triage_reason` | 原因：`not_mine` / `duplicate` / `expired` / `already_done` / `other` |
| `triage_note` | 备注 |
| `triage_actor` | 分诊人：`user` / `agent` / `rule` / `trigger` |
| `triage_at` | 处理时间（`triage.created_at`，UTC 毫秒串） |

分诊表没有 `action` 列，结果以 `state` 为准；`triage_id` 即分诊行 id（其 `item_id` 就是消息 `id`）。

### 4. 计数：历史模式 `stats` 给全局 `triaged` / `untriaged`

- 历史模式 `stats: {"triaged": N, "untriaged": M}`，口径为当前过滤下全部未删除消息（不受 `limit` 影响）；
- `page.total` 在历史模式 = 全部未删除消息数；默认 inbox 的 `page.total` 仍是待分诊数（不变）；
- 待分诊角标继续用默认 `inbox()` 的 `total`，历史页切页签用 `stats`。

### 5. GUI 客户端（`qs-app/src/client.rs`）

- `InboxItem` 追加同名字段（旧 serve 缺字段容错为 `false`/`None`），提供 `is_triaged()`、
  `handled_at()`（已分诊取 `triage_at`，未分诊回退 `received_at`）；
- `InboxSnapshot` 追加 `triaged: Option<usize>`、`untriaged: Option<usize>`；
- 新增 `GuiClient::inbox_history()`（50 条）与 `inbox_history_limit(limit)`（1..=200），保留 `inbox()` 不变；
- 来源名称由 GUI 用 `sources()` 的 `SourceItem.id → name` 映射（`InboxItem.source` 即注册表 id）。

## 备选方案

- **只返回已分诊历史（不含待分诊）**：否决。UI 需要「全部 / 待处理 / 已处理」分组，两份数据
  还要客户端合并排序；返回全部并带 `triaged` 更简单。
- **新增 `inbox-history` 视图**：否决。等于把同一实体、同一过滤/字段/渲染体系复制一份；
  `inbox` 参数化即可，capabilities 不增 view。
- **客户端自己合并 `/v1/triage` 与 `items`**：否决。分诊视图只有分诊行，没有消息标题/来源/外部 id，
  也无法按处理时间统一排序。

## 后果

- 默认 inbox 语义、字段集、统计数据与排序均不变，现有待分诊计数与测试零影响。
- 历史模式每条消息多一个相关子查询（取最新分诊行，走 `idx_triage_item(item_id, created_at)`）；
  单页上限 200，量级可接受。
- 契约 fixture `contracts/v1/views.json` 补 inbox 默认 / history 正例与 `history` 非法取值、
  非 inbox 使用两个反例；真库用例在 `qs-store/tests/query.rs` 与 `qs-serve/tests/views_real.rs`。
