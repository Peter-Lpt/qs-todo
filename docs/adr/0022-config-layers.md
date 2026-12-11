# ADR-0022 配置分层与归属：项目 / 机器 / 源实例

状态：已接受（2026-12-11），取代 ADR-0020 的「凭据写进项目配置」部分

## 背景

ADR-0020 让 serve 把完整快照（含凭据、脚本路径）写回 `config/qs.config.json`。
凭据 0600 但不该进仓库；个人绝对路径（`~/.agents/...`）更不能进仓库。

## 决策

配置分三层，**越靠下越本机、越不进仓库**：

| 层 | 文件 | 内容 | 可提交 | 覆盖关系 |
|---|---|---|---|---|
| 项目层 | `config/qs.config.json`（`qs.config.v2`，gitignore；example 入库） | server、`integrations.common`（x-common 默认值）、每个源的项目级 config（地址、项目 id、范围、分组等） | 是（模板/团队共享） | 基础值 |
| 机器层 | `<data_dir>/machine.json`（`qs.machine.v1`，0600，写前备份 `.bak`） | schema 里 `x-locator` 的本机路径/命令、所有 `x-secret` 凭据、本机偏好 | 否 | 永远覆盖项目层/默认值 |
| 源实例层 | `local.db.sources.config`（由项目层 apply 或 GUI 写入） | 该源实例的专有配置；不应含 locator/secret | 由项目层派生 | 覆盖默认与 common |

- 优先级：`schema 默认 < integrations.common（x-common 键） < 源实例 config < 机器层 locator/凭据`。
- 凭据文件 `<data_dir>/creds/<id>.json`（0600）保留；机器层只是把「账号/密码等 x-secret」也收进来，
  合并时机器层优先。
- JSON 里未知键**读入保留、写回原样**（forward-compat）；`_` 开头键视为注释。
- serve 写项目文件前把 locator/secret 从行数据里摘掉；`persist` 先同步 machine.json，再写项目文件。
- GUI：新建/编辑表单仍然 schema 驱动；locator 字段在源表单里填，提交后由服务端拆到机器层；
  留空表示「保留已保存值」；`GET /v1/machine/{id}` 可查看/修改机器层字段。

## 后果

- 干净 clone + 一份（或 GUI 填）配置即可跑；个人路径与凭据不会进仓库。
- 升级/重装只带 `integrations/` 与 `machine.json` 即可恢复；配置漂移可见（机器层单独可审计）。
