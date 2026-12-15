# qs-todo

本地优先、单机的待办系统：数据只存在本机 SQLite，所有写入都是可审计、可幂等、可撤销的批次，
人类与 agent 共用同一套 HTTP / CLI 写入口。内核用 Rust（edition 2024，MSRV 1.89），
桌面端用 [CPUI](https://crates.io/crates/cpui) 0.3（immediate-mode / CPU 渲染）。

## 核心特性

- **本地优先**：无云、无账号；领域库 `qs.db` + 设备库 `local.db` 两份 SQLite，目录由 `QS_DATA_DIR` 指定。
- **写入即批次**：唯一写入口 `POST /v1/mutations`，整批原子、先校验后执行；幂等 id 重放返回首次结果，undo 是新的补偿批次。
- **可审计**：每行带 `rev`，字段级 `changes` 单向派生事件（SSE / webhook 订阅），不存在第二份真相。
- **查询即投影**：`view + filters + fields` 一份投影，`json` / `md` / `text` 三种格式的字段集合完全相等。
- **任务模型**：今日 / 待办 / 收件箱 / 执行；标签、分组、优先级、截止、来源链接、描述、手动排序。
- **触发链**：分诊（triage）→ 触发器（条件→计划，支持 dry-run / 冷却）→ 派发（dispatch）→ hook 回调 → 日志按 trace 串联。
- **执行 / 会话**：任务↔会话 N:M，claim / beat / detach；心跳只写设备库，5 分钟无心跳判 `lost`；**完成只由显式 done 触发**。
- **agent 可操作**：`agent/` 一处放齐 skill、Claude Code hooks、DSH 包装器；hook 300ms fail-open，会话结束只 detach。
- **数据源**：类型 = 插件，内置与第三方同一契约、同 kind 可多实例。内置 6 个插件：
  禅道「我的 Bug」（内置 Rust 登录/翻页，不依赖个人目录脚本）、禅道任务、GitLab issue、GitHub issue
  走 REST；PIF / WPS 走本机命令桥接（路径属机器层，仓库不含本机路径）。声明式 schema 驱动表单与校验；
  第三方可用可执行协议插件（stdin/stdout JSON）放到 `<data_dir>/plugins/`，不改核心代码。
  外部关闭 → 本地按 `reconcile_mode` / `reconcile_guard` 对账完成，本地手改默认不被覆盖。
- **桌面端**：CPUI 主窗（今日 / 执行 / 消息 / 回顾 / 回收站 + 数据源 / 设置）+ 可缩放悬浮窗 + 非模态详情抽屉 + 桶内拖拽排序；
  回顾页顶部给统计看板（完成/新增/待办/超期、新增与完成趋势、完成来源分布），下方按天查看/搜索历史完成记录；
  消息页保留待分诊与已分诊历史及来源，数据源独立成页管理凭据与拉取。

## 架构

```text
CLI (qs) ─┐
GUI (qs-app) ─┼─ HTTP + SSE ─► qs-serve（唯一持库 / 写进程）─► qs-store ─► SQLite
agent / 脚本 ─┘                    │                              qs.db + local.db
                                   └─ 轮询 qs-integrations 插件（REST：禅道/GitLab/GitHub；本机命令：PIF/WPS）
```

| crate | 职责 |
|---|---|
| `qs-core` | 纯逻辑内核：行契约、Op / 事件 / 视图注册表、错误码、UUIDv7 与时间口径；不碰 IO、网络、UI |
| `qs-store` | 唯一持有 `rusqlite` 的层：双库、迁移、批次事务、视图查询与投影 |
| `qs-api` | 协议层：响应包、错误信封、命令与渲染器注册（无业务写逻辑） |
| `qs-serve` | 常驻进程：唯一持库 / 写进程，对 `127.0.0.1` 提供 HTTP API + SSE + 集成轮询 |
| `qs-cli` | `qs` 命令行：全部走 HTTP，不直接连库 |
| `qs-app` | CPUI GUI：主窗 + 悬浮窗，只当 API 客户端（含 macOS Dock / 菜单栏集成，其他平台为 no-op） |
| `qs-integrations` | 数据源插件层：`Adapter` / `Plugin` / `Transport` + 内置插件；不依赖内核、不碰数据库 |

`contracts/v1/` 是冻结的 API fixture（契约测试直接读取）；`ci/` 是门禁脚本；`agent/` 是 agent 接入层；
`integrations/` 是各插件的 `schema.json` / manifest 与接入说明（见 [`integrations/README.md`](integrations/README.md)）。

## 快速开始

前置：Rust 1.89+（edition 2024）。依赖只从 crates.io 获取，无系统级依赖；
`qs-store` 使用 `rusqlite` 的 `bundled` 特性，不要求系统安装 SQLite。GUI 需要桌面环境。

```bash
cargo build --workspace          # 编译全部 crate
cargo test --workspace           # 单测 + 契约测试（含真实临时库与 mock HTTP）
bash ci/check.sh                 # 完整门禁：fmt + clippy -D warnings + test + 依赖边界

cargo run -p qs-serve            # 启动常驻服务（默认 127.0.0.1:8787）
cargo run -p qs-cli -- --help    # CLI 子命令来自服务端注册表（需 serve 在线）
cargo run -p qs-cli -- health    # 探活
cargo run -p qs-cli -- task list # 列任务
cargo run -p qs-app              # 打开 GUI（未检测到 serve 时会拉起同目录的 qs-serve）
```

常用环境变量：

| 变量 | 作用 | 默认 |
|---|---|---|
| `QS_DATA_DIR` | 数据目录（`qs.db` / `local.db`） | `$HOME/.qs-todo` |
| `QS_ADDR` | `qs-serve` 监听地址 | `127.0.0.1:8787` |
| `QS_TOKEN` | API Bearer token；未设置时不鉴权（仅限本机开发） | 无 |
| `QS_SERVER` | CLI / GUI 连接的服务地址 | `http://127.0.0.1:8787` |
| `QS_POLL_INTERVAL_S` | 集成轮询间隔的**首次**初值；之后以界面设置为准 | 不轮询 |
| `QS_CONFIG` | 项目配置文件路径（默认 `<cwd>/config/qs.config.json`，见 [ADR-0020](docs/adr/0020-project-config.md)） | 自动查找 |

完整清单与说明见 [`.env.example`](.env.example)（程序不自动加载 `.env`，需自行 export）。

常见配置集中在项目里的 [`config/qs.config.json`](config/qs.config.example.json)（真实文件已 gitignore：
地址/令牌/数据目录、通用配置、每个源的项目级配置）。复制
`config/qs.config.example.json` 为 `config/qs.config.json` 即可；serve 启动时按它 upsert 本机库，
界面里改完会回写这份文件。**凭据与本机路径不进项目文件**：由 serve 存 `<data_dir>/machine.json`（0600）
与 `<data_dir>/creds/`，界面上填或 `PATCH /v1/machine/{id}`。设计见
[ADR-0020](docs/adr/0020-project-config.md)、[ADR-0022](docs/adr/0022-config-layers.md)。

GUI 也支持无窗口离屏渲染（不弹窗，写一张 PNG），便于在 CI / 后台检查界面：

```bash
QS_SERVER=http://127.0.0.1:8787 QS_UI_HEADLESS=/tmp/qs-today.png cargo run -p qs-app
bash scripts/ui-audit.sh          # 多场景截图 + OCR 断言（产物在 target/ui-audit/）
```

## 文档索引

| 文档 | 内容 |
|---|---|
| [`docs/contract/I1-I8.md`](docs/contract/I1-I8.md) | 不可逆决策 I1–I11：行契约、批次、事件、投影、双库、进程边界、版本、ext、集成、执行会话、agent 接入 |
| [`docs/adr/`](docs/adr/README.md) | 29 份 ADR：每个决策的背景、备选与否决理由、可测试的不变量 |
| [`contracts/README.md`](contracts/README.md) | fixture 格式约定；`contracts/v1/` 是并行开发的唯一接口真相 |
| [`docs/STATUS.md`](docs/STATUS.md) | 项目状态：已具备的能力、如何验证、下一步与已知限制 |
| [`agent/README.md`](agent/README.md) | agent 接入的安装、卸载与调试 |

## 开发约定

- **契约先行**：`contracts/v1/*.json` 与 ADR 先于实现；`/v1` 只做加法，破坏性变更升 `/v2` 并新写 ADR。
- **内核干净**：`qs-core` 不依赖任何 `qs-*` 上层、SQLite、HTTP、GUI（`ci/check-deps.sh` 强制）。
- **唯一写入口**：业务代码不写裸 SQL；所有写入经批次 Op，`qs-store` 是唯一持有 `rusqlite` 的 crate。
- **不猜接口**：跨模块以 `contracts/v1/` 与 ADR 为准；改契约 = 改 fixture + ADR + 兼容旧 fixture。
- **门禁全绿**：提交前必须通过 `bash ci/check.sh`；测试要覆盖正常 / 边界 / 错误路径。

## License

[MIT](LICENSE)。
