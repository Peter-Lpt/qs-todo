# WPS 365 · 表格待办（本机 CLI 桥接，pull）

把一张 WPS 365 多维表格（`.dbt`）里的行按列名拉成待办。**不填任何密钥**：
adapter 调用本机已登录的 WPS CLI（token 由 CLI 维护），只读、不写远端。

实现：[`crates/qs-integrations/src/adapters/wps.rs`](../../crates/qs-integrations/src/adapters/wps.rs)；
配置契约：[`schema.json`](schema.json)。

> ⚠️ **真实待办表格链接尚未提供**：链路（解析链接 → 选表 → 读记录 → 按列名映射）
> 已用假 CLI 脚本跑通单测；真实联调等用户给出链接后补。

## 配置项

| 字段 | 类型 | 必填 | 默认 | 说明 |
|---|---|---|---|---|
| `link` | string | ✅ | — | 表格的 kdocs.cn 链接（`/l/` 分享链接或带 `fileId=` 的工作空间链接） |
| `cli` | string | | 空 | WPS CLI 路径；留空读 `QS_WPS_CLI`，两者都缺则报配置错（支持 `~` 展开） |
| `python` | string | | `python3` | |
| `resolve_script` | string | | 空 | 链接解析脚本；留空读 `QS_WPS_RESOLVE_SCRIPT`，两者都缺则报配置错（支持 `~` 展开） |
| `sheet` | string | | 第一张多维表 | 数据表名或 ID |
| `title_column` | string | | `标题` | 该列为空的行丢弃 |
| `due_column` | string | | `截止时间` | 可配成实际列名；留空则不映射 |
| `status_column` | string | | `状态` | 留空则不映射 |
| `limit` | integer | | `100` | 上限 100（记录接口按页取） |
| `timeout_ms` | integer | | `25000` | 单次 CLI 调用超时，夹到 [100, 30000] |

## 取数链路

```bash
python3 <resolve_script> '<link>' --json        # → {drive_id, file_id, name}
<cli> dbsheet schema get <file_id> -o json       # → data.sheets[]（按名字/ID 选表）
<cli> dbsheet record list <file_id> <sheet_id> --page-size N -o json
```

记录内容在 `data.records[].fields`，是**字符串化 JSON**（需二次解析）；
日期类型是 `YYYY-MM-DD HH:mm:ss`，无时区按 UTC 标注。

## 字段映射（canonical item）

| canonical | 表格列 | 说明 |
|---|---|---|
| `external_id` | 记录 `id` → `fields.ID` → 标题 | 记录 id 最稳 |
| `kind` | — | 固定 `task` |
| `title` | `title_column` | 空 → `dropped(schema:title)` |
| `status` | `status_column` | |
| `due_at` | `due_column` | 解析失败留空，原值在 `ext.due_raw` |
| `url` | `link` | 打开表格的链接 |
| `group_hint` | sheet 名 | |
| `ext` | `sheet`/`sheet_id`/`file_id`/`drive_id`/`due_raw`/整行 `fields` | |
| `raw` | 整条 record JSON | |

## 失败态

| 情况 | 失败态 |
|---|---|
| 链接解析失败 / CLI 非零退出（无登录关键字） | `config_error` |
| CLI 输出 `code` 401/403 或 stderr 命中登录关键字 | `needs_auth` |
| 命令超时 | `retryable` |
| sheet 名对不上 | `config_error`，错误里列出可选 sheet 名 |

## 限制

- 只读一页（`--page-size limit`）；表格超过 100 行时后续行需要分页实现（暂不做）；
- 表格没有统一的「更新时间」列 → 不做水位过滤，增量靠内核去重；
- 真实链接未提供，字段名默认「标题/截止时间/状态」，用户可按实际表头改配置。