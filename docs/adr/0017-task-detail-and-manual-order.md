# ADR-0017 任务详情编辑与手动排序

- 状态：已接受
- 日期：2026-12-09
- 对应：ADR-0001（行契约）、ADR-0002（批次写入口）、ADR-0004（视图投影）、ADR-0007（只做加法）

## 背景

用户反馈「待办列表没有常规的编辑、拖拽排序」「待办应该要有详情」。盘点现状：

1. `tasks.sort` 列早已存在，但不在视图字段集、视图也不按它排序——契约缺投影与排序语义，拖拽无从持久化；
2. 没有备注/描述列，`task.note` 只写不读（写一条 note 事件，但视图不投影），GUI 没有可编辑的备注；
3. 编辑只能走 CLI/命令，GUI 列表行不可改、没有详情面板；
4. 悬浮窗是无边框置顶小窗，任何浮层/模态都会被裁切（CPUI 0.1.4 平台限制）。

## 决策

### 1. 备注用新列 `tasks.description`（qs.db v6）

- 迁移 `crates/qs-store/migrations/qs/0006_task_description.sql`：`ALTER TABLE tasks ADD COLUMN description TEXT NULL`。
- `TaskDraft`/`TaskRow`/INSERT/change diff/`TASK_PATCH_FIELDS` 全链路加 `description`，`task.add`/`task.update` 可选传，`null` 清空。
- 不复用 `task.note`：note 是只写事件流，没有读模型；把 note 改成可读会改变已有事件语义。description 是任务的一等字段，与 title 同级。
- 视图字段 `description` 需显式 `fields` 请求，默认 9 字段集不变——避免旧客户端因多字段而破坏「默认集」契约。

### 2. 手动排序语义 `order=manual`

- `TASK_FIELDS` 追加 `sort`；`GET /v1/views/tasks|today?order=manual` → `ORDER BY t.sort, t.created_at, t.id`。
- 不传 `order` 保持现状（tasks 按 updated_at DESC、today 按到期/优先级）；`order=updated` 显式表达现状语义。
- 非 tasks/today 视图或非法值 → `400 invalid_argument`。
- 理由：`sort` 是用户显式意图，默认视图顺序是产品语义；两者必须可区分，否则「拖拽过的顺序」会污染默认列表。

### 3. 新增批量命令 `task.reorder`

- 契约：`POST /v1/commands/task.reorder`，args `{"ids":["id1","id2",...]}`；`ids` required、非空、元素字符串、batch 内不重复（否则 400）。
- 语义：**先全量校验再写**——任一 id 不存在/已删除 → `404 not_found` 且零部分写入；校验通过后按 ids 顺序把 `sort` 写成 `0..n-1`。
- 一个 mutation、一个事务；每行一条 change：`{op:"task.reorder", entity:"task", entity_id, fields:{sort:{was,now}}}`（事件映射到已有的 `task.updated`，不新增事件名）。
- 同一目标顺序重复提交幂等；`POST /v1/mutations/{id}/undo` 一次整批恢复原 sort；`task.update` 的 undo 也恢复 sort。
- 理由：拖拽是高频率、整列表语义的操作，逐条 `task.update` 会产生 N 个 mutation、N 次事件并留下半写状态；批量命令让「顺序」成为一次原子意图。

### 4. GUI 用非模态详情抽屉，列表行内只改标题

- 主窗右侧 320px 非模态详情列（替/压 today rail；窄窗隐藏 rail），双击标题或选中后 `E` 打开，`Esc` 关闭。
- 字段编辑走单字段 `task.update`（title/priority/due_at/group_id/tags/description），失败 toast 且保留输入。
- 行内只双击改标题（Enter 保存 / Esc 取消），其余字段进抽屉——避免列表行出现多个可编辑控件。
- 拖拽用 CPUI `ui.reorderable`，仅在同一个分组内（跨组无语义）；松手后把「展示顺序（按标签分组、组内行序，含已完成）+ 快照其余任务按原相对顺序」拼成全局 id 序列调用 `task.reorder`，乐观更新、失败回滚。
  - 修订（2026-12-10）：列表分组从「超期 / 今日 / 无截止」三个时间桶改成「按任务第一个标签分组、无标签进未分类」；`无截止` 桶被用户点名去掉。`task.reorder` 契约不变，变的是展示顺序怎么拼。
- 搜索/标签过滤/分组折叠/状态筛选下禁用拖拽（给 tooltip）：过滤后的顺序不能代表全局顺序，禁用避免误写。

## 后果

- 契约只做加法：新增视图字段、`order` 参数与 `task.reorder` 命令；旧客户端不传新字段/参数时行为不变。
- 客户端 `snapshot()` 需显式请求 `fields`（含 tags/source_id/external_id/url/description/sort）并带 `order=manual`；对旧 serve 做 Api 错误降级。
- 排序只在 GUI 拖拽路径写入；CLI/Agent 仍可用 `task.reorder`，两者同一契约。
- 备注与描述并存：`task.note` 保留为事件型笔记（写入审计/未来读模型），GUI 备注用 description；文档需写清避免混用。