# 图片/附件 MVP：技术评估（P2-1）

> 只读调研（代码 + CPUI 0.1.4 源码 + 已有调研文档），不含实现。结论先行，证据在 §3。

## 0. 结论

1. **做，但只做「详情抽屉里的粘贴/拖入图片」MVP**：PNG-only、本地文件 + 元数据表、单任务 ≤10 张、单文件 ≤5MB；不做文件附件、云同步、SVG、OCR、服务端图片处理。
2. **PNG 零新增依赖**；JPEG/WebP 需要给 cpui 开 `jpeg`/`webp` feature 并新增 `zune-jpeg`/`image-webp` 两个依赖（当前 Cargo.lock 里没有）→ MVP 先不做，等有人真的贴 JPEG 再加。
3. **悬浮窗不做图片**：200×48 承载不了，且会给常驻进程增加解码内存。
4. 工作量：后端+契约 ≈1 人日、serve ≈0.5、GUI ≈1、审计/文档 ≈0.5；**排在 P0 编辑闭环之后**（图片是「详情里的补充说明」，不是闭环）。

## 1. 竞品存法对比（摘自 `2026-12-09-todo-apps-gap-analysis.md` §4.4）

| 产品 | 存储 | 限额/入口 | 对 qs-todo 的含义 |
|---|---|---|---|
| Todoist | 自家对象存储，挂评论 | 免费 5MB / Pro 100MB | 云产品用配额做付费墙 |
| TickTick | 云存储，详情内插图 | 免费 1 个/天，Pro 199 个/天 | 「详情里直接插图」是常规做法 |
| MS To Do | 云存储 | 单任务 25MB | 图片/文件都可 |
| Apple 提醒 | iCloud | 只有「添加图片」 | 入口越简单越好 |
| 飞书任务 | 云盘 | 单任务 500 个 | 协作场景刚需 |
| Things 3 | — | 只存链接，明确忽略附件 | 本地优先可以不做附件 |
| Google Tasks | — | 无附件 | 功能最少仍是大产品 |

**结论**：qs-todo 本地优先、无云同步，附件只能落本地文件系统；「配额」只是防呆，不承担商业化职能。

## 2. qs-todo 最小方案

### 2.1 数据模型（migration `0007_attachments.sql`，遵循 I1 行契约）

```sql
CREATE TABLE attachments (
  id TEXT PRIMARY KEY NOT NULL,
  rev INTEGER NOT NULL DEFAULT 1,
  task_id TEXT NOT NULL,
  kind TEXT NOT NULL,             -- image（MVP 只有这一种）
  mime TEXT NOT NULL,             -- image/png
  bytes INTEGER NOT NULL,
  width INTEGER NULL, height INTEGER NULL,
  sha256 TEXT NOT NULL,
  path TEXT NOT NULL,             -- 相对 ~/.qs-todo/attachments
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  deleted_at TEXT NULL,
  ext TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_attachments_task ON attachments(task_id, deleted_at);
```

写入走现有 op 机制（`crates/qs-store/src/mutation.rs` 的 op 解析 `match` 与 `apply_op`）：新增 `attachment.add` / `attachment.remove`，再同步 `crates/qs-api/src/commands.rs`（注册表）与 `contracts/v1/commands.json`（fixture 双向一致）。列表建议走视图机制（`contracts/v1/views.json` 新增 `attachments` 视图，fields 显式列全），不要为它单开 REST 列表端点。

**去重**：MVP 不做内容寻址/引用计数；可选「同任务内相同 sha256 直接复用已有行」（不需要 refcount，删一个任务不会误删另一个的图）。跨任务去重留到有需求再说。

### 2.2 文件落盘

- 目录：`~/.qs-todo/attachments/<id 前 2 位>/<id>.png`；DB 只存相对路径（`path`），迁移数据目录时不失效。
- 写入顺序（serve 是唯一写进程）：临时文件写入 → fsync → rename → 提交 op；op 失败删文件，避免「DB 有行、文件没有」。
- 校验：魔数 `89 50 4E 47`（PNG）+ 扩展名/mime 一致；单文件 ≤5MB、单边 ≤8192px、单任务 ≤10 张、总量软上限 512MB（超限只 toast，不驱逐）。
- 删除：`attachment.remove` 软删行，**文件保留**（任务 restore/undo 可找回）；GC 由 `qs doctor`（尚待实现）顺带清理 `deleted_at` 超 7 天的行与孤儿文件。
- 备份：`~/.qs-todo/` 下多一个 `attachments/`，`qs backup` / 恢复（尚待实现）必须覆盖它，否则导出即丢图。

### 2.3 端点形状：base64 JSON vs multipart vs raw bytes

现状证据：qs-serve 全部 handler 是 `Json<Value>`（`crates/qs-serve/src/api.rs`，如 1561 行 mutate）；axum 0.8.9，**Json/Bytes 默认 body 上限 2MB**（`axum-core-0.5.6/src/ext_traits/request.rs:319` `DEFAULT_LIMIT: usize = 2_097_152`）→ 5MB 图片三种方案都必须放宽 `DefaultBodyLimit`。

| 方案 | 依赖 | 体积/内存 | 取舍 |
|---|---|---|---|
| multipart | axum `multipart` feature + multer | 原始字节 | 对外部客户端/curl 友好；本项目客户端只有自家 GUI，收益低 |
| base64 JSON | 零新增 | +33%（5MB→6.7MB） | 与现有 JSON/契约风格一致，可复用 op 校验与 fixture |
| raw bytes + metadata 放 query/header | 零新增 | 最省 | 最省内存，但不进 `commands.json` 契约，审计面另做 |

**建议 MVP 用 base64 JSON**：`POST /v1/attachments`，body `{task_id, filename, mime, data_base64}`，该路由 `DefaultBodyLimit::max(8MB)`；返回附件行。代价是内存里同时有 base64 串 + 解码后字节（峰值 ~2×6.7MB），对 5MB 上限可接受；若压测发现问题再切 raw bytes。

- 读取：`GET /v1/attachments/{id}` → 按 mime 返回字节（回环 + token；不暴露静态目录，按 id 查表拼路径，防穿越）。
- 列表：`GET /v1/views/attachments?filter.task_id=...`（走视图契约）。
- 缩略图：**服务端不生成**（要引 `image` crate，重）；客户端用 `ui.image().size(96,96)` 缩放，PNG 解码一次后缓存。

## 3. CPUI 0.1.4 证据（签名 + 源码行号）

源码根：本地 cargo registry 中的 cpui 0.1.4。

- `Bitmap::from_png(bytes: &[u8]) -> Result<Bitmap, ImageError>` — `src/ui/image.rs:92`；内部 `cpui_render::png::decode(bytes, 64 * 1024 * 1024)`（`:228-230`）→ **压缩字节硬上限 64MB**（远高于我们的 5MB）。**无 feature 门禁**。
- `Bitmap::from_jpeg(bytes: &[u8]) -> Result<Bitmap, ImageError>` — `:121`，`#[cfg(feature = "jpeg")]`；`from_webp` — `:167`，需 `webp` feature。解码后 RGBA 上限 256MB（`:73`、`:104`、`:133`、`:170-180`）。
- `Bitmap::from_rgba(width: u32, height: u32, rgba: impl Into<Arc<[u8]>>) -> Option<Bitmap>` — `:57`；`size() -> (u32, u32)` — `:206`。
- **工作区没开解码 feature**：根 `Cargo.toml:21` 是 `cpui = "0.1.4"`，cpui `Cargo.toml` 的 `default = []`（`:46`），`jpeg`/`webp` 是可选 feature（`:53`/`:55`）；Cargo.lock 无 `zune-jpeg`/`image-webp`。要支持 JPEG/WebP 得同时改依赖 feature 并新增 2 个 crate。
- `Ui::image(&Bitmap) -> Element<Image>` — `src/ui/image.rs:293`；`.size(w, h)` `:335`、`.w` `:352`、`.h` `:369`、`.alt` `:317`。渲染语义（`image.rs:12-14` 注释）：**每张 Bitmap 每帧重新绘制一次**，缩小显示时按目标尺寸平均一次并缓存；所以 Bitmap 必须跨帧缓存，且解码后 RGBA 常驻内存 ≈ `w*h*4` 字节。
- `Ui::clipboard_image() -> Option<ClipboardImage>` — `src/ui.rs:724-730`；无本地缓存时回落到 `platform::clipboard_image()`（`src/platform/apple/clipboard.rs:64`：NSPasteboard + TIFF→PNG，Obj-C + `autoreleasepool`）→ **只能在按键事件里读，绝不能每帧调用**。`ClipboardImage::size()` `src/clipboard.rs:47`、`png() -> &[u8]` `:62`、`into_png()` `:78`、`from_png` `:98`、`from_bitmap` `:120`；`Ui::copy_image` `src/ui.rs:667`。
- `Ui::dropped_files() -> &[std::path::PathBuf]` — `src/ui.rs:829`；`files_hovering() -> bool` — `:844`；`Input.dropped` 每帧 `end_frame()` 清空（`src/input.rs:887-898`，`self.dropped.clear()` 在 `:897`）→ **只在 drop 那一帧取，下一帧就没了，必须当场处理或立刻拷走**。
- 大图预览：`Ui::dialog(key)`（`src/ui/popup.rs:303`）、`open_dialog`/`close_dialog`（`:245`/`:263`）；详情抽屉可用现成 `sheet(key)`（`:337`）。
- 提示：`Ui::toast`（`src/ui/toast.rs:155`）。

## 4. GUI 可行性与 CPU 代价边界

- **粘贴**：抽屉打开时监听 `Cmd+V`（cpui 快捷键事件）→ `clipboard_image()` → `into_png()` → base64 上传。截图是 PNG，零转码；超 5MB 直接 toast 拒绝。
- **拖入**：整窗 `dropped_files()`，只在 drop 帧处理（见上），按扩展名 + 魔数过滤；`files_hovering()` 时画虚线投放区。
- **缩略图**：96px 网格，`ui.image(&bmp).size(96,96)`；**每张只解码一次**并缓存 `id → Bitmap`，LRU 上限 8~12 张。4000×3000 照片解码后 ≈48MB，10 张就 480MB → 绝不能一次解码全部：只解码当前可见/刚上传的，大图预览关闭即释放。
- **全屏预览**：`ui.dialog` + 单独解码的原图（1 张），关闭释放；不进主列表缓存。
- **性能预算**：5MB PNG 解码约 20~60ms、本地回环上传约 50ms（现有 client 是阻塞 reqwest）；抽屉打开首帧解码 1 张可接受，多个缩略图应增量解码（先占位再补图）。悬浮窗不加图片。
- **内存守门**：全局 Bitmap 缓存总量上限（如 128MB），超出按 LRU 淘汰；解码失败（损坏图/伪造 mime）只 toast 不 panic。

## 5. 结论与工作量拆分

- **做 PNG-only MVP**，附加在详情抽屉底部「图片」区（缩略图 + 粘贴/拖入 + 删除），大图用 `ui.dialog`。
- 后端/契约（qs-store + qs-core + qs-api + contracts）：migration、op、views、fixture ≈ 1 天。
- serve：`POST /v1/attachments`、`GET /v1/attachments/{id}`、落盘/清理、body limit ≈ 0.5 天。
- GUI：client 方法、抽屉图片区、Bitmap LRU、粘贴/拖入、预览、删除 ≈ 1 天。
- 审计/文档：ui-audit 场景（粘贴/列表/预览）、STATUS/README、备份目录说明 ≈ 0.5 天。
- **不做**：文件附件（PDF/zip）、SVG、OCR、图片编辑、云同步、服务端缩略图、跨任务内容寻址去重。
- **待决**：是否为 JPEG/WebP 开 cpui feature（+2 依赖）；MVP 不开，等真实需求。

依据：`docs/research/2026-12-09-todo-apps-gap-analysis.md`（§4.4、§4.5）、`crates/qs-serve/src/api.rs`、`crates/qs-store/src/mutation.rs`、`crates/qs-api/src/commands.rs`、`contracts/v1/{commands,views}.json`、`docs/STATUS.md`（备份与 doctor 待办）、CPUI 0.1.4 源码（行号见 §3）。