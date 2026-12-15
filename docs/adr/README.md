# qs-todo ADR 索引

> 契约期不可逆决策的正式记录。改动 = 新 ADR + 新 fixture 版本（`/v1` 只加法，破坏性升 `/v2`）。
> 索引优先看 [`../contract/I1-I8.md`](../contract/I1-I8.md)。

| # | 标题 | 对应 |
|---|---|---|
| [0001](0001-row-contract.md) | 行契约：ID/时间/rev/软删/changes | I1 |
| [0002](0002-mutation-batch.md) | 唯一写入口：批次 Op + 事务 | I2 |
| [0003](0003-event-model.md) | 事件模型：单向由 changes 派生 | I3 |
| [0004](0004-view-projection.md) | 查询投影：view + filters + fields | I4 |
| [0005](0005-dual-db.md) | 双库边界：领域 / 设备，唯一持库进程 | I5 |
| [0006](0006-process-boundary.md) | 进程边界：唯一持库进程 + 本地 API | I6 |
| [0007](0007-api-versioning.md) | API 版本规则：只做加法 | I7 |
| [0008](0008-ext-and-version.md) | 扩展位 ext 与响应版本字段 | I8 |
| [0009](0009-process-lifecycle.md) | 进程生命周期：qs-serve / CLI 拉起 / GUI 客户端 | G1 |
| [0010](0010-idempotency-undo.md) | 幂等 id 与 undo 冲突语义 | G2 |
| [0011](0011-ingest-dedupe-cursor.md) | 入站去重键、cursor 与失败语义 | G3 |
| [0012](0012-integration-config.md) | 集成配置契约（注册表/schema/凭据引用/测连） | I9 |
| [0013](0013-execution-session.md) | 执行/会话契约（N:M、心跳、lost、显式完成） | I10 |
| [0014](0014-agent-access.md) | Agent 接入契约（skill/hook/spawn） | I11 |
| [0015](0015-trigger-chain.md) | 触发链 v1：分诊/触发器/派发/hook/日志（qs.db v4） | I1–I3 |
| [0016](0016-integrations-framework.md) | 集成适配层：独立 crate + transport 抽象 + cursor 自管 | I9 |
| [0017](0017-task-detail-and-manual-order.md) | 任务详情编辑（description）与手动排序（sort / task.reorder） | I1 / I2 / I4 / I7 |
| [0018](0018-trash-and-retention.md) | 回收站与保留期（软删 / 恢复 / 彻底删除） | I1 |
| [0019](0019-task-bundle.md) | 任务组（bundle）：一层父子 + 折叠组行 + 复用执行绑定 | I1 / I2 / I4 |
| [0020](0020-project-config.md) | 项目级配置：`config/qs.config.json` + 集成通用配置（`x-common`） | I9 |
| [0021](0021-datasource-plugin-model.md) | 数据源插件模型：kind = 插件，内置/第三方同一契约、多实例 | I9 |
| [0022](0022-config-layers.md) | 配置三层：项目 / 机器（machine.json）/ 源实例，路径与凭据不进仓库 | I9 |
| [0023](0023-plugin-extension.md) | 第三方插件：目录扫描、manifest 校验、进程隔离、GUI 发现 | I9 |
| [0024](0024-upgrade-and-migration.md) | 升级与迁移：只加法、未知字段透传、写前备份、升级演练 | I9 |
| [0025](0025-reconcile.md) | 状态回写/对账：external_links、规则化状态机、幂等 | I9 / G3 |
| [0026](0026-rest-transport.md) | 统一 REST 适配层：分页/cursor/增量/限流；GitLab/GitHub 内置 | I9 |
| [0027](0027-today-board-and-float-recent-done.md) | 今日页轻看板（4 格数字）+ 悬浮窗最近解决/标题手势/拖拽把手 | I1 / I7 |
| [0028](0028-today-done-timeline.md) | 今日页完成时间线（今天/昨天/更早）+ 本地日界统计 + 超期降权 | I1 / I7 |
| [0029](0029-inbox-history.md) | 消息页历史与来源信息：inbox `history=1` + 分诊结果/时间字段 | I4 / I7 |
