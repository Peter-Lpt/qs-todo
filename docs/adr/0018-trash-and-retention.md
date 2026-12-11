# ADR-0018 回收站与 30 天保留

- 状态：已接受
- 日期：2026-12-10
- 对应：ADR-0001（行契约）、ADR-0004（视图投影）、ADR-0007（只做加法）、ADR-0010（撤销）

## 背景

`task.delete` 一直是软删（写 `tasks.deleted_at`），但删掉的任务在 GUI 里彻底看不见：只有 ⌘Z
那 5 秒的撤销条能救回来，超过就只剩手改库。用户要求「加一个回收站，保留最近 30 天的数据」。

## 决策

### 1. 视图：新增只读视图 `trash`

- `VIEWS` 追加 `trash`（跟随 tasks 实体）：WHERE 条件是 `t.deleted_at IS NOT NULL`，排序
  `t.deleted_at DESC, t.id`——最近删的在最上面。
- `TASK_FIELDS` 追加 `deleted_at`（默认字段集不变，只有 `fields=` 显式要才返回）。
- 不加新表、不加新列：软删时间早就落在 `tasks.deleted_at`，回收站只是「换个 WHERE 反过来看」。

### 2. 命令：新增 `task.purge`（硬删）

- 只接受已在回收站的行（`deleted_at IS NOT NULL`），否则 `400 invalid_argument`：
  列表里误点一下不会直接毁数据，必须先软删。
- 硬删只删 `tasks` 行本身；`changes` 事件流与 executions 作为审计历史保留（写一条
  `task.purge` change，事件名 `task.purged`）。
- 契约加法：`COMMAND_NAMES` / `OPS` / `EVENTS` / capabilities fixture 各加一项，其余不动。

### 3. 保留期：30 天，由 serve 定时清

- `qs_store::mutation::TRASH_KEEP_DAYS = 30` + `purge_expired_trash(db)`：删掉
  `julianday(deleted_at) < julianday('now') - 30` 的行。
- serve 的 `scheduler::spawn_trash_sweeper`：启动先跑一次，之后每小时一次；失败只打日志。
- 不做「保留期可配」：用户没提，先固定 30 天；要改就是一个常量 + 一行 SQL。

### 4. GUI：系统区加「回收站」页

- 行 = 标题 + 可留 2 个标签 + 删除时间（`12-10 14:50`）+ 「恢复」+ 垃圾桶图标（就地二次确认）。
- 顶部「清空回收站」批量硬删；侧栏计数显示当前条数。
- 数据由 loader 每 2s 兜底拉一次（跟消息/摘要同频），软删/恢复后 GUI 2s 内自然对齐。

## 后果

- 删除语义仍是「先软删、30 天后真删」；用户多一层可恢复的缓冲，代价是库里会留 30 天的死行。
- 旧客户端不受影响：`trash` 是新视图名、`task.purge` 是新命令、`deleted_at` 是非默认字段。
- 开发阶段不写历史数据迁移：旧库没有 `deleted_at` 值的行本来就不在回收站里，符合预期。
