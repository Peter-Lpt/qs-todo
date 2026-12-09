# ADR-0004 查询投影：view + filters + fields，一份统一响应包（I4）

- 状态：已接受
- 日期：2026-12-08
- 对应：I4

## 决策

**所有读都是投影**：`GET /v1/views/{view}?filter.<field>=…&fields=a,b&limit=&cursor=&format=json`。

统一响应包（v1，只加字段不改语义）：

```json
{ "version": "qs.view.v1",
  "view": "today",
  "as_of": "2026-12-08T09:00:00.000Z",
  "rev": 128,                        // 查询时刻的 changes head seq
  "items": [ { "id":"…", "rev":3, "…字段…" } ],
  "page": { "next_cursor": null, "total": 12 },
  "stats": { }                        // view 自己声明；无则为 {}
}
```

规则：

1. **视图注册表（v1 实现）**：`today`、`tasks`、`task/{id}`、`inbox`、`executions`、`sources`；`summary-stats` 后续追加（日报 = 该视图的 `format=md`），v1 的 capabilities 不得列出未实现的 view。每个 view 注册：字段白名单、默认字段集合、filter 白名单、排序、stats 形状。新增 view = 注册，不改内核；未注册返回 404 `view_not_found`。
2. **过滤语法**（定案，替代草案 §6 的二选一）：
   - `filter.<field>=v` 等于；逗号分隔 = IN（`filter.status=todo,done`）；
   - 比较后缀：`filter.<field>__gte|__lte|__lt|__gt`（用于时间/优先级）；
   - 全文搜索 `filter.q=`；
   - filter 字段必须在 view 白名单内，否则 400 `invalid_filter`（details 给字段名）。
3. **字段选择**：`fields=a,b,c` 只能从该 view 白名单里选子集；缺省 = view 声明的默认字段集。**三种 format 的字段集合必须完全相等**（同一投影，只换编码）。
4. **渲染器注册表**：`format=json|md|text`。渲染器只做编码，不做查询、不补字段、不算统计（统计在 view 层算一次）。渲染器住在 `qs-api`（协议层），不进 `qs-core`；GUI 自绘不走渲染器。
5. **分页**：`limit` 1..500（默认 50）；`cursor` 为不透明串（base64url 的 JSON），由 view 的排序键生成；`page.total` = 当前过滤下总数（count 查询）。v1 用 offset 语义，不锁定快照（单机单用户可接受，读间写入最多导致翻页漂移；升级为 rev 锁快照属于响应内实现，不改契约）。
6. **as_of / rev**：一次查询开头读 `changes` head seq 作为 `rev`；`as_of` 为它对应的时间。响应内所有 items 是「至少 rev 之前」的一致视图。
7. `task/{id}` 这类单实体 view：不存在或已软删 → 404 `not_found`（`include_deleted=true` 仅内部调试用，不对外承诺）。

## 理由

- 每个页面自带 SQL 是返工根源；一份投影 + 注册表让 GUI/CLI/日报/MCP 永远看到同一份数据与同一份字段集合。
- 过滤语法定死在 query string（而非 JSON body）便于缓存、日志、curl 调试和 SSE/webhook 之外的只读复用。
- 三种 format 字段集合相等是「日报/CLI/GUI 同 rev 一致」可测试化的前提。

## 不变量（测试可断言）

- I4-1 同一 `(view, filters, fields, rev)` 下 `format=json|md|text` 提取出的字段名集合完全相等。
- I4-2 `fields` 只能收窄不能新增：出现白名单外字段 → 400。
- I4-3 未注册 view → 404 `view_not_found`；未注册 format → 400 `unsupported_format`。
- I4-4 `page.total` 与不带 limit 的 count 一致；翻页拼起来的 id 集合 == 一次性大 limit 的 id 集合（无并发写时）。
- I4-5 view 层不出现直接 SQL：查询经 `qs-store` 的投影查询接口；`qs-core` 只定义投影结构与排序。

## 影响与代价

- 每个 view 都要写「字段白名单 + filter 白名单 + stats」，fixture 要覆盖每个 view 的正/反例（契约测试）。
- md/text 渲染器要跟着字段白名单走；新增字段 = 三处同时加（contract 测试会卡）。
- offset 分页在大量数据时 count 有成本；v1 量级（10k 任务）可接受。

## 备选（否决）

- 每页一个 `/v1/today`、`/api/tasks` 专用端点：注册表失效、字段漂移 —— 否决。
- 一个 JSON filter 对象（`filter={"due":{"lte":…}}`）：URL 不可读、缓存键复杂 —— 否决。
- 渲染器放 core：违反「内核不依赖展示编码」；且 GUI 用不上 —— 否决。