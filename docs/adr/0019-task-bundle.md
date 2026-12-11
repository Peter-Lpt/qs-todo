# ADR-0019 任务组（bundle）

- 状态：已接受
- 日期：2026-12-10
- 对应：ADR-0001（行契约）、ADR-0004（视图投影）、ADR-0007（只做加法）、ADR-0014（agent 接入）、ADR-0018（回收站）

## 背景

用户要把「选几条 todo 合成一个任务，绑定某个 agent 的 session，交给 agent 持续处理」作为一个后续概念。
列表里也得能看出哪些待办属于同一件事。三条已确认的口径（用户 2026-12-10 确认）：

1. 落库用**正式列**（能筛选能排序、能进契约），不用 `ext`；
2. 列表里**折叠成一条组行**，点开才展开子项；
3. 绑定 agent 复用**现有 `execution.attach`**，不加新列。

## 决策

### 1. 数据模型：一层父子，`tasks.bundle_id`

- 迁移 `crates/qs-store/migrations/qs/0007_task_bundle.sql`：`ALTER TABLE tasks ADD COLUMN bundle_id TEXT NULL`
  + `idx_tasks_bundle`，qs schema → v7。
- **组行就是一条普通任务**（父任务）：能带标题、描述、截止、执行绑定，一切现有能力照用；子项用
  `bundle_id = 组行 id` 指向它。列表靠「有没有子项指向我」认出它是组，不额外加 `is_group` 列。
- 只允许一层：子项不能再进别的组（`task.bundle` 遇 `bundle_id` 非空即 `400`）。

### 2. 命令：`task.bundle` / `task.unbundle`

- `task.bundle { ids: [..] (≥2, 去重), title?, id? }`：建组行（`title` 缺省 = 第一项标题 + 「等 N 项」，
  `sort` 取子项最小值 -1 让组行排在前面、`group_id` 继承第一项）+ 批量写子项 `bundle_id`；单个 op 原子完成。
- `task.unbundle { id }`：子项清 `bundle_id` 回列表；组行本身**软删进回收站**（它只是组的载体）。
- 事件：`task.bundle → task.bundled`、`task.unbundle → task.unbundled`；`changes` 逐实体记（组行 + 每个子项）。
- 不做级联删除的隐式语义：删组行 = 自己在列表里删那一行，GUI 侧要删整组就逐项 `task.delete`。

### 3. 绑定 agent：复用 execution

- 组行按普通任务走 `session.attach` / `task.claim`：一个组行 = 一次执行记录，执行页 / 悬浮窗的「运行中」直接复用，
  不需要 `bundle.session_id` 这种第二套状态。

### 4. 视图

- `TASK_FIELDS` 追加 `bundle_id`（非默认字段，`fields=` 显式要才返回）。
- 不加新视图：子项仍是 tasks 里的行，客户端按 `bundle_id` 折叠（开发阶段数据量小，少一套服务端投影）。

## 后果

- 组行会被当成普通任务参与统计/排序；「组完成度」由子项状态算，尚未做服务端聚合（后面给 stats 或组行自动完成再加）。
- 折叠是客户端行为：`today` 视图仍返回全部行，`limit` 截断时组内子项可能被截掉（dev 阶段接受）。
- 老客户端无影响：新列不在默认字段集，新命令是纯加法。
- **本 ADR 落地范围**：schema + 视图投影 + 两条命令 + 事件 + 契约 fixture + store 测试。GUI 折叠/合并交互是下一步。
