# contracts/ —— 契约金标准

> 本目录随版本控制入库，是并行开发的接口真相。`/v1` 只做加法，破坏性变更升 `/v2` 并新写 ADR（ADR-0007）。

## 布局

```
contracts/
  v1/
    mutations.json      # ① 写：POST /v1/mutations、undo
    ingest.json         # ② 入：POST /v1/ingest、sources/{id}/test
    sources.json        # ② 入：POST /v1/sources/{id}/poll（qs.source_poll.v1，ADR-0016）
    views.json          # ③ 查 + ④ 渲：/v1/views/{view}，json/md/text
    events.json         # ⑤ 事：SSE / 历史 / 订阅
    commands.json       # ⑥ 命令：/v1/commands
    triage.json         # ⑦ 触发链（ADR-0015）：/v1/triage 分诊
    triggers.json       # ⑦ 触发链：/v1/triggers 触发器（含 dry-run/enable）
    dispatches.json     # ⑦ 触发链：/v1/dispatches 派发
    logs.json           # ⑦ 触发链：/v1/logs 日志
    hook.json           # ⑦ 触发链：POST /v1/hook/finish（幂等回调）
    capabilities.json   # 发现：/v1/capabilities（注册表真相）
  README.md
```

契约测试（`crates/qs-serve/tests/contract.rs`）会：以 fixture 为输入打桩服务 → 比对响应；并做
`fixtures ↔ capabilities ↔ 注册表` 双向校验（缺一项即失败）。

## Fixture 格式

```json
{
  "fixture_version": "1",
  "api": "mutations",
  "cases": [
    { "name": "…", "kind": "positive" | "negative", "match": "subset" | "exact",
      "request": { "method": "POST", "path": "/v1/mutations", "body": {…} },
      "response": { "status": 200, "body": {…} } }
  ]
}
```

- `kind`：正例必须成功（2xx）；反例必须失败（4xx/5xx）且 `body.error.code` 在 capabilities.error_codes 内。
- `match`：`exact` 深比较；`subset` 表示 fixture 是实际响应的子集（允许实际响应多字段）。
- 占位符（`subset` 下用于生成值）：
  `"$uuid"` 任意 UUIDv7 字符串、`"$int"` 任意整数、`"$ts"` 任意 RFC3339 UTC 毫秒时间戳、
  `"$any"` 任意值。**占位符只能出现在 `subset` 用例里**；`exact` 用例必须是确定值。
- 时间/ID 在 fixture 内固定，保证可复现；生成型字段用占位符。
- 文本响应（SSE / md / text）用 `response.body_text`。

## 不变量（自检清单）

1. `v1/` 下全部 fixture JSON 均可解析；每个 API ≥1 正例 + ≥1 反例。
2. 正例响应含 `version`（`qs.view.v1` / `qs.batch.v1` / `qs.event.v1` / `qs.error.v1` / `qs.capabilities.v1`；集成 poll 为 `qs.source_poll.v1`，在 `tests/contract.rs` 的版本清单登记）；读响应含 `as_of` + `rev`。
3. 反例响应体形如 `{"version":"qs.error.v1","error":{"code","message","details"}}`，code 在 capabilities 的 error_codes 里。
4. `capabilities.json` 的 views/commands/events/ops 与各 fixture 用例覆盖的项一致（多一个未覆盖、少一个未列出都算失败）。