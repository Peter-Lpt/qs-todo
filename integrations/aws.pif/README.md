# AWS PIF（本机 CLI 桥接，pull）

从 AWS 移动工作平台拉「我的 PIF」待办。**不填任何密钥**：
adapter 调用本机已登录的 AWS 助手 CLI（示例：`python3 <script> pif --json`），复用本机登录态
（sid 过期时 CLI 会静默重登；密码/授权码由用户终端输入）。

实现：[`crates/qs-integrations/src/adapters/pif.rs`](../../crates/qs-integrations/src/adapters/pif.rs)；
配置契约：[`schema.json`](schema.json)。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `script` | string | ✅（或环境变量） | 空 | 拉取脚本路径；留空读 `QS_PIF_SCRIPT`，两者都缺则报配置错（支持 `~` 展开） |
| `python` | string | | `python3` | 解释器 |
| `state` | string enum | | `all` | `unread` 只看未读 / `all` 全部 |
| `limit` | integer | | `50` | adapter 侧截断，上限 500 |
| `timeout_ms` | integer | | `25000` | 单次命令超时，夹到 [100, 30000] |

## 取数命令

```bash
python3 <script> pif --json --state all
```

输出：`{command:"pif", count, items:[...]}`；0 条也是成功，不伪造条目。

## 字段映射（canonical item）

| canonical | PIF 字段 | 说明 |
|---|---|---|
| `external_id` | `pif_no` → 缺省 `process_inst_id` | 两者都没有才丢弃 |
| `kind` | — | 固定 `pif` |
| `title` | `title` → 缺省 `fields.标题` | |
| `status` | `fields.案件状态` → 缺省 `state` | |
| `priority` | `fields.优先级` | |
| `actor` | `fields.提交人` → `PIF提交人` → `负责人` → `OWNERUSER` | 标签可能缺，防御式取第一个有值的 |
| `due_at` | `fields.客户要求时间`（`TIMELINE`） | 支持 `YYYY-MM-DD[ HH:MM:SS]`；无时区按 UTC 标注 |
| `url` | `form_open_url` | |
| `source_updated_at` | `fields.最近更新`（`UPDATEDATE`） | 解析失败留空 |
| `ext` | `pif_no`/`app_id`/`process_inst_id`/`state`/`customer_due`/`fields`/附件与意见数 | |
| `raw` | 整个 item JSON | 存档/排错 |

## 失败态

| 情况 | 失败态 |
|---|---|
| 命令不存在 / 非零退出且 stderr 无登录关键字 | `config_error` |
| stderr 命中 `login`/`sid`/`401`/`403`/「请重新登录」等 | `needs_auth` |
| 超过 `timeout_ms` | `retryable`（已 kill 子进程） |
| 输出不是 JSON | `config_error` |

## 限制

- 命令没有 `--limit`/分页参数 → 每次拉全量后在 adapter 侧截断；增量靠内核
  `(source, external_id)` 去重，不做服务端水位过滤；
- PIF 的 `fields` 是中文标签映射，不同应用缺字段时留空，不会整批失败；
- 首次真机验证时本机 PIF 列表为 0 条，字段映射由假数据单测覆盖。