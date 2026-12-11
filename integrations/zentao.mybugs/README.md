# 禅道 · 我的 Bug（内置 REST，pull）

拉「指派给我 / 由我创建 / 由我解决 / 由我关闭」的 Bug。**内置实现，不依赖任何个人目录脚本**：
`crates/qs-integrations/src/adapters/zentao_mybugs.rs` 直接走禅道网页端 legacy 登录 + 列表页解析，
干净 clone 后只需填地址、账号、密码即可用（密码只进 `<data_dir>/machine.json`，不进仓库）。

为什么不用 REST API v1：禅道 v1 没有「我的 Bug」全局视图（只有 executions→tasks），所以这里：
`GET user&f=login` 拿 `zentaosid` → `refreshRandom` 拿随机数 → `POST user&f=login&t=json`
（密码 = `md5(md5(password) + verifyRand)`）→ `GET m=my&f=work&mode=bug&type=...`，
数据在页面 `zui-create-dtable` 属性里，按 `recTotal` 翻页。

契约：[`schema.json`](schema.json)（唯一事实源，GUI 表单与校验共用）；
上游约定见 [ADR-0021](../../docs/adr/0021-datasource-plugin-model.md)。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `base_url` | string | ✅ | — | 禅道根地址，如 `https://zentao.example.com` |
| `account` | string | ✅（凭据） | — | 禅道用户名；属本机凭据，写 `machine.json`/凭据文件 |
| `password` | string | ✅（凭据） | — | 只存凭据，不写项目配置 |
| `type` | enum | | `assignedTo` | `assignedTo` / `createdBy` / `resolvedBy` / `closedBy` |
| `module` | string | | — | 模块名或模块 ID（可空） |
| `limit` | integer | | `100` | 单页上限 500 |
| `timeout_ms` | integer | | `10000` | 夹到 [100, 30000]；`x-common` 可全局设 |
| `reconcile_mode` | enum | | `suggest` | 外部关闭后：`suggest` 只记建议 / `complete` 自动完成 / `ignore` |
| `reconcile_guard` | enum | | `user_modified` | 本地手改过则跳过写回；`none` 不守护 |

## 字段映射

| canonical | 来源 | 说明 |
|---|---|---|
| `external_id` | `bug.id` | 去重键 |
| `title` | `bug.title` | |
| `url` | `{base_url}/index.php?m=bug&f=view&bugID=<id>` | |
| `state` | 禅道状态 | 归一 `open/closed/deleted`（见 `x-reconcile`） |
| `external_status` | `bug.status` | 原样保留（如 `resolved`/`closed`） |
| `priority` | `bug.pri` | 原样 1–4 |
| `ext` | 其余字段 | `productName`、`module`、`severity`、`openedDate`、`assignedTo` 等 |

## 限制

- 只读：不回写禅道（pull-only）。
- 登录态只存在于一次 poll 的内存里；Cookie 不外落。
- 深色/浅色无关；真实禅道端到端联调需自备实例与账号。