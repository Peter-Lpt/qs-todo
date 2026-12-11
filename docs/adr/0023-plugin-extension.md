# ADR-0023 第三方插件注册、发现与隔离

状态：已接受（2026-12-11）

## 决策

- **注册方式 = 目录扫描**：`<data_dir>/plugins/<id>/plugin.json`（也接受 `manifest.json`），
  启动时加载（`Catalog::load_plugins_dir`）。不提供运行时注册（避免半可信代码进进程）。
- **校验**：`api_version` 必须 = 1；`id` 命名空间化且不得占用内置 id；`transport=command`；
  `program` 必须是 schema 里 `x-locator` 键；禁止 manifest 写绝对路径/凭据；`limits` 有上下界。
  坏插件只记录 `PluginLoadError`（路径 + 原因），不阻断其他源与启动。
- **隔离**：独立进程；stdin 一行 JSON（`{api_version,plugin_id,capability,config,credentials,cursor,limit,deadline_ms}`），
  stdout 一行 JSON；stderr 只进日志（截断 4KiB）；退出码 0/2/3/其它 → 成功/配置错/需登录/可重试；
  超时 kill 整个进程组（`setsid`）；环境白名单（PATH/HOME/LANG/LC_ALL/TMPDIR/TZ + manifest `env_allow`）；
  凭据只走 stdin，不进命令行/环境变量；stdout 有大小上限。
- **capability**：v1 只允许 `poll`、`test`；未知 capability 拒绝。
- **GUI 发现**：`/v1/integrations` 的模板来自 Catalog（内置+外部），字段 `builtin/machine_fields/source_fields`
  让 GUI 自动渲染表单；新插件无需改 GUI。
- **版本不兼容**：`api_version` 不匹配直接跳过并报错；`requires.qs` 当前只记录不解析（未来半兼容提示）；
  插件自身 `version` 只展示。manifest 字段新增必须可选（有默认值）。

## 后果

- 第三方加 kind：放目录 + 写 manifest/脚本即可，不改核心代码；示例见 `crates/qs-integrations/tests/plugin_demo.rs`。
- 风险：command 插件拥有用户权限；靠机器层显式安装 + manifest 校验 + 进程隔离兜底，不做沙箱承诺。
