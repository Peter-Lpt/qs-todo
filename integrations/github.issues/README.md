# GitHub · Issue（REST v3，pull）

按 `repo` 拉 issue（**跳过 PR**），增量游标 = `updated_at` 水位；支持 GitHub.com 与 Enterprise
（`base_url=https://host/api/v3`）。同 kind 可多实例（不同 repo / token 各建一条）。

实现：[`crates/qs-integrations/src/adapters/github.rs`](../../crates/qs-integrations/src/adapters/github.rs)；
契约：[`schema.json`](schema.json)。REST 传输层见 [ADR-0026](../../docs/adr/0026-rest-transport.md)。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `base_url` | string | | `https://api.github.com` | Enterprise 填 `https://host/api/v3` |
| `repo` | string | ✅ | — | `owner/name` |
| `state` | enum | | `open` | `open` / `closed` / `all` |
| `per_page` | integer | | `100` | 上限 100 |
| `labels` | string | | — | 逗号分隔标签过滤 |
| `timeout_ms` | integer | | `10000` | 夹到 [100, 30000] |
| `token` | string | ✅（凭据） | — | `x-secret`，只进 machine.json / 凭据文件 |

## 字段映射

| canonical | 来源 |
|---|---|
| `external_id` | `number`（`#123`） |
| `title` | `title` |
| `url` | `html_url` |
| `state` | `open` → open，`closed` → closed |
| `external_status` | `state` |
| `source_updated_at` | `updated_at` |
| `ext` | `labels`、`assignee`、`milestone`、`created_at` 等 |

## 限制

- 只读（pull-only）；增量靠 `updated_at`，GitHub 侧删除的 issue 不会自动从本地删除（对账只处理关闭）。
- 分页/限流由统一 Transport 处理：429/5xx 退避重试，`Link` 分页。