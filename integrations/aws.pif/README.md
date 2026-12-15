# AWS PIF（项目内置脚本，pull）

从 AWS 移动工作平台拉「我的 PIF」待办。**不填任何密钥**：
adapter 默认使用项目自带的精简脚本 [`pif.py`](pif.py)（编译期内嵌，不依赖个人 skill 目录），
复用本机 `~/.aws-assistant` 登录态（sid 过期时脚本会静默重登）。
脚本只保留「待办/已办列表 + PIF 表单要点字段」，邮件、待阅、快催、表单写入等功能不在项目内重复实现。

实现：[`crates/qs-integrations/src/adapters/pif.rs`](../../crates/qs-integrations/src/adapters/pif.rs)；
配置契约：[`schema.json`](schema.json)。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `python` | string | | `python3` | 解释器 |
| `aws_pif_script` | string | | 空 | 可选：覆盖内置脚本的绝对路径（仅调试/测试；支持 `~`、`QS_PIF_SCRIPT` 环境变量） |
| `state` | string enum | | `all` | `unread` 只看未读 / `all` 全部 |
| `limit` | integer | | `50` | adapter 侧截断，上限 500 |
| `timeout_ms` | integer | | `25000` | 单次命令超时，夹到 [100, 30000] |

## 取数命令

```bash
# 手动运行（默认走项目内置脚本时，adapter 等价于 `python3 - pif --json ...`）
python3 integrations/aws.pif/pif.py pif --json --state all

# 回查已办盒子，确认处理后的 PIF
python3 integrations/aws.pif/pif.py pif --json --state all --history PIF20261246146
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
| `ext` | `pif_no`/`app_id`/`process_inst_id`/`state`/`customer_due`/`fields` | |
| `raw` | 整个 item JSON | 存档/排错 |

## 失败态

| 情况 | 失败态 |
|---|---|
| 命令不存在 / 非零退出且 stderr 无登录关键字 | `config_error` |
| stderr 命中 `login`/`sid`/`401`/`403`/「请重新登录」等 | `needs_auth` |
| 超过 `timeout_ms` | `retryable`（已 kill 子进程） |
| 输出不是 JSON | `config_error` |

## 限制

- 脚本没有 `--limit` → 每次拉全量后在 adapter 侧截断；增量靠内核
  `(source, external_id)` 去重，不做服务端水位过滤；
- 待办里处理后的 PIF 会消失；adapter 用 `--history` 按 PIF 编号回查已办盒子，
  命中就把本地待办标成 `closed` 交给对账；
- PIF 的 `fields` 是中文标签映射，不同应用缺字段时留空，不会整批失败；
- 已办盒子里混有需求管理等流程，脚本只认流程类型以 `PIF` 开头的条目。
