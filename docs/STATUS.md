# 项目状态

> 面向贡献者：项目当前具备什么、怎么验证、还缺什么。最后更新：2026-12-15。

## 当前能力

- **内核 / 契约**：双库（领域 `qs.db` schema v8 + 设备 `local.db` schema v5）与迁移；UUIDv7、`rev`、
  软删、字段级 `changes`；批次 Op 幂等与 undo；视图 / 过滤 / 投影与 `json|md|text` 渲染器；
  canonical item ingest 去重与 cursor；命令注册表与 capabilities 双向校验（[I1–I11](contract/I1-I8.md)）。
- **服务**：`qs-serve` 是唯一持库 / 写进程（`127.0.0.1`，Bearer token + scope），提供 HTTP API、SSE 事件、
  集成轮询调度与启动补扫（[ADR-0006](adr/0006-process-boundary.md)、[ADR-0009](adr/0009-process-lifecycle.md)）。
- **CLI**：`qs` 子命令由 `/v1/commands` 注册表派生（`qs --help` 与 capabilities 逐项相等）；另有
  `qs report daily`、`qs hook`、`qs task spawn`、`qs run` 等组合动作。
- **配置（v2 分层）**：`config/qs.config.json`（版本 `qs.config.v2`）只放**项目共享**内容：`server` +
  `integrations[]`（`id` / `plugin_id` / `name` / `locator` 非密定位 / `config` 共享项 / `schema` 声明）；
  **机器私有**内容（`x-locator` 本机路径/命令 + `x-secret` 凭据）存 `<data_dir>/machine.json`（`qs.machine.v1`，0600，写前 `.bak`）与 `<data>/creds/`，不进仓库、不随项目分发；`enabled` 与共享项留在项目层。优先级 = schema 默认 < `integrations.common` < 源实例 config < 机器层 locator/凭据；未知字段原样透传。
  旧 `qs.config.v1` 启动时自动升级并写 `.bak`（[ADR-0020](adr/0020-project-config.md)、
  [ADR-0022](adr/0022-config-layers.md)、[ADR-0024](adr/0024-upgrade-and-migration.md)）。
- **GUI**：CPUI 主窗两区七页——工作台（今日 / 执行 / 消息 / 回顾 / 回收站）+ 系统（数据源 / 设置），
  以及可缩放悬浮窗 + 非模态详情抽屉；纯 HTTP 客户端（无 SQL、无跨库访问）。
  今日页按「第一个标签」分组、待分诊做成「全部」旁的特殊页签；行内/批量条/详情抽屉的标签都改成
  「已有标签点选（首个为主标签）+ 输入新标签回车追加」，多选时已有标签按三态批量加/去；
  单行/整批拖拽换分组与排序、
  手动/创建时间两种排序、行内改标题；主列表只显示未完成，已完成只在底部时间线显示**今天**（前 10 条可展开，
  完成行显示本地完成时刻、自动完成标「自动」），昨天与更早的完成记录统一进「回顾」页
  （按本地日期分组，支持今天/昨天/本周/上周/本月/全部范围与关键词搜索；顶部统计看板随范围显示
  已完成/新增/待办/超期、新增与完成趋势、完成来源分布）。
  消息页支持历史（`inbox?history=1`：待分诊 + 已分诊，带来源名称、处理结果/去向/原因/处理人与处理时间，
  `stats.triaged/untriaged` 计数；默认有待分诊进待分诊队列，没有则直接看全部历史；[ADR-0029](adr/0029-inbox-history.md)）。
  数据源独立成页：卡片列表（状态点 / 类型 / 凭据是否已保存 / 上次拉取与失败原因 / 启停）、新建/编辑表单
  （凭据只写不读，明确显示凭据存放位置与存储方式）、图标选择、通用配置与自动拉取间隔；
  设置页保留通用偏好、通知与悬浮窗、触发器、API/数据与关于。
  悬浮窗只做单行盘点（不分页签、不检索）：记一笔默认收成 header 上的 + 图标，点开才展开输入行；
  底部「最近解决」3 条可点行撤回，标题双击复制、三击行内改名；header 不再显示日期，分类只在每组第一行以分类色加粗出现
  （不再单独占一行组头，行内不重复标签后缀），行内只留来源/编号/优先级，超长标题截断并挂 tooltip，
  hover 时行尾固定操作槽原地替换元信息、不挤压标题，窄窗下自动隐藏元信息。
  任务列表行首有拖拽把手（手动排序时显示），↑/↓ 按钮已移除，⌥↑/⌥↓ 键盘移动保留。
  超期不再标红。右栏「今日概览」的完成度按「今日完成 /（今日完成 + 当前待办）」计算。
  触发链日志页不再出现在导航里，仅保留给 `QS_UI_AUDIT_PAGE=logs` 的审计入口。
- **任务组**：`tasks.bundle_id` 一层父子 + `task.bundle` / `task.unbundle`（组行 = 普通任务，绑定 agent 复用
  execution），折叠展示与合并交互待 GUI 落地（[ADR-0019](adr/0019-task-bundle.md)）。
- **回收站**：软删任务在 `trash` 视图里保留 30 天，可恢复或彻底删除（`task.purge` 只对回收站里的行生效），
  serve 每小时清一次过期行（[ADR-0018](adr/0018-trash-and-retention.md)）。
- **触发链**：分诊四选一 → 触发器（条件→计划、dry-run、冷却、启用 / 停用）→ 派发 → `hook.finish` 幂等回调 →
  日志按 trace 串联；ingest 成功后在**同一事务**内自动评估触发器（[ADR-0015](adr/0015-trigger-chain.md)）。
- **数据源（插件模型）**：数据源类型 = 插件，内置与第三方同一契约；同一 kind 可多实例。内置 plugin id：
  `zentao.mybugs`（我的 Bug，内置 Playwright 脚本、随仓库发布，不再依赖 `~/.agents`）、`zentao.tasks`、
  `gitlab.issues`、`github.issues`、`aws.pif`、`wps.sheet`；产品名只出现在插件 manifest/目录，核心模型只有
  `plugin_id` / `locator` / `config` / 凭据。声明式 schema（`x-locator` / `x-secret` / `x-allow-unknown` /
  `x-sort` / `x-reconcile`）驱动表单与校验；第三方可放声明式插件，也可用可执行协议插件
  （`manifest.json` + `exec`，stdin JSON → stdout items JSON，超时整组进程杀）。
  GitLab / GitHub 共用 REST 传输层（分页/cursor/ETag 增量/429 退避）。
  外部状态回写：pull 对账 + 状态机（open/closed/deleted）+ 逐源 `mapping`/`manual` guard + 幂等 mutation；
  外部已解决 → 本地按规则完成（禅道 Bug 已解决/关闭、PIF 进入已办，对应源配 `complete`）；
  列表只列待办时按 id 回查已建链的未完成任务，解决/关闭后本地待办自动完成，不回写源侧
  （[ADR-0021](adr/0021-datasource-plugin-model.md)、
  [ADR-0023](adr/0023-plugin-extension.md)、[ADR-0025](adr/0025-reconcile.md)、
  [ADR-0026](adr/0026-rest-transport.md)）。
- **agent 接入**：`agent/` 提供 skill、Claude Code hooks、DSH 包装器；`claim / beat / note / done` 只走
  HTTP / CLI；hook 300ms fail-open；会话结束只 detach，不自动完成任务（[ADR-0014](adr/0014-agent-access.md)）。

## 如何验证

```bash
cargo build --workspace     # 二进制落在 target/debug（qs-serve / qs / qs-app）
cargo test --workspace      # 单测 + 契约测试（真实临时库与本地 mock HTTP）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
bash ci/check.sh            # 上述 + 依赖边界（ci/check-deps.sh）
bash scripts/ui-audit.sh    # GUI 多场景截图 + OCR 断言（隔离数据目录与端口）
bash scripts/acceptance-datasource.sh  # 数据源插件/升级/对账/旧契约验收（离线临时库）

# 真库手动验证（隔离目录更安全）
QS_DATA_DIR=/tmp/qs-demo cargo run -p qs-serve         # 127.0.0.1:8787
curl -s 127.0.0.1:8787/v1/views/today
curl -s 127.0.0.1:8787/v1/capabilities
./target/debug/qs --help                               # 需 serve 在线
./target/debug/qs-app                                  # 未检测到 serve 时自动拉起
```

## 下一步

1. **数据安全**：`qs backup` / 恢复、`qs doctor`（含孤儿文件与残留状态检查）。
2. **触发链 runner**：`dispatch` 目前只落库；补派发队列、超时与重试，让「派发 → 执行 → 回调」全自动。
3. **性能与并发**：长写锁、大视图分页、SSE 背压压测；单批 30s 写事务上限的实测边界。
4. **集成真机联调**：WPS 多维表格需真实表格链接；GitLab / 禅道需真实地址与凭据做一轮端到端。

## 已知限制

- **CPUI 0.1.4**：无系统托盘、无 `hide_window`、无 blur / focus 事件（只能轮询 `window_focused()`）；
  小窗内的 Popover / Select 会被窗口边界裁切，模态只封本窗。macOS 的 Dock / 菜单栏能力由 `qs-app` 直接用
  AppKit 补齐，其他平台为 no-op。
- **数据源验证**：GitLab / GitHub / 禅道任务走公开 REST，本地 mock 覆盖成功 / 401 / 超时 / 分页 / 坏条目；
  禅道「我的 Bug」内置 Rust、PIF 项目内置精简脚本、WPS 桥接由 mock / 假 CLI 覆盖；端到端联调仍需真实地址与凭据。
  WPS 真实表格链接待提供；PIF 已在本机真机验证待办与已办回查（处理后待办自动完成）。部分上游字段（如只有日期的截止时间）刻意不映射进
  `due_at`，留在 `ext` 里。
- **凭据**：机器层 `machine.json` / 兼容的 `<data>/creds/` 都是本地明文文件（`0600`），响应中脱敏；
  不是服务端加密方案，共享机器需自行评估。
- **日报/看板时区**：`summary-stats` 已支持 `tz_offset_minutes`（GUI 传本地偏移），看板与完成时间线同口径；
  该偏移按当前时刻计算，夏令时切换当天可能有 1 小时误差（东八区无夏令时，暂不处理）。
- **触发器冷却**：自动 fire 遇冷却静默跳过（不写日志，避免噪声）；手动 fire 保留冷却日志。
- **完成来源**：`done_source` / `done_at` 不在 `tasks` 视图默认字段白名单内（需显式 `fields` 请求）。
- **hook 幂等**：重复回调只产生 0 change，但仍会写一条空 changes 的 mutation 行（幂等标记，可接受）。
