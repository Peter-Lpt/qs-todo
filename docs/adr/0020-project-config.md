# ADR-0020 项目级配置：`config/qs.config.json` + 集成通用配置

- 状态：已接受
- 日期：2026-12-10
- 对应：ADR-0012（集成配置契约）、ADR-0016（集成适配层）、ADR-0005（双库边界）

## 背景

跑起来要用的配置分散在三处：环境变量（地址/令牌/脚本路径）、`local.db`（集成源与其
`config`）、`creds/<id>.json`（凭据）。换项目、换机器就要重配一遍，而且「脚本路径 / 解释器 /
超时」这类**所有源共享**的取值，被复制进了每个源的 `config`：

```json
{ "limit": 50, "python": "python3", "script": "/…/aws.py", "timeout_ms": 30000 }
```

同一台机器改 python 路径要逐个源改；换项目则要猜上一份配置藏在哪个库里。用户要求：
把通用部分抽成可通用的配置，所有用到的配置集中到当前项目，git 忽略但要有对应示例，并能按它优化。

## 决策

### 1. 一份项目配置，跟着仓库走

- 路径：`<cwd>/config/qs.config.json`（或 `<exe>/../../config/qs.config.json`）；
  `QS_CONFIG` 显式指定优先。版本字段 `qs.config.v1`。
- 真实文件 **不进 git**（`.gitignore` 已有 `/config/qs.config.json`）；仓库只提交
  `config/qs.config.example.json`（`qs-core::config::example()` 同源，含 `_` 注释键）。
- 文件不存在 → 全回落环境变量/库默认值（不报错）；JSON 坏或类型错 → `invalid_config`，不静默吞错。

### 2. 配置文件是入口，`local.db` 是运行期真相

- 启动时：读文件 → `upsert` 进设备库（`poll_interval_seconds` / `integrations.common` / 每个
  `sources[]`，含凭据 → `creds/<id>.json`）；单个源写失败只警告，不让 serve 起不来。
- 运行期：GUI/CLI 改动（新建源、改配置、改通用配置）成功后把库现状**回写**文件
  （`compose`：源里残留的通用键上提到 `integrations.common`）。文件因此始终是「当前项目所有
  用到的配置」的完整快照。
- 只增不删：文件里删掉一个源不会连带删库（防止手滑清空）；删源走 GUI/API。
- 纯接收源（`push` / 自定义 `script`）没有内置模板，用空 schema 落库——否则文件覆盖不了「所有用到的源」。

### 3. 集成通用配置（`x-common`）

- 新增 schema 扩展标记 `"x-common": true`：`timeout_ms` / `python` / `script`(按 kind 映射) /
  `cli` / `resolve_script` 等「所有源共享」的字段。
- 通用键 → adapter 字段的映射表在 `qs-integrations::config::common_merge_keys(kind)`：
  `pif → pif_script`、`zentao_bugs → zentao_bugs_script`、`wps → wps_cli / wps_resolve_script`，
  其余 kind 只共享 `timeout_ms`。
- **优先级：源自己的 `config` 里显式非空值 > `integrations.common` > schema `default`**；
  空白字符串视为未配置（避免 GUI 空输入框把默认值顶掉）。
- 存储：`local.db.serve_settings.integration_common`（TEXT JSON，迁移
  `0004_serve_settings_common.sql`）；API：`GET /v1/settings` 回 `integration_common`，
  `PATCH /v1/settings {"integration_common": {…}}` 按键合并、`null` 删除键；
  `GET /v1/integrations` 顶部多回 `common_schema` / `common_defaults`。
- 适配器只吃**合并后**的一份完整 config（`poller` 在调 adapter 前 `merge_common`），
  adapter 与内核无需知道「哪些键是通用的」。

### 4. 界面

- 设置页「集成设置」卡片内新增「通用配置」两列表单：字段由 `common_schema` 驱动渲染，
  一次「保存通用配置」PATCH；空值发 `null`（回落默认值），整数解析失败就地报错。
- 单个源的编辑/新建表单**不渲染** `x-common` 字段，顶部一行提示「脚本 / 解释器 / 超时在
  『集成通用配置』里统一设置」。
- 老库的 schema 没有 `x-common` 标记：serve 启动时按内置模板 `refresh_schemas` 刷新声明（不动值）。

## 理由

- 「集中到项目」才让配置可版本化、可 code review、可复制给同事；凭据留在文件里但被 gitignore，
  与现有 `creds/*.json` 的 0600 口径一致（写文件时同样 0600）。
- 通用键上提后，换解释器/脚本只改一处；优先级「源显式 > 通用 > 默认」保留了单源例外能力，
  不做成强绑定，避免某源需要特殊超时时又得回退到代码。
- 回写让文件不会腐烂：它是快照而不是手写清单；用户手改也能被下一次启动吸收。

## 不变量（测试可断言）

- N1 `config/qs.config.json` 在 git ignore，`config/qs.config.example.json` 可解析且不含真实凭据。
- N2 启动 apply 后：`serve_settings.integration_common` 等于文件 `integrations.common`；
  每个源 `config` 里的通用键被上提、不在源 `config` 里重复出现。
- N3 `merge_common`：源显式非空值胜出；空白字符串视为未配置；默认值兜底。
- N4 `PATCH /v1/settings` 的 `integration_common`：标量覆盖、`null` 删键、非对象 400。
- N5 serve 崩溃/重启后配置不丢（文件 + local.db 双份，先 apply 后 persist）。
- N6 `QS_DATA_DIR` 被显式指定（测试/截图隔离）时**不**读写项目配置，避免把假数据写回仓库。

## 影响与代价

- 多一层「文件 ↔ 库」同步：写库成功后要回写，失败只能 eprintln（配置是辅助，不能阻断业务）。
- 文件里会含明文凭据（本机文件、0600、gitignore）；介意的话可继续只用 `creds/*.json`，文件里留空。
- `integrations/*/schema.json` 与 adapter 同源约束不变：加 `x-common` 标记后契约测试要求两边同步更新。

## 备选（否决）

- 只加一个「通用的集成配置」表、不落项目文件：仍然绑死在设备库，换项目/换机拿不走 —— 否决。
- 用 TOML/YAML：Rust 侧已全程 `serde_json`，再加一种格式没有收益 —— 否决。
- 通用值做成全局常量：丢失单源例外，且用户明确要「可配置」—— 否决。
