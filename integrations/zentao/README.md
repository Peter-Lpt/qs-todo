# 禅道（ZenTao）集成

把禅道执行（sprint/阶段）下的任务拉成 qs-todo 收件箱条目（pull，REST API v1）。

实现：[`crates/qs-integrations/src/adapters/zentao.rs`](../../crates/qs-integrations/src/adapters/zentao.rs)；
配置契约：[`schema.json`](schema.json)。

## 配置项

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `base_url` | string | ✅ | 禅道地址（含协议与端口，不含 `/api.php`），如 `http://zentao.example.com` |
| `execution_id` | integer | ✅ | 执行（sprint/阶段）ID；API v1 只按执行/项目给任务 |
| `limit` | integer | | 单页任务数，默认 100，上限 200 |
| `timeout_ms` | integer | | 单次 HTTP 超时，默认 10000，夹到 [100, 30000] |
| `token` | string, `x-secret` | ✅ | 禅道 API Token（`Token` 头；获取方式见文档 2.2.1） |

一个执行 = 一个 source；要拉多个执行就注册多个 source（v1 不做多执行聚合，API 也没有跨执行的任务列表）。

## 用到的端点（公开文档）

| 用途 | 请求 | 文档 |
|---|---|---|
| API 约定（base `/api.php/v1`、`Token` 头） | — | <https://www.zentao.net/book/api/1397.html> |
| 测连 | `GET /api.php/v1/user` | <https://www.zentao.net/book/api/665.html> |
| 拉任务 | `GET /api.php/v1/executions/{id}/tasks?limit=&page=` | <https://www.zentao.net/book/api/715.html> |

> 注：任务描述里曾提示 `GET /api.php/v1/tasks`，但官方文档目录只有
> 「按执行取任务 / 按项目取任务」，没有全局任务列表端点，因此按 715 的
> `/executions/{id}/tasks` 实现；`/tasks` 未实现（不猜不存在的接口）。

## 字段映射（canonical item）

| canonical | 禅道 task 字段 | 说明 |
|---|---|---|
| `external_id` | `id` | |
| `kind` | — | 固定 `task` |
| `title` | `name` | 空标题 → `dropped(schema:name)` |
| `summary` | `desc` | |
| `status` | `status` | 原样（`wait`/`doing`/`done`/`closed`/`cancel`） |
| `priority` | `pri` | 转字符串（`1`/`2`/`3`/`4`） |
| `actor` | `assignedTo` | 对象取 `.account`，字符串直接用 |
| `source_updated_at` | `lastEditedDate` → 缺省 `openedDate` | 规范化 UTC 毫秒 |
| `url` | — | **不映射**：API v1 文档未给任务页 URL 模板，不编造；原值不拼 |
| `due_at` | — | **不映射**：`deadline` 只有日期（甚至 `0000-00-00`），不猜时间；原值在 `ext.deadline` |
| `ext` | `project`/`execution`/`type`/`estimate`/`consumed`/`left`/`deadline`/`assignedTo`/`openedBy`/`lastEditedDate` | 源特有字段 |
| `raw` | 整个 task JSON | 存档/排错 |

## 增量策略

- API v1 **没有** `updated_after` 之类的过滤参数（715 的参数/字段表都没有），
  所以增量只能**客户端过滤**：`lastEditedDate`（缺省 `openedDate`）早于 cursor 水位的任务不重复产出；
- 等于水位的时间保留（宁重不丢，交集由内核去重键收敛）；时间解析失败的条目照常产出；
- 分页：优先用响应自带的 `page`/`limit`/`total` 判定 `page*limit < total`；
  响应缺 `total` 时按「满页」兜底。

## 错误码

禅道可能在 **HTTP 200** 的 body 里用 `errcode` 表示失败（文档评论给了 401 示例）：

| `errcode` | 适配层失败态 |
|---|---|
| 401 / 403 | `needs_auth`（token 无效/权限不足） |
| 400 / 404 | `config_error`（参数/执行 ID 不对） |
| 其它非 0 | `retryable`（含 5xx 类，稍后重试） |

## 限制与未核实项

- `lastEditedDate` 出现在 715 的**官方响应示例**里、但未列入字段表 → 代码按「存在才用」处理，
  缺失退回 `openedDate`（字段表字段）；已在 ADR-0016 记为未完全核实项；
- 没有「按人筛任务」的文档化参数（如 `assignedTo=me`），v1 不做；
- 未实现 `/tasks` 全局列表（文档中不存在）、`/executions` 列表（多执行聚合留 v2）；
- 任务页 URL 模板未核实 → `url` 为空。

## 本地验证

```bash
cargo test -p qs-integrations            # mock server：分页、客户端增量过滤、errcode 401、404、5xx、非 JSON
```