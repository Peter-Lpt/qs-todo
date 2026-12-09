# ADR-0009 进程生命周期：headless `qs-serve` 持库、CLI 自动拉起、GUI 纯客户端

- 状态：已接受
- 日期：2026-12-08
- 对应：进程生命周期（补充决策①）

## 决策

### 角色与二进制

| 二进制 | 角色 | 依赖 |
|---|---|---|
| `qs-serve` | 唯一持库进程；headless；跑迁移、监听 `127.0.0.1:<port>`、跑 sweeper/调度；无 UI | `qs-api` + `qs-store` |
| `qs` | CLI 客户端；只走 HTTP；`qs serve` 子命令负责发现/拉起 `qs-serve` | 无 DB 依赖 |
| `qs-todo`（v1.1） | GUI 客户端（CPUI）；只走 HTTP + SSE；可显示断线态 | `cpui` + HTTP 客户端 |

`qs-serve` 独立成 crate（`crates/qs-serve`）：UI 进程不能当数据宿主（0.1.4 无托盘/无 hide_window，GUI 关闭不应停数据服务）。

### 启动协议（`qs-serve`）

1. 解析数据目录：`QS_DATA_DIR` > 默认 `~/Library/Application Support/qs-todo/`；不存在则 `mkdir 0700`。
2. 取独占锁：`flock(<data>/.serve.lock, LOCK_EX|LOCK_NB)`。
   - 拿不到锁：说明已有 serve（或正在启动）→ 读 `serve.json` 做健康检查；健康则退出码 0（已在运行），不健康则等 ≤3s 重试，仍未就绪退出码 1 并提示。
3. 打开 `qs.db`/`local.db`（`0600`，WAL），跑两库 migration（各自 `user_version`）。
4. 启动组件（顺序固定）：Store → Runtime（sweeper/事件投递）→ API（axum）→ 绑定端口。
   - 端口占用 → 退出码 1，提示端口被占；**不自动换端口**（避免客户端找不到）。
5. 绑定成功后写 `serve.json`（`0600`）：`{pid, port, api_version, started_at, data_dir}`（**不含 token**）。
6. 就绪后 `/v1/health` 才返回 `ok`（含 pid/version/uptime/db 状态）；之前一律不可用。
7. 收到 SIGTERM/SIGINT：停止接受新请求 → 等在途请求（≤2s）→ 停 sweeper → `PRAGMA wal_checkpoint(TRUNCATE)` → 关库 → 删除 `serve.json`（pid 匹配时）→ 释放 flock → 退出 0。
8. 崩溃恢复：进程死掉后 flock 由内核释放；残留 `serve.json` 失效，下次启动以健康检查为准。`kill -9` 下数据靠 WAL 恢复。
9. 重启补扫：启动时把本机（`device_id`）仍 `running` 且心跳早于 5min（或无心跳行）的 execution 迁移为 `lost`（ADR-0013，幂等可重入）。

### 客户端发现与拉起（`qs` CLI）

1. 读 `serve.json` → `GET /v1/health`（500ms 超时）→ 通即用。
2. 不通：detached 拉起 `qs-serve`（`setsid`/`nohup`，stdio 重定向到 `<data>/serve.log`，日志轮转 5MB×3），轮询 health 最多 5s（50ms 间隔）。
3. 仍不通：退出码 `7`（后端未启动），stderr 给出 `serve.log` 路径与排查命令 `qs doctor`。
4. 并发 CLI 同时拉起：靠 serve 侧 flock + 健康检查收敛；后到者要么连上，要么拿到「已在启动」退出并以退避重试一次。
5. `qs serve stop`：读 `serve.json` → 校验 pid 存活 → SIGTERM → 等 ≤3s；`qs serve status` 打印 pid/port/uptime/db。

### GUI（v1.1）

- 与 CLI 同一套发现逻辑；连不上显示**显式断线态**（不假装旧数据新鲜），每 2s 重试（CPUI 只能轮询 `window_focused()`/定时器，无 blur 事件可依赖）。
- 关闭 GUI **不**停 serve；GUI 不提供「退出服务」入口（无托盘可承载），需要时用 `qs serve stop`。
- v1.1 不注册 launchd；开机自启在 v2 评估（留升级路径，不是契约）。

## 理由

- 数据可用性与 UI 生命周期解耦：GUI 崩溃/关闭 → 数据服务仍在，CLI/agent 继续工作；serve 崩溃 → 重启补扫，数据不丢。
- 无托盘环境下，「常驻」必须是不可见的 headless 进程；GUI 作为宿主等于把数据服务绑在一个会被人随手关掉的窗口上。
- flock + 健康检查 + `serve.json` 三者组合，能同时处理「并发拉起」「残留状态」「端口占用」三类现实问题。

## 不变量（测试可断言）

- L1 同一数据目录最多一个 `qs-serve`（并发启动 5 个，只有 1 个成为 serve，其余退出码 0 或 1 且不写库）。
- L2 客户端从不打开数据库文件（打开即测试失败）；serve 之外的进程无法拿到写连接。
- L3 残留 `serve.json` 不被直接信任：health 不通就当不存在。
- L4 SIGTERM 后 WAL 已 checkpoint、`serve.json` 已删、flock 已释放；再次启动 200ms 内 ready。
- L5 kill -9 后重启：数据完整（无半批次），running executions 按心跳补扫为 lost。
- L6 全程 token 不出现在 `serve.json`、日志、进程命令行参数中（用 `ps` 断言）。

## 影响与代价

- 多一个二进制、多一套发现/拉起逻辑；安装脚本要同时装 `qs` 与 `qs-serve`。
- CLI 首次调用可能多等 ≤5s（拉起 serve）；后续 <5ms。
- 无托盘意味着 serve 用户不可见；`qs serve status/stop` 与 `qs doctor` 是唯一入口（文档必须写清）。

## 备选（否决）

- GUI 内嵌 API（原 v1.0）：GUI 一关数据服务就没了，且无托盘无法常驻 —— 否决。
- launchd 常驻 daemon：v1 引入系统安装物/权限/卸载问题，收益不足 —— 留到 v2 评估。
- 每进程直连库：违反 I6，幂等/changes 会多套 —— 否决。

## 实现现状（与上面协议书的差异）

- **已实现**：headless `qs-serve` 持库；`QS_ADDR` / `QS_DATA_DIR` 覆盖监听地址与数据目录；GUI 未检测到
  serve 时拉起同目录的 `qs-serve`，连不上显示显式断线态并每 2s 重试；CLI 连不上退出码 `7`；serve 启动补扫 lost。
- **未实现**：`flock` 独占锁、`serve.json` 发现文件、SIGTERM 优雅停机、CLI 的 detached 拉起。
  这些是保留的升级路径，不是现有行为；当前「唯一持库进程」靠「只有 `qs-serve` 打开数据库」的约定保证。