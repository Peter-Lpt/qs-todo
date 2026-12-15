# 数据源插件（integrations）

数据源类型 = **插件**。内置插件与用户插件用同一套契约：目录扫描 + `schema.json`（声明式）或
`manifest.json` + `exec`（可执行协议）；同一 kind 可多实例。核心模型只认 `plugin_id` / `locator` /
`config` / 凭据，不出现任何上游产品名。决策见 [ADR-0021](../docs/adr/0021-datasource-plugin-model.md)、
[ADR-0022](../docs/adr/0022-config-layers.md)、[ADR-0023](../docs/adr/0023-plugin-extension.md)、
[ADR-0026](../docs/adr/0026-rest-transport.md)。

## 内置插件

| plugin id | 类型 | 方向 | 说明 |
|---|---|---|---|
| `zentao.mybugs` | REST（禅道 legacy 登录） | pull | 我的 Bug：内置 Rust 实现（登录/列表/翻页），不依赖 `~/.agents` 个人脚本 |
| `zentao.tasks` | REST v1 | pull | 执行（execution）下任务 → canonical item，需要 token |
| `gitlab.issues` | REST v4 | pull | GitLab issue，支持多实例 |
| `github.issues` | REST v3 | pull | GitHub issue，支持多实例 |
| `aws.pif` | 本机命令（x-locator） | pull | 项目内置精简脚本，复用 aws-assistant 登录态；脚本覆盖路径属机器层 |
| `wps.sheet` | 本机命令（x-locator） | pull | 金山文档智能表格按列名成待办；脚本路径属机器层 |

`integrations/<plugin_id>/` 下放该插件的 `schema.json`（表单与校验的唯一事实源）和 README。
扫描顺序：仓库内置 → `<data_dir>/plugins/<id>/`（用户插件，同名以用户目录为准）。

## 目录

| 目录 | 说明 |
|---|---|
| [`zentao.mybugs/`](zentao.mybugs/README.md) | 禅道「我的 Bug」（内置 REST） |
| [`zentao.tasks/`](zentao.tasks/README.md) | 禅道执行任务（REST v1） |
| [`gitlab.issues/`](gitlab.issues/README.md) | GitLab issue（REST v4） |
| [`github.issues/`](github.issues/README.md) | GitHub issue（REST v3） |
| [`aws.pif/`](aws.pif/README.md) | AWS PIF（项目内置精简脚本） |
| [`wps.sheet/`](wps.sheet/README.md) | WPS 智能表格（本机 CLI 桥接） |

## 三种接入方式

1. **声明式插件（推荐给只读列表）**：只放 `schema.json`，字段标 `x-locator`（本机路径/命令，进
   `machine.json`）、`x-secret`（凭据）、`x-sort`（排序）、`x-reconcile`（状态回写规则）、
   `x-allow-unknown`（是否允许未知配置键）。没有可执行代码的源类型（如 push/webhook 接收端）
   也可以只用声明式 schema 落库。
2. **可执行协议插件（第三方脚本）**：`manifest.json` 声明 `id` / `schema` / `exec`（命令模板，支持
   `{{config.x}}`、`{{locator.x}}`），进程 `stdin` 收到一份 JSON（`{source_id, config, credentials,
   cursor}`），`stdout` 最后一行返回 `{"items":[canonical item...],"cursor":{...}}` 或
   `{"error":{...}}`。进程在独立进程组运行，整体超时后 kill 进程组；错误沿 `AdapterError` 分类上报。
3. **Rust 内置适配器**：需要复杂鉴权/分页的源（GitLab/GitHub/禅道）编译进二进制，走统一
   `Transport`（分页 cursor、429/5xx 退避、ETag 增量），不读写数据库。

## 数据流

```
项目层 config（地址/项目/范围） + machine.json（x-locator / x-secret） + creds 文件
        │  合并优先级：schema 默认 < integrations.common < 源 config < 机器层
        ▼
adapter.poll(config, credential, cursor) ──► PollBatch{items, next_cursor, dropped, note}
        │                                    （canonical item，ADR-0011）
        ▼
POST /v1/ingest ──► 去重 (source, external_id) / 游标水位 / 双状态轴 / changes
        │
        └─► pull 对账：外部 closed → 本地按 reconcile_mode / reconcile_guard 完成（ADR-0025）
```

适配层职责边界：拼请求、解析响应、映射 canonical item、解释 cursor、失败归类；**不负责**去重、
写库、调度（内核），也不读项目配置文件（配置与凭据由调用方注入）。

## 新增一个 kind

1. 建 `integrations/<id>/schema.json`（id 用 `<产品>.<视图>` 命名空间，如 `my.co_v2_view`）。
2. 需要代码就加 `manifest.json` + `exec`，本地 `stdin/stdout` 自测；或直接放
   `<data_dir>/plugins/<id>/` 做用户插件（不改核心代码）。
3. GUI 设置页会扫描到新插件并按 schema 渲染表单，无需改前端。
4. 加契约测试：`integrations/*/schema.json` 必须通过 `cargo test -p qs-integrations`，示例见
   `crates/qs-integrations/tests/plugin_demo.rs`。
