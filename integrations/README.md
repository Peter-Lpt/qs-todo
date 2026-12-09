# 集成适配层（integrations）

本目录放**集成契约文档**：每个渠道一份 `schema.json`（配置页据此渲染表单）+ 一份 README
（端点、字段映射、限制）。实现代码在独立 crate [`crates/qs-integrations`](../crates/qs-integrations)。

设计决策见 [ADR-0016](../docs/adr/0016-integrations-framework.md)；上游契约见
[ADR-0011 ingest](../docs/adr/0011-ingest-dedupe-cursor.md) 与
[ADR-0012 集成配置](../docs/adr/0012-integration-config.md)。

## 目录

| 渠道 | 方向 | 状态 | 说明 |
|---|---|---|---|
| [`gitlab/`](gitlab/README.md) | pull（REST v4） | 可用 | issue 列表 → canonical item；公开文档可核实 |
| [`zentao/`](zentao/README.md) | pull（REST v1） | 可用（按执行） | execution 下任务 → canonical item；公开文档可核实 |
| [`zentao_bugs/`](zentao_bugs/README.md) | pull（本机 CLI 桥接） | 可用 | 调用本机禅道脚本拉「我的 Bug」；复用本机登录态，无新增密钥 |
| [`pif/`](pif/README.md) | pull（本机 CLI 桥接） | 可用（当前 0 条） | 调用本机 AWS 助手脚本拉 PIF；复用本机登录态，无新增密钥 |
| [`wps/`](wps/README.md) | pull（本机 CLI 桥接） | 待真实链接 | 本机 WPS CLI 读多维表格按列名成待办；映射已用假数据验证 |

## 数据流

```
sources.config（非敏感） + credential_ref 解析出的凭据（仅内存）
        │
        ▼
adapter.poll(config, credential, cursor) ──► PollBatch{items, next_cursor, dropped, note}
        │                                        （canonical item，ADR-0011）
        ▼
POST /v1/ingest ──► 去重 (source, external_id) / 水位 / stale 判定 / changes
```

适配层职责边界：

- **负责**：拼请求、解析响应、映射 canonical item、解释并推进 cursor、把失败归类；
- **不负责**：去重、写库、水位落库、调度（内核）；不读配置文件（配置与凭据都由调用方注入），
  只有外部命令路径允许环境变量兜底（见下）。

### 本机 CLI 桥接渠道

`zentao_bugs`/`pif`/`wps` 不是 HTTP 集成，而是**阻塞执行本机已登录的 CLI**：

```
adapter.poll ──► adapters/bridge（std::process::Command + 超时/kill）
             ──► 本机 CLI（外部命令，路径走配置或 QS_* 环境变量）──► 本机登录态（不新增密钥）
             ──► JSON → canonical item
```

- 超时用 `try_wait` 轮询实现，不引入新依赖；超时 `retryable`、非零退出按 stderr
  登录关键字分 `needs_auth`/`config_error`、非法 JSON 为 `config_error`；
- 每轮返回当前完整列表（CLI 没有增量参数），cursor 仍输出以便后台定时轮询续跑，
  去重由内核 `(source, external_id)` 负责。

**外部命令路径解析顺序**：配置项（界面填的） > 环境变量 > 明确报配置错。

| 渠道 | 配置项 | 环境变量 |
|---|---|---|
| `zentao_bugs` | `script` | `QS_ZENTAO_BUGS_SCRIPT` |
| `pif` | `script` | `QS_PIF_SCRIPT` |
| `wps` | `cli` / `resolve_script` | `QS_WPS_CLI` / `QS_WPS_RESOLVE_SCRIPT` |

路径支持 `~` 展开；仓库根 `.env.example` 列出了运行期可覆盖的环境变量（不含任何真实路径/凭据）。

## schema 子集（与 ADR-0012 一致）

支持 `type`（string/integer/number/boolean）、`properties`、`required`、`enum`、
`default`、`description`，以及扩展 `"x-secret": true`：

- `x-secret` 字段**只能**通过凭据注入，出现在 `config` 里会被拒绝（ADR-0012 规则 2）；
- `required` 里的 `x-secret` 字段跳过存在性校验——凭据缺失由测连返回 `needs_auth` 兜底；
- 每个 `integrations/<kind>/schema.json` 必须与代码 `config_schema()` 完全一致，
  `cargo test -p qs-integrations` 里的契约测试会钉死（防止配置页与校验漂移）。

## 失败态（ADR-0011 退出码 / ADR-0012 状态）

| 适配层失败态 | `sources.status.state` | 退出码 | 内核行为 | 典型来源 |
|---|---|---|---|---|
| `retryable` | `error` | 1 | 指数退避重试 | 超时、连不上、429、5xx、响应不是 JSON |
| `config_error` | `config_error` | 2 | 停轮询，等用户改配置 | 缺必填、类型不符、未知字段、404（地址/项目错） |
| `needs_auth` | `needs_auth` | 3 | 停轮询，提示重新授权 | 401/403、`errcode: 401`、CLI 报登录过期 |
| `not_implemented` | `not_implemented` | 2 | 不轮询，界面说明原因 | 保留给无公开接口的渠道（PIF/WPS 已改 CLI 桥接） |

`test_connection` 不产生 items、不写 DB；`poll` 的失败直接返回上述四态之一。

## cursor 语义

`PageCursor` 是对内核不透明的 JSON 串：`{v, watermark, page, sweep_max}`。

- 逐页拉取时 `page` 前进，**整轮 sweep 结束才把 `watermark` 推到本轮见过的最大源时间**；
- 中途崩溃/失败只会重拉，不会漏数据（内核按 `(source, external_id)` 去重兜底）；
- 水位单调不回退；解析失败的条目「宁重不丢」；
- `poll` 必须输出 `next_cursor`（ADR-0011），首轮从 `None` 开始。

## 新增一个渠道（4 步）

1. `crates/qs-integrations/src/adapters/<kind>.rs`：实现 `Adapter`（`kind`/`config_schema`/
   `test_connection`/`poll`），字段来源写官方文档 URL；
2. `adapters/mod.rs` 加模块、`adapter.rs` 的 `builtin_adapters()` 加一行；
3. `integrations/<kind>/schema.json` + `integrations/<kind>/README.md`；
4. 本地 mock server 集成测试（不访问外网）——成功、401、超时、坏条目、cursor 分页。

## 测试

```bash
cargo test -p qs-integrations                    # 单元 + 集成（本地 mock，无外网）
cargo clippy -p qs-integrations --all-targets -q -- -D warnings
```

mock server 在 `crates/qs-integrations/tests/common/mod.rs`（手写 `TcpListener`，
真实 HTTP 1.1 字节，200/401/404/429/500/超时都可脚本化）。