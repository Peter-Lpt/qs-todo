# ADR-0012 集成配置契约：注册表 + schema + 凭据引用 + 统一测连（I9）

- 状态：已接受（契约一次性定全，具体集成后续逐项接入）
- 日期：2026-12-08
- 对应：I9

## 决策

**先把框架与契约定死，具体集成后续逐个接入**。框架必须让「加一个集成 = 加一份 schema + 一个 adapter，UI 与内核零改动」。

### 注册表（设备库 `local.db.sources`）

`sources` 表既是数据源注册表，也是集成注册表（两者是同一个东西）：

```sql
sources(
  id            TEXT PRIMARY KEY,   -- "example-a" / "example-b" / "script:cron"
  kind          TEXT NOT NULL,      -- adapter 协议族："http-poll" | "cli-poll" | "push"
  enabled       INTEGER NOT NULL DEFAULT 0,
  config_schema TEXT NOT NULL,      -- JSON Schema 子集，UI 用它渲染表单
  config        TEXT NOT NULL,      -- 非敏感配置值（URL、项目、轮询周期…），JSON object
  credential_ref TEXT NULL,         -- 只存引用："keychain:qs-todo/<id>" 或 "file:<path>"
  status        TEXT NOT NULL DEFAULT '{}',  -- JSON: {state:"ok|error|needs_auth|config_error", last_error, last_checked_at, last_success_at}
  created_at, updated_at
)
```

规则：

1. **schema 驱动**：`config_schema` 用 JSON Schema 子集（`type/properties/required/enum/default/description` + 扩展 `"x-secret": true` 标记敏感项）。UI（设置页）只按 schema 渲染，不认识任何具体集成。
2. **凭据只存引用**：敏感值不落库、不进日志、不进响应、不进命令行参数。`credential_ref` 指向 macOS Keychain（默认 `keychain:qs-todo/<id>`，账户内放 JSON）；无 Keychain 时退回 `<data>/creds/<id>.json`（`0600`）。API 读取集成时只回 `has_credential: true/false`。
3. **统一测连**：`POST /v1/sources/{id}/test` → `{ok, latency_ms, error?{code,message}}`；实现复用适配器协议（≤30s、退出码 0/1/2/3 → ok/retryable/config_error/needs_auth），**不产生 items、不写 changes**。v1 的 `push` 类 source 只校验配置并返回 `ok`（无远端可测）。
4. **启停**：`POST /v1/sources/{id}/enable|disable` 写设备库（不产 changes/事件）；调度器只轮询 `enabled=1` 的源。
5. **设备态**：sources 在 `local.db`（ADR-0005）；item 的 `source` 字段只是字符串键，不跨库外键。因此源配置变更不产生 `changes`/事件；UI 靠同进程读取或视图刷新（ADR-0003 已移除 source.* 事件）。
6. **框架期交付边界**：注册表读写 + schema 校验 + 凭据引用存取 + test-connection 桩 + `sources` 视图；scheduler 与具体 adapter 是后续增量。

## 理由

- 用户明确约束：集成必须界面可配置，不能写死；如果框架期把配置塞进代码，以后做设置页必然重构内核。
- 凭据是最高风险面：只存引用 + 统一测连，能把「泄露/落盘/写日志」风险收敛到一个模块。
- schema 驱动让「加集成」变成数据变更；适配器是外部进程（语言自由、崩溃隔离），内核只认 canonical item。

## 不变量（测试可断言）

- N1 新增一个集成只需插入 schema + adapter 目录，`qs-core/qs-store/qs-api` 代码零改动（测试：插入假集成 schema，`GET /v1/views/sources` 能列出它）。
- N2 数据库任何表/列不出现明文凭据；日志与所有响应不含 `x-secret` 字段值（测试：注入假密码后 grep 全库/日志）。
- N3 `test-connection` 不写 changes、不写 items（前后库指纹一致）；失败返回结构化错误码而非裸错误。
- N4 禁用源后调度器不运行它（v2 断言）；v1 断言 enabled 位可读写。
- N5 `config_schema` 与 `config` 不符 → 保存时 400 `invalid_config`（details 给字段）。
- N6 集成注册表在设备库：重装/换机后配置不随领域库同步（设计如此）。

## 影响与代价

- 框架期的多余工作：要先把 schema 子集与凭据模块写好（没有具体集成可自测，只能靠假集成 fixture）。
- JSON Schema 子集要自己实现校验/渲染约束（不引重库；只支持 type/required/enum/default/description/x-secret）。
- 凭据存 Keychain 需要 macOS API（`security` 命令或 security-framework crate）；当前实现落 `<data>/creds/<id>.json`（`0600`），Keychain 引用是保留的升级路径。

## 备选（否决）

- 每个集成写死在代码里 + 配置文件：违反用户约束，以后设置页要重构 —— 否决。
- 凭据直接存 DB 加密列：加密密钥又存哪？备份/同步会带出 —— 否决。
- 注册表放领域库：凭据引用与设备配置会随同步传播 —— 否决。