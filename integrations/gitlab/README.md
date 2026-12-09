# GitLab 集成

把 GitLab 项目 issue 拉成 qs-todo 收件箱条目（pull，REST API v4）。

实现：[`crates/qs-integrations/src/adapters/gitlab.rs`](../../crates/qs-integrations/src/adapters/gitlab.rs)；
配置契约：[`schema.json`](schema.json)。

## 配置项

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `base_url` | string | ✅ | 实例根地址，不含 `/api/v4`，如 `https://gitlab.example.com` |
| `project_id` | string | ✅ | 项目数字 ID 或命名空间路径 `group/project`（适配器做 URL 编码） |
| `state` | string enum | | `opened`/`closed`/`all`，默认 `opened` |
| `per_page` | integer | | 单页条数，默认 20，上限 100（GitLab 限制） |
| `timeout_ms` | integer | | 单次 HTTP 超时，默认 10000，夹到 [100, 30000] |
| `token` | string, `x-secret` | ✅ | Personal/Project Access Token，`PRIVATE-TOKEN` 头，scope ≥ `api` |

## 用到的端点（公开文档）

| 用途 | 请求 | 文档 |
|---|---|---|
| 测连 | `GET /api/v4/user` | <https://docs.gitlab.com/api/users/#retrieve-the-current-user> |
| 拉 issue | `GET /api/v4/projects/:id/issues?state=&updated_after=&order_by=updated_at&sort=asc&per_page=&page=` | <https://docs.gitlab.com/api/issues/#list-all-project-issues> |
| 分页 | `page`/`per_page` + 响应头 `x-next-page` | <https://docs.gitlab.com/api/rest/#offset-based-pagination> |
| 命名空间编码 | `group/project` → `group%2Fproject` | <https://docs.gitlab.com/api/rest/#namespaced-paths> |

## 字段映射（canonical item）

| canonical | GitLab issue 字段 | 说明 |
|---|---|---|
| `external_id` | `id` | 全局唯一数字 id（不是 `iid`） |
| `kind` | — | 固定 `issue` |
| `title` | `title` | 空标题条目 → `dropped(schema:title)` |
| `summary` | `description` | 可为 `null` |
| `url` | `web_url` | |
| `status` | `state` | 原样（`opened`/`closed`） |
| `actor` | `author.username` | 作者，不是指派人 |
| `tags` | `labels` | 字符串数组 |
| `source_updated_at` | `updated_at` | 规范化为 UTC 毫秒 |
| `priority` | — | **不映射**：GitLab 无优先级字段（`weight` 是 Premium 数值，不是优先级） |
| `due_at` | — | **不映射**：`due_date` 只有日期（`2016-07-22`），不猜时间；原值留在 `ext.due_date` |
| `ext` | `project_id`/`iid`/`author`/`assignees`/`labels`/`due_date`/`web_url` | 源特有字段 |
| `raw` | 整个 issue JSON | 存档/排错 |

## 增量与分页

- 首轮无 `updated_after`，从最早开始；之后带 `updated_after=<watermark>`（percent-encode）；
- 排序固定 `order_by=updated_at&sort=asc`，保证 sweep 内水位单调；
- 一页一请求；`x-next-page` 非空即继续，否则本轮结束并提交水位（见 `integrations/README.md#cursor-语义`）。

## 限制与未核实项

- `per_page` 上限 100（文档写明），超过按 100 处理；
- GitLab 对非成员访问私有项目返回 404（不是 403），适配层按 `config_error` 报「地址/项目错或无权限」；
- `weight`、`iteration`、`milestone` 等字段未核实到稳定语义，暂不映射（需要时再加，不猜）；
- 未做 GraphQL 与 webhook（v1 只需轮询）。

## 本地验证

```bash
cargo test -p qs-integrations            # mock server：分页、updated_after、401、5xx、超时、坏条目
```