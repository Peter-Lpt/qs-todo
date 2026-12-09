# 禅道 · 我的 Bug（本机 CLI 桥接，pull）

拉「指派给我 / 由我创建 / 由我解决 / 由我关闭」的 Bug。**不填任何密钥**：
adapter 调用本机禅道 CLI 脚本（示例：`python3 <script> --raw`），复用本机禅道登录态
（环境变量或 shell rc 里的账号密码，脚本自己解析）。

与 [`../zentao/`](../zentao/README.md) 的区别：那一条走禅道 REST API v1（需要 token、
按执行拉任务）；这一条走本机登录态 + 页面同源的 `my` 查询，覆盖跨产品的「我的 Bug」。

实现：[`crates/qs-integrations/src/adapters/zentao_bugs.rs`](../../crates/qs-integrations/src/adapters/zentao_bugs.rs)；
配置契约：[`schema.json`](schema.json)。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `script` | string | ✅（或环境变量） | 空 | 拉取脚本路径；留空读 `QS_ZENTAO_BUGS_SCRIPT`，两者都缺则报配置错（支持 `~` 展开） |
| `python` | string | | `python3` | |
| `type` | string enum | | `assignedTo` | `assignedTo`/`createdBy`/`resolvedBy`/`closedBy` |
| `module` | string | | — | 模块名关键词或模块 ID（脚本内部过滤） |
| `base_url` | string | | — | 可选：禅道根地址，用于生成 Bug 链接；不填则无链接 |
| `limit` | integer | | `50` | 上限 500（内核单批上限） |
| `timeout_ms` | integer | | `20000` | 单次命令超时，夹到 [100, 30000] |

## 取数命令

```bash
python3 <script> --raw --type assignedTo [--module <关键词>] --limit 50
```

输出是**裸 JSON 数组**（也兼容 `{items:[...]}` 信封），每项字段与原站 Bug 详情一致：
`id/title/status/pri/severity/product/module/productName/assignedTo/openedBy/
openedDate/assignedDate/lastEditedDate/deadline/steps`。

## 字段映射（canonical item）

| canonical | Bug 字段 | 说明 |
|---|---|---|
| `external_id` | `id` | |
| `kind` | — | 固定 `bug` |
| `title` | `title` | 空 → `dropped(schema:title)` |
| `summary` | `steps` | 原样 HTML |
| `status` | `status` | `active`/`resolved`/`closed`… |
| `priority` | `pri` | 转字符串 |
| `actor` | `assignedTo` → 缺省 `openedBy` | |
| `due_at` | `deadline` | 只有日期时补 `T00:00:00.000Z`（不猜当天结束） |
| `url` | `base_url` + `/index.php?m=bug&f=view&bugID=<id>` | `base_url` 未配置则留空 |
| `source_updated_at` | `lastEditedDate` → `assignedDate` → `openedDate` | 解析失败留空 |
| `ext` | `product`/`productName`/`module`/`severity`/`status`/`type`/`pri`/`deadline`/人员与日期 | |
| `raw` | 整个 Bug JSON | |

## 失败态

| 情况 | 失败态 |
|---|---|
| 命令不存在 / 非零退出且 stderr 无登录关键字 | `config_error` |
| stderr 命中「请重新登录」/`login`/`password` 等 | `needs_auth` |
| 超过 `timeout_ms` | `retryable`（已 kill 子进程） |
| 输出不是 JSON | `config_error` |

## 限制

- `--raw` 不输出服务端地址 → 链接依赖可选 `base_url`，不猜地址；
- 脚本每轮返回当前完整列表，没有服务端分页/水位参数；增量靠内核
  `(source, external_id)` 去重；
- 模块名展示在 `ext.module`（数字 ID），未额外查模块名映射表。