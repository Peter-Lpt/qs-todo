# 待办软件竞品调研与 qs-todo 差距分析

- 日期：2026-12-09
- 作者：项目维护者
- 版本基线：qs-todo 2026-12-09 的工作树（本报告是当时的调研快照）
- 方法：读仓库（README / docs/STATUS.md / docs/adr / docs/contract / contracts/v1 / 关键源码）+ 竞品官方文档与定价页
- 引用口径：竞品事实附链接；qs-todo 事实附 `file:line`。凡是「推测」都显式标注，不写成事实。
- 行号口径：基于 2026-12-09 的工作树快照；若行号漂移，以 `grep -n` 为准。

> **快照说明**：本报告写于 2026-12-09。其中 P0 项（详情抽屉、行内编辑、手动排序与 `task.reorder`）已按
> [ADR-0017](../adr/0017-task-detail-and-manual-order.md) 落地；§2「现状清单」与 §5 路线图按当时状态保留，
> 当前能力以 [docs/STATUS.md](../STATUS.md) 为准。

---

## 0. 结论摘要

1. **先补「编辑闭环」，不是先补「图片」。** 用户现在能新建、完成、删除、推迟，但**改不了一个字**——标题、备注、任意日期、优先级、标签都没有编辑入口；这是与所有主流待办软件差距最大的一档，也是成本最低的一档。
2. **拖拽排序必须先补后端契约，否则做了也是假排序。** `tasks.sort` 列（`crates/qs-store/migrations/qs/0001_init.sql:22`）和 `task.update {sort}`（`crates/qs-store/src/mutation.rs:756`）都已存在，但 `sort` 不在视图字段里、视图也不按它排序（`crates/qs-core/src/views.rs:25-54`、`crates/qs-store/src/query.rs:506-519`）→ 写了不生效。要一次做三件事：暴露 `sort` + 视图支持 `order=manual` + 新增批量 `task.reorder`。
3. **详情面板是这轮的核心载体，且应做成主窗右侧抽屉（drawer），不要做成模态。** 模态只封本窗、悬浮窗里的浮层会被窗口边界裁切（CPUI 0.1.4 平台限制），抽屉能同时保留列表上下文。
4. **图片值得做，但只做最小 MVP，排 P2。** 依据两点：CPUI 0.1.4 已具备剪贴板取图、文件拖入、PNG/JPEG/WebP 解码与渲染，GUI 侧边际成本低；但后端要新增附件表、文件落盘、清理/备份/安全一整套，而用户感知频率明显低于编辑与排序。**结论：不做完整附件系统；做「详情抽屉里的单图/多图粘贴与拖入」MVP。**
5. 优先级建议：P0 = 详情抽屉（含描述列）、标题行内编辑、日期/优先级/标签编辑、排序契约；P1 = 服务端搜索、快捷键、提醒、子任务、中文自然语言日期、分组管理；P2 = 图片 MVP、重复任务、统计回顾、导入导出。
6. 竞品的最小完备集：**编辑/详情、拖拽排序、提醒、标签或项目**是 7/7 都有；**附件**只有 5/7（Things 3、Google Tasks 明确不做）；**重复任务** 6/7（Google Tasks 没有）。qs-todo 完整支持 0 项，「标签」只是半成品。
7. 反面样本同样重要：Google Tasks 无附件、无标签/优先级、无原生重复，仍是千万级用户产品——说明**「编辑 + 排序 + 提醒」比「附件」更接近刚需**。

---

## 1. 竞品矩阵

### 1.1 功能 × 产品

| 能力 | Todoist | Things 3 | TickTick | Microsoft To Do | Apple 提醒 | Google Tasks | 飞书任务 |
|---|---|---|---|---|---|---|---|
| 信息架构 | 项目 > 分区 > 任务 + 标签/过滤器 | 区域 > 项目 > 标题 > 待办 | 清单 > 任务 + 标签/过滤器 | 列表 > 任务 > 步骤 | 列表 > 提醒 > 子任务 | 列表 > 任务 > 子任务 | 清单 > 任务 > 子任务 |
| 行内编辑 | 否（点开 task view 编辑） | 是（点击即改） | 是（列表内改标题/日期） | 是（列表内改标题） | 是 | 是 | 部分 |
| 详情面板 | 是（右侧栏+评论/子任务/附件） | 是（备注/清单/日期/标签） | 是（三栏第三栏） | 是（步骤/备注/附件） | 是（i 详情） | 是（备注/子任务） | 是（描述/附件/评论/自定义字段） |
| 拖拽排序 | 是（多选拖；Today/Upcoming 等视图除外，仅桌面/Web） | 是（全应用拖放 + Magic Plus） | 是（列表/看板/时间线） | 是（列表内） | 是（手动排序） | 是（列表内） | 是（清单内） |
| 重复任务 | 是（全套餐） | 是 | 是（Pro，自定义规则） | 是（日/工作日/周/月/年/自定义） | 是 | 否（原生不支持） | 是（循环创建，自动生成下一周期） |
| 提醒/通知 | 是（日期+时间自动；自定义/位置提醒 Pro） | 是 | 是（多次/重复/位置/邮件/持续提醒） | 是 | 是（时间+位置） | 部分（仅应用内时间，API 只暴露日期） | 是 |
| 标签/项目 | 项目+标签+过滤器 | 区域/项目/标题/标签 | 清单+标签+过滤器 | 列表+重要+步骤 | 列表+标签+智能列表 | 仅列表 | 清单+自定义字段+关注人 |
| 附件/图片 | 是（免费 5 MB / 付费 100 MB） | **否**（只能放链接；Mail to Things 明确忽略附件） | 是（免费 1 个/天，Pro 199 个/天） | 是（图片/文件，单任务 25 MB） | 是（图片/URL，可拖入） | **否** | 是（单任务上限 500 个） |
| 自然语言日期 | 是（"明天下午 4 点"） | 部分（可输入日期短语） | 是（NLP，中英文） | 部分（快捷选项） | 部分（快捷选项） | 否 | 部分 |
| 快捷键 | 强（Q 快速添加、命令） | 强（全键盘操作） | 强（命令菜单） | 中 | 中 | 弱 | 弱 |
| 搜索/过滤 | 是（过滤器视图） | 是（快速查找） | 是（智能过滤） | 是（智能清单） | 是（智能列表） | 弱（仅列表） | 中 |
| 统计/回顾 | 是（Karma/报告，Pro 全量历史） | 部分（日志） | 是（统计/番茄/习惯） | 部分 | 部分 | 无 | 部分 |
| 跨端同步 | 全平台云同步 | Apple 生态 + Things Cloud | 全平台云同步 | 全平台云同步 | Apple 生态 iCloud | Google 账号云同步 | 飞书云 |
| 导入/导出 | 是（导入其他 App/导出备份） | 部分（导入强、导出弱） | 是（导入/导出） | 部分（可从 Todoist 导入） | 部分（依赖系统备份） | 部分（Takeout 导出） | 部分 |
| 价格 | 免费；Pro $5/月（年付 $60）；Business $8/人/月 | 买断：Mac $49.99 / iPhone $9.99 / iPad $19.99 / Vision $29.99 | 免费；Premium $49.99/年 | 免费 | 免费（Apple 设备） | 免费 | 免费版 + 企业付费 |

> 矩阵依据见第 7 节链接；"部分"表示能力存在但受限（如 Google Tasks 的时间只有自家 App 可见）。导入/导出为非决策关键项，未逐项核实，仅作参考。

### 1.2 逐个产品要点

**Todoist**——「任务视图（Task View）」是行业标杆：点任务开右侧详情，含描述、日期+时间+时长、Deadline、优先级、标签、评论、子任务（可再嵌套）、附件、提醒、指派人；顶栏可前后翻任务、复制链接、复制为 Markdown、打印、看活动记录。免费版就有子任务/标签/描述/提醒/循环日期，附件 5 MB；Pro 解锁自定义提醒、Deadline、100 MB 附件、日历/表格布局与完整报告。快速添加 `Q` 键 + 可拖到任意位置的红色添加键，自然语言解析日期（"每月报告"里的"每月"会被误识别，可点掉或全局关闭）。拖拽排序支持多选拖动，但 Today/Upcoming/过滤器/标签视图内不能拖，且仅 Web/桌面端可多选重排。→ **启示：详情面板 + 附件都挂在 task view 上；编辑入口是"打开详情"，不是行内。**

来源：[Todoist Task View](https://www.todoist.com/help/todoist/features/use-the-task-view-to-manage-tasks-in-todoist-eDeRDO0C)、[Todoist Pricing](https://www.todoist.com/pricing)、[Todoist Help – Introduction to tasks](https://todoist.com/help/articles/introduction-to-tasks)。

**Things 3**——交互设计标杆，核心是「拖放一切」：Magic Plus 按钮可拖到任意位置，拖进项目列表即新建，拖到任意位置即插入；列表内拖动重排、多选整体移动；标题/清单/备注（Markdown）/日期/标签/提醒都在详情里。**明确不支持附件**：官方 FAQ 说 Mail to Things "File attachments are not supported and will be ignored"，社区与评测一致认为只能放链接。买断制、无团队协作、Apple 生态独占。→ **启示：行内编辑 + 拖拽可以做到极致体验，附件不是必需品。**

来源：[Things 官网/定价](https://culturedcode.com/things/)、[Things 功能页](https://culturedcode.com/things/features/)、[Mail to Things FAQ](https://culturedcode.com/things/support/articles/2908262/)。

**TickTick**——把「待办 + 日历 + 番茄 + 习惯」塞进一个 App：列表视图是三栏（清单 / 任务 / 详情，详情里可写备注、插图、Markdown）；支持 NLP 自然语言时间、看板、时间线、艾森豪威尔矩阵、位置/重复/持续提醒、共享清单与指派。免费版限制 9 个清单、每清单 99 任务、每天 1 个附件；Premium $49.99/年，299 清单 / 每清单 999 任务 / 每天 199 附件。→ **启示：中文本地化最彻底的竞品；「详情里放图片」是它的常规做法，但附件配额是付费点。**

来源：[TickTick Features](https://ticktick.com/features)、[TickTick Pricing](https://ticktick.com/upgrade)。

**Microsoft To Do**——免费、全平台、与 Outlook 任务互通；「我的一天」是每日规划器（每天重置，需重新拉取），任务是「列表 > 任务 > 步骤（steps）」，详情里加截止日、提醒、重复（日/工作日/周/月/年/自定义）、备注、附件（图片/文件，单任务 25 MB，微软支持文档口径）；智能清单含我的一天/重要/已规划/全部/已完成/分配给我/已标记邮件/今天到期。→ **启示：结构极简（列表+步骤+提醒）也能成为主流产品；「步骤」是子任务的最轻实现。**

来源：[Microsoft To Do 产品页](https://www.microsoft.com/en-us/microsoft-365/microsoft-to-do-list-app)、[Windows Central：To Do 附件上线](https://www.windowscentral.com/microsoft-do-beta-adds-file-attachments-ios-android-and-windows)。

**Apple 提醒**——列表/分栏/智能列表/置顶；子任务可用 `⌘]` 或把一个提醒拖到另一个上生成；支持标签（`#标签`，本身不触发通知）、时间与位置提醒、图片/URL 附件（详情里 Add image / Add URL，也可从别的 App 拖入）；iCloud 同步。免费、无跨平台。→ **启示：附件入口就一个「添加图片」，不搞文件管理，用户也够用。**

来源：[Reminders 使用手册](https://support.apple.com/guide/reminders/welcome/mac)。

**Google Tasks**——极简：任意入口捕获任务、任务下加详情与子任务、Gmail/Calendar 联动、截止日与通知；**无附件、无标签/优先级、无原生重复任务**，时间信息 API 只暴露日期（第三方只能看到全天）。免费无付费层。→ **启示：功能最少的对照组，仍被大量用户使用；但一旦用户需要重复/提醒/附件就会流失。**

来源：[Learn about Google Tasks](https://support.google.com/tasks/answer/7675772)、[2sync: Todoist vs Google Tasks](https://2sync.com/blog/todoist-vs-google-tasks)、[ONES：Google Tasks 指南](https://ones.cn/blog/knowledge/google-tasks-kanban-board)。

**飞书任务**——协作向：任务详情页可加附件（单任务上限 500 个）、评论、关注人、自定义字段；重复任务按规则完成后自动生成下一周期（可自定义间隔）；与消息/文档/日历深度打通。→ **启示：附件是协作场景的刚需，但个人待办不一定。**

来源：[飞书帮助中心 – 在任务中添加附件](https://www.feishu.cn/hc/zh-CN/articles/360049067849)。

**对照：Sunsama / Akiflow**（非核心）——都主打「日历 + 任务」时间块：Sunsama 引导式日规划（把任务排进日历、每日回顾），Akiflow 用 AI 做每日规划与时间块，支持从任意 App 分享链接/文本/文件生成任务。二者都把「快速捕获 + 日期时间」放第一位，详情很轻。→ **启示：qs-todo 若走「个人 + Agent」路线，时间块/每日回顾比附件更贴合定位。**

来源：[Sunsama（App Store）](https://apps.apple.com/us/app/sunsama-daily-planner/id1533397486)、[Akiflow（Google Play）](https://play.google.com/store/apps/details?id=com.akiflow.akiflow)。

---

## 2. qs-todo 现状清单

### 2.1 已支持（用户可感知）

| 能力 | 说明 | 证据 |
|---|---|---|
| 新建任务 | 弹窗填标题、优先级 P0-P3、截止（无/今天/明天）、标签 | `crates/qs-app/src/app.rs:3398` |
| 快速添加行 | 列表底部一行回车即建 | `crates/qs-app/src/app.rs:1525` |
| 悬浮窗捕获 | 全局浮窗输入标题回车入库 | `crates/qs-app/src/float.rs` |
| 完成 / 重开 | checkbox、`Enter`、右键菜单 | `crates/qs-app/src/app.rs:1586`、`:1685-1745` |
| 删除 / 恢复 / 撤销 | 行尾垃圾桶、`⌫`/`⌦`、`⌘Z` + 撤销条（8s） | `crates/qs-app/src/app.rs:1640`、`:1716`、`:1308-1345` |
| 推迟到明天 | 右键「推迟到明天」 | `crates/qs-app/src/app.rs:1665`、`:3883` |
| 键盘导航 | `↑↓` 选中、`Enter` 完成、`Esc` 取消、`⌘K` 搜索 | `crates/qs-app/src/app.rs:1685-1745` |
| 标签筛选 | 顶部 chip 过滤（本地） | `crates/qs-app/src/app.rs:799-820` |
| 分组筛选 | 全部 / 工作 / 个人（按 `group_id` 有无） | `crates/qs-app/src/app.rs:150`、`:1211-1215` |
| 五页结构 | 今日 / 执行 / 收件箱 / 监控 / 日志 / 设置 | `crates/qs-app/src/app.rs:106`、`:922-928` |
| 来源与执行 | 集成源（GitLab/禅道/PIF/WPS）、claim/beat/detach、分诊/触发器/调度 | `crates/qs-api/src/commands.rs:9-26` |
| 日报 | `summary.stats`（今日新增/完成率/超期等） | `crates/qs-api/src/commands.rs:9-26` |
| 离线与容错 | 客户端快照 + 本地缓存 + 错误条 | `crates/qs-app/src/client.rs` |

### 2.2 半成品（有数据/接口，但用户用不上）

| 能力 | 现状 | 证据 | 缺什么 |
|---|---|---|---|
| 备注 | `task.note` 能写，写进 `tasks.ext.notes` 数组；**任何视图都不返回** | `crates/qs-store/src/mutation.rs:935-970`；`crates/qs-core/src/views.rs:25-54` | 读取路径 + GUI 入口（详情面板） |
| 排序 | `sort` 列 + `task.update {sort}` 都在，但视图不返回、不按它排序 | `crates/qs-store/migrations/qs/0001_init.sql:22`；`crates/qs-store/src/mutation.rs:756-758`；`crates/qs-store/src/query.rs:506-519`；`crates/qs-core/src/views.rs:25-54` | 字段暴露 + 排序语义 + 批量重排命令 |
| 标签 | 新建时可填、可筛选；建后只在详情抽屉里随 `task.update` 的 `tags` 字段改 | `crates/qs-app/src/client.rs`（`update_task`） | 行内标签编辑 |
| 分组 | `group_id` 字段存在，只有「全部/工作/个人」三档筛选；无分组 CRUD，新建时不能选组（只有设置里的默认分组） | `crates/qs-app/src/app.rs:1211-1215`；`crates/qs-app/src/settings.rs:157`；`crates/qs-api/src/commands.rs:9-26`（无 group.*） | `group.*` 命令 + 侧栏分组区 |
| 搜索 | 仅本地标题小写子串，且只覆盖快照前 100 条 | `crates/qs-app/src/app.rs:799-820`；`crates/qs-app/src/client.rs:676` | 服务端过滤（`title contains`）+ 全量/分页 |
| 日期 | 只有 无 / 今天 / 明天 三档 + 「推迟到明天」；无具体日期、无时间 | `crates/qs-app/src/app.rs:3398`、`:3883` | 日期选择器 + 时间；`due_at` 本身是完整时间戳 |

### 2.3 缺失（竞品普遍有、用户能感知）

- **任务编辑**：标题、描述/备注、任意日期时间、优先级、标签都改不了 → 只能删了重建。
- **任务详情**：没有详情面板（只有「执行详情」，是 Agent 运行记录，不是待办详情）。
- **拖拽排序**：`ui.reorderable` 可用但列表没接；数据层也没闭环。
- **提醒/通知**：无任何定时提醒（只有截止日文本 + 超期高亮）。
- **重复任务**：无。
- **子任务/清单**：无（不能把"装修"拆成"选建材/联系施工队"）。
- **附件/图片**：无（表、文件存储、上传/读取接口、渲染都没有）。
- **服务端搜索**：无（见 2.2）。
- **统计图表/回顾**：只有日报数字，无趋势/周报图。
- **导入导出**：无（换机/迁移只能靠 DB 文件）。
- **命令面板/全局快捷键**：无（CPUI 0.1.4 也无托盘/全局快捷键，需自建）。

### 2.4 平台与契约约束（必须写进方案）

**CPUI 0.1.4 可用能力**（源码：本地 cargo registry 中的 cpui 0.1.4）：

- 拖拽重排：`ui.reorderable(&mut items, |t| t.id)`（`ui/reorderable.rs:117`），返回 `Option<(from, to)>`，支持 Alt+方向键。
- 浮层：`context_menu`（`ui/popup.rs:221`）、`dialog`（`:303`）、`sheet`（`:337`）、`drawer`（`:372`）、`dropdown_menu`（`:195`）。
- 图片：`ui.image(&Bitmap)`（`ui/image.rs:293`），`Bitmap::from_png`（`:92`）/`from_jpeg`（`:121`）/`from_webp`（`:167`）。
- 输入：`ui.date_picker(&mut Date)`（`ui/calendar.rs:248`，**只有日期、无时间选择器**）、`number_input`、`text_input`、`combobox`、`select`、`form`、`rich_text`（`ui/rich_text.rs:164`）、`tree`（`ui/tree.rs:155`，可做子任务）、`table`、`canvas`/`painter`（做图表）。
- 剪贴板与文件拖入：`ui.clipboard_image()`（`ui.rs:724`，返回 PNG 字节）、`ui.dropped_files()`（`ui.rs:829`）、`files_hovering()`。
- 字体：`Text::font(FontKind)`（`ui/text.rs:377`），`FontKind = Ui/Mono/Math/Custom`。
- 模态：`dialog/sheet/drawer` 模态且 scrim 铺满本窗，`Esc` 或点 scrim 关闭。

**CPUI 0.1.4 硬限制**：

- **小悬浮窗里的 Popover/Select 下拉会被窗口边界裁切** → 详情抽屉只能放主窗。
- **模态只封本窗** → 不要期望跨窗模态。
- 0.1.4 无 `hide_window`（要自己轮询失焦）；无托盘 / 原生菜单 / 全局快捷键 → 提醒通知要么 `osascript display notification`，要么用 objc2 绑 `UserNotifications`。

**契约约束**：

- 唯一写入口 = 批次 Op，单事务、先校验后执行、未知 op 整批拒绝（`docs/contract/I1-I8.md:8`，I2）。
- `/v1` 只做加法；fixture 改动必须带 ADR（`docs/contract/I1-I8.md:13`，I7）→ 本方案涉及视图字段与命令表，需新增 ADR（最终落在 ADR-0017）。
- 所有对象带 `ext` JSON；**可查询字段必须建正式列**（`docs/contract/I1-I8.md:14`，I8）→ 描述/排序/附件元数据都要建列，不能全塞 ext。
- 行契约：`id/rev/创建更新/软删/ext`（`docs/contract/I1-I8.md:7`，I1）→ 新表 `attachments` 必须同构。
- Schema 版本号在 `crates/qs-store/src/migrate.rs:9`（当前 5），加列/加表走 0006 迁移并升版本。

---

## 3. 差距与优先级

排序原则：**先修「改不了」，再修「找不到/排不了」，最后修「藏得深」**。判断标准是「用户今天就会撞到」>「竞品都有」>「看起来很酷」。

### 3.1 P0（本轮必须做，缺了产品不成立）

| # | 能力 | GUI 交互 | 后端/契约改动 | 验收 |
|---|---|---|---|---|
| P0-1 | **任务详情抽屉** | 主窗右侧 380–420px 抽屉（`ui.drawer`）；双击行标题或按 `E` 打开；`Esc` 关闭；字段失焦自动保存 | `tasks` 加 `description TEXT` 列（0006 迁移 → `QS_SCHEMA_VERSION=6`）；`TASK_FIELDS` 加 `description`；`TASK_PATCH_FIELDS` 加 `description`；`task.add` schema 加 `description`；views/mutations fixture 加 case；ADR-0017 | `ui-audit` 新场景 OCR 断言「详情/描述」；`cargo test --workspace`；fixture 全绿 |
| P0-2 | **标题行内编辑** | 双击标题（或 `F2`）→ 就地点开输入框；`Enter` 保存、`Esc` 取消、失焦保存 | 无需新接口：`task.update {title}` 已有；补「标题不可为空」校验 | 同上；编辑态下 `Enter` 不触发完成 |
| P0-3 | **日期/优先级/标签编辑** | 详情内：`ui.date_picker` 选日期 + 时间（下拉 09:00/12:00/18:00/自定义，CPUI 无时间选择器）；优先级分段控件；标签 chip 增删 | 无新接口（`task.update` 已支持 `due_at/priority/tags`）；时间拼进 `due_at`（RFC3339） | 编辑后列表行立即变化（本地乐观更新 + rev 校验） |
| P0-4 | **手动排序契约** | 详情/排序模式：列表行可拖（`ui.reorderable`），松手后本地乐观更新并调用重排 | `TASK_FIELDS` 加 `sort`；视图支持 `order=manual`（today/tasks 按 `t.sort` 排）；新增 `task.reorder {ids:[...]}` 批量命令（一事务、一个 mutation、可 undo）；与详情字段同批记录在 ADR-0017 | 拖拽后刷新顺序保持；undo 恢复原序；fixture/契约测试 |

**P0 的用户故事**：「开会记下的待办，标题打错字能直接改；今天要做的事能按我的顺序排；点开能看到完整信息（描述/来源/时间），不用删了重建。」

### 3.2 P1（紧随其后，决定「好不好用」）

| # | 能力 | GUI 交互 | 后端/契约改动 | 说明 |
|---|---|---|---|---|
| P1-1 | 服务端搜索 | `⌘K` 输入时 debounce 250ms 请求服务端 | 视图新增 `filter.title`（contains，加法）或 `q` 参数；全量分页 | 现搜索只覆盖前 100 条（`client.rs:676`），任务一多就搜不到 |
| P1-2 | 快捷键扩展 | `E` 详情、`⌘N` 新建、`⌘F` 聚焦搜索、`Space` 完成/重开（替代 Enter，减少误触）、`1/2/3` 设优先级 | 无 | Enter 完成容易在详情/编辑态误触 |
| P1-3 | 提醒/通知 | 详情里加「提醒时间」；到点 macOS 通知（`osascript -e 'display notification'` 起步，后续换 UserNotifications） | `tasks` 加 `remind_at`；serve 侧定时扫描（或 GUI 2s 轮询 + 本地判断） | 注意：当前 GUI 已有 4 个 2s 轮询线程，优先复用而非新增 |
| P1-4 | 子任务/清单 | 详情抽屉内嵌 checklist（`ui.tree` 或列表），行上显示 3/5 进度 | 二选一：`tasks.parent_id` 自引用（可任意层级，改动大）或新表 `checklist_items`（轻，推荐先做） | 参考 MS To Do 的 steps、Apple 提醒的子任务 |
| P1-5 | 中文自然语言日期 | 新建/快速添加输入「明天下午 6 点」「下周一」「3 天后」自动解析为 `due_at` | 纯客户端 parser（无后端）；失败回退原文 | Todoist/TickTick 的核心体验，成本低收益高 |
| P1-6 | 分组管理 | 侧栏分组区（增删改名、拖任务进组）；新建时选组 | `group.create/update/delete`（新命令，需 ADR 扩命令表）；`groups` 表已有 | 现在「工作/个人」是写死的筛选，用户无法自定义 |

### 3.3 P2（有价值但可延后）

| # | 能力 | 说明 |
|---|---|---|
| P2-1 | 图片/附件 MVP | 详见 4.4；只做「详情抽屉里粘贴/拖入图片」，不做文件管理/云存储 |
| P2-2 | 重复任务 | `tasks.recurrence`（RRULE 子集）+ 完成时生成下一周期；与提醒同批做 |
| P2-3 | 统计/回顾 | 周报/趋势图用 `canvas` 自绘；数据 `summary.stats` 已有一半 |
| P2-4 | 导入导出 | JSON/Markdown 导出 + Todoist/Things CSV 导入；换机与备份刚需，但不阻塞日常 |
| P2-5 | 日历/时间块视图 | 对标 TickTick/Akiflow；与「个人 + Agent」定位契合，但工作量大 |

---

## 4. 专项设计

### 4.1 详情面板（P0-1）

**内容分区**（从上到下）：

1. 头部：checkbox（完成/重开）+ 标题（可编辑）+ 来源 chip（源图标 + `#external_id`，可点开原文 `url`）。
2. 属性区：日期时间（`date_picker` + 时间下拉）、优先级（P0-P3 分段）、分组（下拉）、标签（chips 增删）。
3. 描述：多行文本（`text_input` multiline 或 `rich_text`，先纯文本）；失焦保存，debounce 500ms。
4. 活动/备注：调用 `task.note` 追加的进展记录（P1，需要先暴露 `notes` 字段）。
5. 附件区（P2）：缩略图网格 + 粘贴/拖入区。
6. 元信息（折叠）：`id`、`rev`、`created_at`、`updated_at`、`done_at`、`done_source`；「复制 id / 复制链接」。

**交互语义**：

- 打开：双击行标题 或 选中后按 `E`；再按 `Esc` 关闭。不做「单击行即打开」——会和现有「单击选中 + Enter 完成」冲突。
- 保存：每个字段独立 `task.update`（单字段 patch），失败回滚并 toast；不搞「保存/取消」按钮（表单式保存会丢数据）。
- 状态：抽屉打开时若服务端 rev 变化（轮询/事件），静默刷新未聚焦字段；正在编辑的输入框不覆盖。
- 位置：只做**主窗**抽屉。悬浮窗不做详情（F10 会裁切浮层），右键菜单里「打开详情」跳主窗。

**实现要点**：

- 数据源：打开时用 `GET /v1/views/task/{id}?fields=...`（路由已存在 `crates/qs-serve/src/api.rs:255`，GUI 未用），拿到全字段；列表快照只作兜底。
- 新增字段 `description` 走 0006 迁移（`ALTER TABLE tasks ADD COLUMN description TEXT`），视图/patch/命令三处同步，符合 I8「可查询字段建列」。
- 契约：`contracts/v1/views.json` 加 `task/{id}?fields=description` case；`mutations.json` 加 `task.update {description}` case；ADR-0017 记录字段语义（纯文本、可为空、最长建议 8KB）。

### 4.2 行内编辑 vs 抽屉

**建议：混合，行内只做标题（+ checkbox），其余全部抽屉。**

| 方案 | 优点 | 缺点 | 适用 |
|---|---|---|---|
| 全行内（Things 式） | 快、心流 | 行高只有 ~13px，日期/标签/备注塞不下；与右键菜单、快捷键冲突；误触多 | 标题 |
| 全抽屉/模态（Todoist 式） | 承载量大、可扩展 | 每次改标题多两次点击 | 描述/日期/优先级/标签/附件/历史 |
| 混合（推荐） | 高频轻改行内，重改进抽屉 | 需要清晰的「可编辑区域」视觉提示（hover 出下划线/铅笔） | qs-todo |

**为什么不全行内**：qs-todo 的行已承载 9 种元素（checkbox、来源图标、优先级点、标题、tag、状态 chip、分组、截止、原文链接、垃圾桶），再塞输入框会变成 Todoist 早期那种「一行三四个浮层」的混乱。**为什么不全抽屉**：改个错别字是最高频编辑，抽屉太重。

### 4.3 拖拽排序数据模型（P0-4）

**现状问题（三个都得改）**：

1. `sort` 不在视图字段里 → GUI 读不到当前顺序（`crates/qs-core/src/views.rs:25-54`）。
2. 视图不按 `sort` 排序 → 写了也不生效（`crates/qs-store/src/query.rs:506-519`，today 按 due_at、tasks 按 updated_at）。
3. 只有单条 `task.update {sort}`，拖一次要发 N 个请求、N 个 mutation，无法整体撤销（`crates/qs-store/src/mutation.rs:756`）。

**方案 A（推荐）：批量重排命令**

```
task.reorder { ids: ["id1","id2",...], scope?: "today" }   // ids 为当前可见列表的目标顺序
```

- 服务端：一个事务内校验全部 id 存在 → 按 `index * 100` 写回 `sort` → 每行产生一条 change（`sort` 字段 old/new），一个 mutation id，可 undo。
- 为什么批量而不是 N 次 `task.update`：原子（不会出现一半新一半旧的顺序）、可整体撤销、只有一次 rev 通知；也符合 I2「唯一写入口=批次」。
- 为什么不用「中点法」（只改被拖那一行，取前后 sort 中值）：省请求，但需要处理精度耗尽、并发拖拽冲突、跨视图 scope 不一致；留作后续优化。
- scope 语义：v1 只支持「手动排序」模式下的当前列表（today 或某分组），服务端不推断 scope，客户端传完整可见 id 序列；不在列表中的任务保留原 sort，成为排序的「背景值」（可能交错，接受，因为用户只在手动模式看顺序）。

**方案 B（保底）：** 只暴露 `sort` + 视图 `order=manual`，客户端拖拽后逐条 `task.update {sort}`。实现快，但无原子性/无整体 undo，不推荐长期用。

**视图改动**：

- `TASK_FIELDS` 加 `sort`（加法，I7 允许）。
- `today`/`tasks` 视图支持 `order` 参数：`manual` → `ORDER BY t.sort, t.due_at IS NULL, t.due_at, t.id`；默认保持现状（不影响现有客户端）。
- GUI：拖拽结束 → `ui.reorderable` 给出 `(from,to)` → 本地重排 Vec → 调 `task.reorder` → 用返回 rev 校验/刷新。

**边界**：分组折叠、tag 过滤、搜索态下禁用拖拽（顺序语义不明确）；「超期」与「以后」桶各自独立排序，跨桶拖动先不做。

### 4.4 图片/附件（P2-1）

**竞品的存储模型**（公开资料可确认的部分）：云同步类产品（Todoist、TickTick、MS To Do、飞书）把附件放自家对象存储/云盘随账号同步，用「每文件上限 + 每日/每任务配额」做付费墙；Apple 提醒的图片随提醒走 iCloud；本地优先产品则**不做**（Things 3 只存链接、Google Tasks 无附件）。对 qs-todo 的含义：本地优先 + 无云，附件只能落本地文件系统，所谓「配额」只是防呆上限，不承担商业化职能。

**竞品做法归纳**：Todoist 把附件挂在评论里（免费 5 MB/付费 100 MB）；TickTick 详情里直接插图（免费 1 个/天，Pro 199 个/天）；MS To Do 单任务 25 MB（支持文档口径）；Apple 提醒只有「添加图片」；Google Tasks 与 Things 3 **完全不做**。

**CPUI 已具备（不必等新版）**：

- 取图：`ui.clipboard_image()`（`⌘V` 粘贴截图）→ PNG 字节；`ui.dropped_files()` + `files_hovering()`（拖文件进窗口）。
- 解码/展示：`Bitmap::from_png/from_jpeg/from_webp` + `ui.image(...).size(w,h)`。
- 剪贴板回写：`ClipboardImage::from_bitmap`（"复制图片"）。

**最小可行方案（MVP）**：

1. **Schema**：新表 `attachments`（qs 库，schema v6/v7），遵循 I1：

   ```sql
   CREATE TABLE attachments (
     id TEXT PRIMARY KEY, rev INTEGER NOT NULL,
     task_id TEXT NOT NULL, kind TEXT NOT NULL,        -- image | file
     mime TEXT NOT NULL, bytes INTEGER NOT NULL,
     width INTEGER, height INTEGER, sha256 TEXT NOT NULL,
     path TEXT NOT NULL,                                -- 相对 ~/.qs-todo/attachments
     created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
     deleted_at TEXT, ext TEXT NOT NULL DEFAULT '{}'
   );
   CREATE INDEX attachments_task ON attachments(task_id, deleted_at);
   ```

2. **存储**：文件落 `~/.qs-todo/attachments/<id 前 2 位>/<id>.<ext>`；DB 只存元数据 + 相对路径。（内容寻址去重留到有需求再说，避免引用计数复杂度。）
3. **接口**：
   - `POST /v1/attachments`（JSON：`task_id`/`filename`/`mime`/`data_base64`，≤5 MB）→ 校验魔数与大小 → 写文件 → 内部走批次 `attachment.add`（I2）→ 返回行。
   - `GET /v1/attachments/{id}` → 按 mime 返回字节（本地回环 + token，无静态目录暴露）。
   - 删除：`attachment.remove` op（软删行）；文件保留到 GC（任务恢复能找回）。
4. **GUI**：详情抽屉底部「粘贴 / 拖入图片」区；缩略图 96px 网格；点击开 `dialog` 大图；删除按钮；数量上限建议 10 张/任务。
5. **约束**：只收 `image/png`、`image/jpeg`、`image/webp`；单文件 ≤5 MB；单边 ≤8192px；拒绝 SVG（解码面/安全）。
6. **不做**：文件附件（PDF/zip）、云存储、跨端同步、OCR、图片编辑、多选批量上传。

**风险清单（按严重度）**：

| 风险 | 说明 | 缓解 |
|---|---|---|
| DB/文件不一致 | 写文件成功、批次失败 → 孤儿文件；软删后文件还在 | 先写文件再提交批次，失败即删；孤儿文件由 `qs doctor` 命令清理（尚待实现） |
| 解码内存 | 4000×3000 照片 = RGBA ≈48 MB/张，缩略图列表会爆 | 只解码当前详情页可见图；缩略图服务端生成（需 image crate，重）或客户端缓存+LRU |
| 备份/迁移 | `~/.qs-todo/` 下多一个目录，现有备份逻辑要覆盖 | 备份/导出必须包含 attachments 目录；文档写明 |
| 安全 | 路径穿越、伪造 mime、超大文件 | 路径由 id 生成、魔数校验、硬上限、只读端点按 id |
| 失败即丢内容 | 粘贴大图失败时用户已离开 | 先本地暂存 + 失败重试队列（P2 可后置） |
| 无导出 | 用户无法把图片带走 | 导出 JSON 时附 base64 或打包 zip（与 P2-4 导入导出同批） |

**判断：值得做，但只在完成 P0 详情面板之后做，且只做 MVP。** 理由：图片是「详情里的补充说明」，不是待办软件的核心闭环；在详情面板都不存在时做图片，等于给没有墙的房间装画。若资源紧张，P2-1 可以整体砍掉——对标 Things 3 与 Google Tasks 都证明了不做附件也能成为一流待办工具。

### 4.5 提醒 / 重复 / 子任务的取舍

- **提醒**（P1）比重复任务更值得先做：用户对「到点提醒」的敏感度远高于「自动生成下一次」，且实现只需 `remind_at` + 扫描 + 系统通知。
- **重复任务**（P2）复杂度被低估：要考虑「完成即生成下一次」「跳过本次」「修改只影响未来」，还要处理时区与夏令时；建议先做「日/周/月」三档固定规则。
- **子任务**（P1）先做 checklist 表（扁平、可勾选、显示 3/5），不要一步到位做 `parent_id` 树——嵌套会污染列表视图、拖拽、排序、统计的每一条查询。

---

## 5. 路线图

### 第 1 轮（P0，约 1–1.5 周）：编辑闭环

- 详情抽屉（title/description/due+time/priority/tags/group/来源/元信息）+ `description` 迁移与视图字段。
- 标题行内编辑。
- 排序契约：`sort` 暴露 + `order=manual` + `task.reorder` 批量命令 + 拖拽。
- 交付物：ADR-0017（任务描述 / 详情字段 / 手动排序）；`contracts/v1` fixture 更新；`scripts/ui-audit.sh` 新增「详情抽屉」场景（OCR 断言）。
- 验收：`cargo test --workspace` 全绿；`bash ci/check.sh` 通过；ui-audit 场景截图人工复核；拖拽后刷新顺序不变、undo 可恢复。

### 第 2 轮（P1，约 1–2 周）：找得到、排得顺、提醒得到

- 服务端搜索（`filter.title`）+ 快捷键扩展 + 中文自然语言日期。
- 提醒（`remind_at` + macOS 通知）。
- checklist 子任务（扁平）。
- 分组 CRUD + 侧栏分组区。
- 交付物：ADR-0019（提醒语义）、ADR-0020（checklist 模型）；ui-audit 补「搜索/提醒」场景。

### 第 3 轮（P2，约 1 周）：锦上添花

- 图片 MVP（`attachments` 表 + 上传/读取接口 + 抽屉缩略图 + 粘贴/拖入）。
- 重复任务（日/周/月）。
- 统计/回顾图表（canvas 自绘）+ 导入导出（含附件打包）。
- 交付物：ADR-0021（附件存储与生命周期）、`doctor` 孤儿文件清理。

---

## 6. 风险与未决问题

1. **改动会碰冻结契约**：视图加字段、命令表加 `task.reorder`/`group.*` 都属 I7 加法，但 fixture 必须配 ADR；如果 push 时与其他人 fixture 改动冲突，以 ADR-0002 的批次语义为准重放。
2. **工作树有他人未提交改动**（tags/url/triage/settings），实现 P0 前先确认 rebase 基线，避免改到同一批文件（`client.rs`、`app.rs`、`views.rs` 是高冲突区）。
3. **`ui.reorderable` 与现有行高/点击区冲突**：行只有 ~13px，拖拽手柄建议做成 hover 出现的 6px 竖条，避免误触打开详情。
4. **时间输入**：CPUI 0.1.4 无时间选择器，MVP 用「常用时间下拉 + 自定义 HH:MM 文本」，需校验 24h 格式。
5. **提醒的可靠性**：GUI 轮询 + 系统通知在 GUI 未运行时不会触发；若要「后台也能提醒」，需要 serve 常驻 + 通知能力，范围显著变大。建议 MVP 明确写「GUI 运行时提醒」。
6. **图片与「本地优先」**：文件不进 DB，备份/同步/导出都要额外处理；这是 P2 而不是 P0 的核心理由。
7. **未决**：`task.reorder` 是单命令还是 `task.update` 的 `batch` 形态？建议单命令（语义清晰、易测），若命令表要冻结则退化为批内多条 `task.update`。

---

## 7. 参考链接

**竞品官方/一手**

- Todoist – Task View：https://www.todoist.com/help/todoist/features/use-the-task-view-to-manage-tasks-in-todoist-eDeRDO0C
- Todoist – Pricing（免费/Pro/Business、附件 5/100 MB）：https://www.todoist.com/pricing
- Todoist – Introduction to tasks（快速添加、自然语言、拖拽限制）：https://todoist.com/help/articles/introduction-to-tasks
- Things 3 – 官网与定价（Mac $49.99 / iPhone $9.99 / iPad $19.99）：https://culturedcode.com/things/
- Things 3 – 功能页：https://culturedcode.com/things/features/
- Things 3 – Mail to Things FAQ（附件不被支持）：https://culturedcode.com/things/support/articles/2908262/
- TickTick – Features：https://ticktick.com/features
- TickTick – Pricing（免费 9 清单/99 任务、附件 1/天；Pro $49.99/年、199/天）：https://ticktick.com/upgrade
- Microsoft To Do – 产品页（我的一天/步骤/共享/免费同步）：https://www.microsoft.com/en-us/microsoft-365/microsoft-to-do-list-app
- Microsoft To Do – 附件上线（Windows Central）：https://www.windowscentral.com/microsoft-do-beta-adds-file-attachments-ios-android-and-windows
- Apple 提醒 – 使用手册（子任务/智能列表/图片与 URL 附件）：https://support.apple.com/guide/reminders/welcome/mac
- Google Tasks – Learn about Google Tasks：https://support.google.com/tasks/answer/7675772
- Google Tasks – 与 Todoist 对比（无附件/标签/优先级）：https://2sync.com/blog/todoist-vs-google-tasks
- Google Tasks – 指南（无原生循环任务）：https://ones.cn/blog/knowledge/google-tasks-kanban-board
- 飞书任务 – 在任务中添加附件：https://www.feishu.cn/hc/zh-CN/articles/360049067849
- Sunsama（App Store）：https://apps.apple.com/us/app/sunsama-daily-planner/id1533397486
- Akiflow（Google Play）：https://play.google.com/store/apps/details?id=com.akiflow.akiflow

**本仓库**

- README：`README.md`
- 状态与出口：`docs/STATUS.md`
- 架构与不变量：`docs/contract/I1-I8.md`、`docs/adr/`
- v1 契约：`contracts/v1/commands.json`、`contracts/v1/views.json`、`contracts/v1/mutations.json`、`contracts/v1/ingest.json`
- 命令表：`crates/qs-api/src/commands.rs`
- 视图字段与排序：`crates/qs-core/src/views.rs`、`crates/qs-store/src/query.rs`
- 变更实现（含 note/sort）：`crates/qs-store/src/mutation.rs`
- GUI：`crates/qs-app/src/app.rs`、`crates/qs-app/src/client.rs`、`crates/qs-app/src/settings.rs`
- 服务端路由：`crates/qs-serve/src/api.rs`
- CPUI 0.1.4 事实：CPUI 0.1.4 官方文档与源码（无托盘 / 无 hide_window / 浮层限制）