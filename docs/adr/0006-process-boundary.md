# ADR-0006 进程边界：唯一持库进程 + 本地 API，客户端不直连库（I6）

- 状态：已接受
- 日期：2026-12-08
- 对应：I6

## 决策

1. **`qs-serve` 是唯一持库/写库进程**（headless，无 UI）：打开 `qs.db` + `local.db`，跑迁移，监听 `127.0.0.1:8787`（端口来自设备设置，可配）。启动/停止协议见 ADR-0009。
2. **所有客户端只走本地 HTTP**：`qs` CLI、GUI、脚本、adapter、agent、MCP 一律 `Authorization: Bearer <token>` 调 `/v1/*`；**任何客户端都不打开数据库**，没有 `--no-server` 直连读的例外（I6「无例外」）。
3. **接口面**：`/v1/health` 免 token（只返回 `{ok:true}`）；其余全部需要 token；scope 为 `read | write | admin`。
4. **鉴权材料**：token 为 32 字节随机 hex，存 macOS Keychain（service `qs-todo`，account `api-token`）；Keychain 不可用时退回 `<data>/token`（`0600`）。测试/CI 用 `QS_TOKEN` 环境变量注入。token 不入库、不入日志、不出现在任何响应里（只回 `has_token: true`）。
5. **crate 边界**：只有 `qs-store` 持有 rusqlite；`qs-core` 不碰 IO/UI/网络；`qs-api` 只做协议（router/鉴权/序列化/渲染器）；只有 `qs-app` 可引 `cpui`。`qs-serve` 是装配可执行文件（`qs-api` + `qs-store`），不含 UI。
6. **客户端发现服务**：读 `<data>/serve.json`（`0600`，含 pid/port/version/started_at，不含 token）→ `GET /v1/health` 500ms 超时 → 不通则按 ADR-0009 拉起 serve；仍失败 → CLI 退出码 `7`（后端未启动），GUI 显示显式断线态。

> 实现现状：`serve.json` 与 flock 尚未实现。当前客户端以 `QS_SERVER`（默认 `http://127.0.0.1:8787`）+
> `/v1/health` 判断可用性；GUI 未检测到 serve 时拉起同目录二进制，CLI 连不上直接退出码 `7`。

## 理由

- 鉴权、幂等、changes、事件只有一套实现，才能保证 CLI 与 GUI 看到同一份状态、同一 rev。
- 进程边界：UI 进程不适合当数据宿主（CPUI 无托盘、无 hide_window，GUI 崩溃/关闭不应让数据服务消失）。
- 客户端直连库会绕过 mutation/changes，是最容易悄悄破坏撤销与同步地基的路径。

## 不变量（测试可断言）

- I6-1 任何非 `qs-serve` 进程打开 `qs.db` 写连接必须失败（flock）；测试用第二个进程探测。
- I6-2 API 只绑定 `127.0.0.1`；从非回环地址连接被拒绝。
- I6-3 除 `/v1/health` 外，无 token / 错 token → 401；scope 不足 → 403；错误体带 `code`。
- I6-4 客户端代码不出现 `rusqlite` / SQL 字符串（CI grep 断言：`qs-cli`、`qs-app` 无 SQL）。
- I6-5 日志与响应中不出现 token/cookie/password 明文（测试用假 token 扫日志）。

## 影响与代价

- 每次 CLI 调用多一次 HTTP 往返（本机 <5ms，可接受）；CLI 必须处理「serve 未启动」的拉起与失败提示。
- 多一个可执行文件（`qs-serve`）；打包/安装/自启都要管两个二进制（v1 手动/CLI 拉起，v1.1 再评估 launchd）。
- 对测试更友好：契约测试直接起 `qs-serve` + 临时数据目录。

## 备选（否决）

- GUI 进程内嵌 API（原 v1.0 方案）：GUI 崩溃 = 数据服务消失；无托盘时无法常驻 —— 否决。
- 常驻 launchd daemon：v1 引入系统安装物与权限问题，收益不足 —— 暂缓（ADR-0009 留升级路径）。
- CLI 只读直连库：破坏单一写路径与鉴权 —— 否决。