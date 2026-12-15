# ADR-0016 集成适配层：独立 crate + transport 抽象 + cursor 自管

- 状态：已接受（I9 的实现）
- 日期：2026-12-08
- 对应：ADR-0011（ingest 去重/水位/cursor）、ADR-0012（集成配置与测连）

## 背景

ADR-0012 把「集成 = schema + adapter」定为框架契约，但最初只到注册表与测连桩。
要让渠道真正接上（GitLab、禅道）并给 PIF/WPS 一个诚实结论，需要决定：

1. adapter 代码放哪（内核 crate 还是新 crate）；
2. adapter 与内核、数据库的边界；
3. 网络测试怎么做（约束：不访问真实外网、不用真实凭据）；
4. 不可核实的渠道怎么落（PIF/WPS 只有私有前端接口）；
5. cursor 归谁管（内核 ORM 还是 adapter）。

## 决策

### 1. 独立 crate `crates/qs-integrations`

- 只依赖 workspace 已有库：`reqwest`（blocking + rustls）、`serde`、`serde_json`、`thiserror`、
  `time`；**不依赖** `qs-core`/`qs-store`/`qs-api`/`cpui`，也不碰 `rusqlite`。
- 本 crate 不认识数据库；配置（`config`）与凭据（`Credentials`）都由调用方以内存形式注入；
  `poll` 只返回 canonical item 批次（ADR-0011 的 `qs.item.v1` 形状）。本机 CLI 桥接渠道（`wps.sheet` 等）：
  外部命令路径允许「配置值 → 环境变量」回落（`QS_WPS_CLI` / `QS_WPS_RESOLVE_SCRIPT` / `QS_ZENTAO_BUGS_SCRIPT`），
  两者都缺时报配置错，仓库不含任何本机路径；`aws.pif` 默认用编译期内嵌的项目精简脚本
  （`integrations/aws.pif/pif.py`），仅在调试/测试时用 `aws_pif_script` / `QS_PIF_SCRIPT` 覆盖。
- 理由：适配层是**最不稳定的一层**（上游 API 会变、新增渠道频繁），放独立 crate 才能让
  「加渠道」不触发内核重编译/重测；同时 `ci/check-deps.sh` 的分层规则（core 无网络库、
  rusqlite 只在 store、cpui 只在 app）天然不允许把 reqwest 塞进内核。

### 2. `Transport` trait 是唯一出网点

- adapter 只依赖 `Transport::get(HttpRequest, timeout)`；生产用 `ReqwestTransport`，
  测试用手写 `TcpListener` mock（`tests/common/mod.rs`）注入。
- 超时逐请求传入（来自 `timeout_ms` 配置，夹到 [100ms, 30s]），代理策略集中在 `HttpConfig`
  （测试 `no_proxy: true`，避免系统代理劫持 localhost）。
- 理由：网络失败分类（超时/连接/其它 → 可重试）与凭据脱敏只在一个地方做；
  adapter 不因测试而改代码路径。

### 3. schema 校验在适配层复刻一份

`qs-store::sources` 的 schema 子集校验是私有的，且适配层不能依赖 store，因此
`src/schema.rs` 复刻同语义校验（`type/properties/required/enum/default/description/x-secret`）。

- 代价：两处实现可能漂移。缓解：`integrations/<kind>/schema.json` 与代码 `config_schema()`
  由契约测试断言相等；`cargo test -p qs-integrations` 覆盖「未知字段/类型/enum/secret 进 config」。
- 后续若要消除重复，应把 schema 子集抽到 `qs-core`（纯逻辑、无 IO），届时两处引用同一实现。

### 4. 失败态四分类 + 退出码对齐 ADR-0011

`FailureKind`：`Retryable`(→`error`,1) / `Config`(→`config_error`,2) / `NeedsAuth`(→`needs_auth`,3) /
`NotImplemented`(→`not_implemented`,2)。映射规则：

| 上游现象 | 失败态 | 理由 |
|---|---|---|
| 超时/连接失败/429/5xx/体不是 JSON | Retryable | 瞬时问题，退避重试有效 |
| 400/404/字段缺失/类型错 | Config | 改配置或地址才能恢复 |
| 401/403/`errcode:401` | NeedsAuth | 需用户重新授权，重试无意义 |
| push-only 渠道 | NotImplemented | 没有可调用的接口，不伪装成功 |

### 5. cursor 由 adapter 自己解释

`PageCursor` JSON：`{v, watermark, page, sweep_max}`，对内核不透明（ADR-0011）。

- **逐页不提交水位**：sweep 内只累积 `sweep_max`；整轮结束才 `watermark = max(watermark, sweep_max)`。
- 崩溃/失败只重拉（内核按 `(source, external_id)` 去重，重复是 update 而不是新增），
  换来「永不回退水位、不漏数据」。
- GitLab 有 `updated_after` 服务端过滤；禅道 API v1 没有，只能客户端按 `lastEditedDate`
  过滤（`>= watermark` 保留，宁重不丢）。

### 6. PIF/WPS/禅道我的 Bug = 本机 CLI 桥接，不做伪造 HTTP

- 这些渠道只有私有前端接口（actionsoft action / cookie 登录态），无公开文档与版本承诺，
  直接模拟 HTTP 等于「编造 API」。结论：不内置 HTTP adapter，改为**本机 CLI 桥接** pull——
  `pif` / `wps` / `zentao_bugs` 分别调用本机已登录的取数脚本（路径经配置项或环境变量指定），
  复用本机登录态、不新增密钥；桥接脚本路径经配置项或环境变量指定，仓库不含本机路径。
- 桥接适配器只负责「执行命令 + 解析 JSON + 映射 canonical item」；超时与退出码分类和 HTTP adapter 一致
  （`retryable` / `config_error` / `needs_auth`）。
- 升级条件：拿到有文档、可申请凭据的开放 API 才改为 HTTP pull 实现。

### 7. 字段映射「只映射能核实的」；不可靠字段降级到 `ext`

- GitLab：`due_date` 只有日期 → 不进 `due_at`（canonical 时间必须可解析），留 `ext.due_date`；
  `weight` 是 Premium 数值 → 不映射 `priority`（GitLab 无优先级概念）。
- 禅道：`deadline` 只有日期（还可能 `0000-00-00`）→ 不进 `due_at`，留 `ext.deadline`；
  任务页 URL 模板未文档化 → `url` 为空，不拼。
- 每条 adapter 文件头写字段来源 URL；ADR/README 列出未核实项，不静默假设。

## 后果

- 内核接入面很小：`SourceSession::poll(cursor)` → `PollBatch`；Lead 只需在
  `sources::test_connection`/ingest 调度里调 `adapter_for(kind)` 与 `poll`，无需知道任何渠道细节。
- 新增渠道是加法：`adapters/<kind>.rs` + `builtin_adapters()` 一行 + `integrations/<kind>/{schema.json,README.md}`
  + mock 测试；契约测试保证 schema 与代码同源。
- 已知重复：schema 校验两份（见 3）；风险受契约测试约束。
- 依赖面：`reqwest` 已在 workspace（v1 的设备/服务端本来就要用），本 crate 未新增任何第三方依赖；
  `time`/`serde`/`thiserror` 也是既有依赖。

## 验证

```bash
cargo test -p qs-integrations                                   # 单元 + mock 集成 + 契约
cargo clippy -p qs-integrations --all-targets -q -- -D warnings
cargo fmt -p qs-integrations --check
bash ci/check-deps.sh
```

测试策略：**本地 mock HTTP server**（`std::net::TcpListener` 手写，真实字节），覆盖
200/401/403/404/429/500/超时/非 JSON/坏条目/分页/cursor 推进/客户端增量过滤；不访问外网、
不需要真实凭据。

## 未核实项 / 风险

1. 禅道 `lastEditedDate`：出现在 715 的官方响应示例、但未入字段表 → 代码「存在才用」，
   缺失退回 `openedDate`；若上游某版本不返回该字段，增量会退化为全量重拉（去重兜底，不丢）。
2. 禅道分页参数 `limit` 是否被某些版本截断到服务端默认值：代码优先信任响应回显的
   `page`/`limit`/`total`，缺失才按满页兜底。
3. GitLab 限流（429/`Retry-After`）：只映射为可重试，未解析 `Retry-After` 头（调度器 v2 再加）。
4. 时区展示：adapter 一律 UTC 毫秒；本地展示（Asia/Shanghai）属展示层，不在本层。

## 被否决的方案

- **adapter 写进 qs-serve/qs-store**：会把 reqwest 带进非适配层、且触发内核重编译；
  `check-deps.sh` 的分层规则也不允许。
- **用 tokio 异步**：适配层是低频轮询，blocking 足够；避免把异步运行时扩散到 CLI/内核。
- **PIF/WPS 用私有接口硬抓**：依赖登录态 cookie、无文档、会随前端改版失效且可能触发风控，
  属于「编造/猜测 API」，明确排除。
- **cursor 由内核按页码管理**：内核不知道各渠道的增量语义（GitLab `updated_after` vs 禅道客户端过滤），
  必然泄漏渠道细节进内核；违背 ADR-0011「cursor 对内核不透明」。
