//! 插件模型（ADR-0021）：manifest 是内置插件与第三方插件的唯一契约面。
//!
//! 约束（写死在这里，manifest 校验时强制）：
//! - id 命名空间化：`<产品>.<视图>`，如 `zentao.mybugs`；禁止 `builtin`/`system` 段。
//! - manifest 内不得出现凭据或绝对路径；可执行插件用 `program` 指向**机器层 locator 键名**，
//!   由内核把 locators 合并进 effective config 后再交给插件。
//! - 状态映射 `status_map` 是数据（精确字符串匹配），不写死在 adapter 代码里；
//!   未命中统一归 `other`（对账时按「未知」处理，不猜）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::Adapter;
use crate::command_plugin;
use crate::config::{Config, Credentials};
use crate::error::{AdapterError, FailureKind, TestOutcome};
use crate::item::{CanonicalItem, PollBatch};
use crate::schema;
use crate::ts::now_ts;

/// plugin manifest 协议版本：不匹配直接拒绝加载。
pub const API_VERSION: u32 = 1;
/// 默认单页条数。
pub const DEFAULT_LIMIT: usize = 50;
/// 内核单批上限。
pub const MAX_LIMIT: usize = 500;
/// command 插件默认超时（毫秒）。
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 30_000;
/// command 插件最小超时（毫秒）。
pub const MIN_TIMEOUT_MS: u64 = 100;
/// command 插件最大超时（毫秒）。
pub const MAX_TIMEOUT_MS: u64 = 300_000;
/// 默认 stdout 上限（字节）。
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 1024 * 1024;
/// v1 允许的 capability。
pub const CAPABILITIES: [&str; 2] = ["poll", "test"];
/// canonical 外部状态集合：封闭枚举，扩枚举要写 ADR。
pub const EXTERNAL_STATES: [&str; 4] = ["open", "closed", "cancelled", "other"];

/// 机器层 locator（逻辑键 → 本机绝对路径/命令）。
pub type Locators = BTreeMap<String, String>;

/// 旧 kind → 插件 id 的兼容映射（只做输入归一，输出永远用新 id）。
pub const LEGACY_IDS: [(&str, &str); 6] = [
    ("gitlab", "gitlab.issues"),
    ("github", "github.issues"),
    ("zentao", "zentao.tasks"),
    ("zentao_bugs", "zentao.mybugs"),
    ("pif", "aws.pif"),
    ("wps", "wps.sheet"),
];

/// 把旧 kind 归一成插件 id（新 id 原样返回）。
pub fn normalize_id(raw: &str) -> &str {
    for (legacy, id) in LEGACY_IDS {
        if raw == legacy {
            return id;
        }
    }
    raw
}

/// 插件可执行部分。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Transport {
    /// 编译进本体的 adapter。
    Builtin {
        /// adapter 实现名（仅排错用，不参与路由）。
        adapter: String,
    },
    /// 外部可执行插件：program 是机器层 locator 键名。
    Command {
        /// 机器层 locator 键名（不是路径）。
        program: String,
        /// 参数模板；支持 `{plugin_dir}` token。
        #[serde(default)]
        args: Vec<String>,
        /// 额外允许透传的环境变量名（默认只给 PATH/HOME/LANG/LC_ALL/TMPDIR/TZ）。
        #[serde(default)]
        env_allow: Vec<String>,
        /// 超时（毫秒），缺省用 limits.timeout_ms。
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
}

impl Transport {
    /// manifest 校验用的可读名字。
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Builtin { .. } => "builtin",
            Self::Command { .. } => "command",
        }
    }
}

/// manifest 声明的机器层依赖。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Requires {
    /// 最低 qs-todo 版本（semver 约束，v1 只记录不解析）。
    #[serde(default)]
    pub qs: Option<String>,
    /// 必须由机器层提供的 x-locator 键。
    #[serde(default)]
    pub locator: Vec<String>,
}

/// 轮询参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollSpec {
    /// 单页条数。
    #[serde(default = "default_limit")]
    pub default_limit: usize,
}

impl Default for PollSpec {
    fn default() -> Self {
        Self {
            default_limit: DEFAULT_LIMIT,
        }
    }
}

fn default_limit() -> usize {
    DEFAULT_LIMIT
}

/// 资源上限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// 命令/请求超时（毫秒）。
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    /// 单批条数上限。
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    /// 外部插件 stdout 上限（字节）。
    #[serde(default = "default_max_stdout")]
    pub max_stdout_bytes: usize,
}

fn default_timeout() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_MS
}

fn default_max_items() -> usize {
    MAX_LIMIT
}

fn default_max_stdout() -> usize {
    DEFAULT_MAX_STDOUT_BYTES
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            max_items: MAX_LIMIT,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        }
    }
}

/// 数据源插件 manifest（协议 v1）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// 协议版本，必须等于 [`API_VERSION`]。
    pub api_version: u32,
    /// 命名空间 id。
    pub id: String,
    /// 插件自身版本（semver 字符串，v1 只展示不解析）。
    #[serde(default = "plugin_version")]
    pub version: String,
    /// 展示名。
    pub name: String,
    /// 一句话描述。
    #[serde(default)]
    pub description: Option<String>,
    /// 能力：`poll` / `test`。
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// 依赖声明。
    #[serde(default)]
    pub requires: Requires,
    /// 配置 schema（JSON Schema 子集；x-secret 声明凭据，x-locator 声明机器层键）。
    pub config_schema: Value,
    /// 执行方式。
    pub transport: Transport,
    /// 外部状态 → canonical 状态（精确匹配，未命中归 other）。
    #[serde(default)]
    pub status_map: BTreeMap<String, String>,
    /// 轮询参数。
    #[serde(default)]
    pub poll: PollSpec,
    /// 资源上限。
    #[serde(default)]
    pub limits: Limits,
    /// 插件自有扩展位。
    #[serde(default = "empty_object")]
    pub ext: Value,
}

fn plugin_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

fn empty_object() -> Value {
    json!({})
}

impl Manifest {
    /// 内置插件骨架：capabilities 固定 poll+test。
    pub fn builtin(id: &str, name: &str, adapter: &str, config_schema: Value) -> Self {
        Self {
            api_version: API_VERSION,
            id: id.to_owned(),
            version: plugin_version(),
            name: name.to_owned(),
            description: None,
            capabilities: CAPABILITIES.iter().map(|s| (*s).to_owned()).collect(),
            requires: Requires::default(),
            config_schema,
            transport: Transport::Builtin {
                adapter: adapter.to_owned(),
            },
            status_map: BTreeMap::new(),
            poll: PollSpec::default(),
            limits: Limits::default(),
            ext: json!({}),
        }
    }

    /// 补描述。
    pub fn with_description(mut self, description: &str) -> Self {
        self.description = Some(description.to_owned());
        self
    }

    /// 补状态映射（编译期常量表）。
    pub fn with_status_map(mut self, pairs: &[(&str, &str)]) -> Self {
        for (from, to) in pairs {
            self.status_map.insert((*from).to_owned(), (*to).to_owned());
        }
        self
    }

    /// 补机器层 locator 声明。
    pub fn with_locators(mut self, keys: &[&str]) -> Self {
        self.requires.locator = keys.iter().map(|key| (*key).to_owned()).collect();
        self
    }

    /// 补默认单页条数。
    pub fn with_default_limit(mut self, limit: usize) -> Self {
        self.poll.default_limit = limit.clamp(1, MAX_LIMIT);
        self
    }

    /// 校验 manifest 自身（不联网、不读配置）。
    pub fn validate(&self) -> Result<(), String> {
        if self.api_version != API_VERSION {
            return Err(format!(
                "插件 {} 的 api_version={} 不受支持（需要 {API_VERSION}）",
                self.id, self.api_version
            ));
        }
        validate_id(&self.id)?;
        if self.version.trim().is_empty() {
            return Err(format!("插件 {} 缺少 version", self.id));
        }
        if self.name.trim().is_empty() {
            return Err(format!("插件 {} 缺少 name", self.id));
        }
        for capability in &self.capabilities {
            if !CAPABILITIES.contains(&capability.as_str()) {
                return Err(format!(
                    "插件 {} 声明了不支持的能力 {capability}（v1 只允许 poll/test）",
                    self.id
                ));
            }
        }
        schema::validate_schema(&self.config_schema)
            .map_err(|error| format!("插件 {} 的 config_schema 不合法：{error}", self.id))?;
        let locator_fields = schema::locator_fields(&self.config_schema);
        let mut expected: Vec<&str> = locator_fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        let mut declared: Vec<&str> = self.requires.locator.iter().map(String::as_str).collect();
        // 两个来源的遍历顺序不同（schema 按 Map 顺序），比较前排序成集合语义。
        expected.sort_unstable();
        declared.sort_unstable();
        if expected != declared {
            return Err(format!(
                "插件 {} 的 requires.locator {:?} 必须与 schema 里的 x-locator 字段 {:?} 完全一致",
                self.id, declared, expected
            ));
        }
        for state in self.status_map.values() {
            if !EXTERNAL_STATES.contains(&state.as_str()) {
                return Err(format!(
                    "插件 {} 的 status_map 目标状态 {state} 不在 {:?} 内",
                    self.id, EXTERNAL_STATES
                ));
            }
        }
        match &self.transport {
            Transport::Builtin { adapter } => {
                if adapter.trim().is_empty() {
                    return Err(format!("插件 {} 的 builtin.adapter 为空", self.id));
                }
            }
            Transport::Command {
                program,
                args,
                env_allow,
                timeout_ms,
            } => {
                if program.trim().is_empty() {
                    return Err(format!("插件 {} 的 command.program 为空", self.id));
                }
                validate_locator_key(program).map_err(|error| {
                    format!(
                        "插件 {} 的 command.program 必须是 locator 键名：{error}",
                        self.id
                    )
                })?;
                if !self.requires.locator.iter().any(|key| key == program) {
                    return Err(format!(
                        "插件 {} 的 command.program={program} 未在 requires.locator 里声明",
                        self.id
                    ));
                }
                for arg in args {
                    ensure_no_absolute_path(arg).map_err(|error| {
                        format!("插件 {} 的 args 含非法项 {arg:?}：{error}", self.id)
                    })?;
                }
                for name in env_allow {
                    if !is_env_name(name) {
                        return Err(format!("插件 {} 的 env_allow 含非法变量名 {name}", self.id));
                    }
                }
                if let Some(ms) = timeout_ms
                    && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(ms)
                {
                    return Err(format!(
                        "插件 {} 的 timeout_ms={ms} 越界（{MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS}）",
                        self.id
                    ));
                }
            }
        }
        if self.poll.default_limit == 0 || self.poll.default_limit > MAX_LIMIT {
            return Err(format!(
                "插件 {} 的 poll.default_limit={} 越界（1..={MAX_LIMIT}）",
                self.id, self.poll.default_limit
            ));
        }
        if self.limits.max_stdout_bytes == 0 {
            return Err(format!(
                "插件 {} 的 limits.max_stdout_bytes 不能为 0",
                self.id
            ));
        }
        if !self.ext.is_object() {
            return Err(format!("插件 {} 的 ext 必须是 object", self.id));
        }
        Ok(())
    }

    /// 单页条数（已夹取）。
    pub fn poll_limit(&self) -> usize {
        self.poll.default_limit.clamp(1, MAX_LIMIT)
    }

    /// command 插件超时。
    pub fn command_timeout(&self) -> Duration {
        let ms = match &self.transport {
            Transport::Command { timeout_ms, .. } => timeout_ms.unwrap_or(self.limits.timeout_ms),
            _ => self.limits.timeout_ms,
        };
        Duration::from_millis(ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
    }

    /// 源侧状态 → canonical 状态（封闭枚举，未命中归 other）。
    pub fn external_state(&self, external_status: Option<&str>) -> &'static str {
        let mapped = external_status
            .and_then(|status| self.status_map.get(status))
            .map(String::as_str);
        match mapped {
            Some("open") => "open",
            Some("closed") => "closed",
            Some("cancelled") => "cancelled",
            _ => "other",
        }
    }
}

/// 一个已加载的插件：manifest + 可执行实现。
pub struct Plugin {
    /// 插件描述。
    pub manifest: Manifest,
    /// 外部插件目录（内置为 None）。
    pub dir: Option<PathBuf>,
    native: Option<Arc<dyn Adapter>>,
}

impl std::fmt::Debug for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plugin")
            .field("id", &self.manifest.id)
            .field("builtin", &self.native.is_some())
            .finish()
    }
}

impl Plugin {
    /// 内置插件（adapter 提供 manifest）。
    pub fn builtin(adapter: Arc<dyn Adapter>) -> Self {
        let manifest = adapter.manifest();
        Self {
            manifest,
            dir: None,
            native: Some(adapter),
        }
    }

    /// 外部 command 插件。
    pub fn external(manifest: Manifest, dir: Option<PathBuf>) -> Result<Self, String> {
        manifest.validate()?;
        if !matches!(manifest.transport, Transport::Command { .. }) {
            return Err(format!(
                "外部插件 {} 只能声明 command transport（内置 adapter 必须编译进本体）",
                manifest.id
            ));
        }
        Ok(Self {
            manifest,
            dir,
            native: None,
        })
    }

    /// 插件 id。
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    /// 是否内置。
    pub fn is_builtin(&self) -> bool {
        self.native.is_some()
    }

    /// 配置 schema。
    pub fn schema(&self) -> &Value {
        &self.manifest.config_schema
    }

    /// schema 默认值。
    pub fn defaults(&self) -> Value {
        schema::defaults(self.schema())
    }

    /// 机器层 locator 字段（GUI 用）。
    pub fn locator_fields(&self) -> Vec<schema::LocatorField> {
        schema::locator_fields(self.schema())
    }

    /// 校验「源实例层」配置：拒收 x-locator（路径属于机器层）与 x-secret（凭据走凭据通道）。
    pub fn validate_source_config(&self, config: &Value) -> Result<(), AdapterError> {
        schema::validate_source(self.schema(), config)
    }

    /// 测连。
    pub fn test_connection(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
    ) -> TestOutcome {
        match (&self.native, &self.manifest.transport) {
            (Some(adapter), _) => adapter.test_connection(config, credential),
            (None, Transport::Command { .. }) => {
                command_plugin::test(&self.manifest, self.dir.as_deref(), config, credential)
            }
            _ => TestOutcome::failed(0, AdapterError::config("插件没有可执行实现")),
        }
    }

    /// 拉取一页。
    pub fn poll(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        match (&self.native, &self.manifest.transport) {
            (Some(adapter), _) => adapter.poll(config, credential, cursor),
            (None, Transport::Command { .. }) => command_plugin::poll(
                &self.manifest,
                self.dir.as_deref(),
                config,
                credential,
                cursor,
            ),
            _ => Err(AdapterError::config("插件没有可执行实现")),
        }
    }

    /// 按外部 id 回查最新状态（只有内置 adapter 支持；可执行插件没有该能力）。
    pub fn refresh(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        external_ids: &[String],
    ) -> Result<Vec<CanonicalItem>, AdapterError> {
        match &self.native {
            Some(adapter) => adapter.refresh(config, credential, external_ids),
            None => Err(AdapterError {
                kind: FailureKind::NotImplemented,
                message: "可执行插件不支持按 id 回查".to_owned(),
            }),
        }
    }
}

/// 插件加载失败（不阻断启动：坏插件只报错，不影响其他源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoadError {
    /// manifest 路径。
    pub path: PathBuf,
    /// 原因。
    pub message: String,
}

/// 插件目录（内置 + 外部，按 id 去重）。
pub struct Catalog {
    plugins: Vec<Plugin>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Catalog {
    /// 空目录。
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
        }
    }

    /// 从内置插件构造。
    pub fn from_builtins(builtins: Vec<Plugin>) -> Self {
        let mut catalog = Self::new();
        for plugin in builtins {
            // 内置 id 由代码保证唯一；重复说明代码有 bug，直接忽略第二个。
            if catalog.get_exact(plugin.id()).is_none() {
                catalog.plugins.push(plugin);
            }
        }
        catalog
    }

    /// 追加插件（id 重复返回错误）。
    pub fn add(&mut self, plugin: Plugin) -> Result<(), String> {
        if self.get_exact(plugin.id()).is_some() {
            return Err(format!("插件 id 重复：{}", plugin.id()));
        }
        self.plugins.push(plugin);
        Ok(())
    }

    /// 精确查。
    pub fn get_exact(&self, id: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|plugin| plugin.id() == id)
    }

    /// 查（兼容旧 kind 输入）。
    pub fn resolve(&self, requested: &str) -> Option<&Plugin> {
        let id = normalize_id(requested);
        self.get_exact(id).or_else(|| {
            self.plugins
                .iter()
                .find(|plugin| plugin.id().eq_ignore_ascii_case(id))
        })
    }

    /// 按 id 查（旧 kind 也认）。
    pub fn get(&self, requested: &str) -> Option<&Plugin> {
        self.resolve(requested)
    }

    /// 全部插件。
    pub fn plugins(&self) -> &[Plugin] {
        &self.plugins
    }

    /// 扫描外部插件目录：每个子目录一个 `plugin.json`（也接受 `manifest.json`）。
    ///
    /// 坏插件只记录错误，不影响其他插件与启动。
    pub fn load_plugins_dir(&mut self, dir: &Path) -> Vec<PluginLoadError> {
        let mut errors = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return errors,
            Err(error) => {
                errors.push(PluginLoadError {
                    path: dir.to_path_buf(),
                    message: format!("读取插件目录失败：{error}"),
                });
                return errors;
            }
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        paths.sort();
        for path in paths {
            let manifest_path = if path.is_dir() {
                let primary = path.join("plugin.json");
                let fallback = path.join("manifest.json");
                if primary.is_file() {
                    Some(primary)
                } else if fallback.is_file() {
                    Some(fallback)
                } else {
                    None
                }
            } else if path.extension().is_some_and(|ext| ext == "json") {
                Some(path.clone())
            } else {
                None
            };
            let Some(manifest_path) = manifest_path else {
                continue;
            };
            match load_manifest(&manifest_path) {
                Ok(manifest) => {
                    let plugin_dir = manifest_path.parent().map(Path::to_path_buf);
                    match Plugin::external(manifest, plugin_dir) {
                        Ok(plugin) => {
                            if let Err(message) = self.add(plugin) {
                                errors.push(PluginLoadError {
                                    path: manifest_path,
                                    message,
                                });
                            }
                        }
                        Err(message) => errors.push(PluginLoadError {
                            path: manifest_path,
                            message,
                        }),
                    }
                }
                Err(message) => errors.push(PluginLoadError {
                    path: manifest_path,
                    message,
                }),
            }
        }
        errors
    }
}

fn load_manifest(path: &Path) -> Result<Manifest, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("读取 manifest 失败：{error}"))?;
    let manifest: Manifest =
        serde_json::from_str(&text).map_err(|error| format!("manifest JSON 不合法：{error}"))?;
    manifest.validate()?;
    Ok(manifest)
}

/// id 语法：至少两段、点分；首段 `[a-z][a-z0-9]*`，后续 `[a-z0-9_-]+`。
pub fn validate_id(id: &str) -> Result<(), String> {
    let segments: Vec<&str> = id.split('.').collect();
    if segments.len() < 2 || segments.iter().any(|segment| segment.is_empty()) {
        return Err(format!(
            "插件 id {id:?} 必须是「产品.视图」形式（至少两段）"
        ));
    }
    let first = segments[0];
    if !first.starts_with(|c: char| c.is_ascii_lowercase())
        || !first
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return Err(format!(
            "插件 id {id:?} 首段只允许小写字母/数字且以字母开头"
        ));
    }
    if first == "builtin" || first == "system" {
        return Err(format!("插件 id {id:?} 使用了保留命名空间 {first}"));
    }
    for segment in &segments[1..] {
        if !segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        {
            return Err(format!("插件 id {id:?} 的段 {segment:?} 含非法字符"));
        }
    }
    Ok(())
}

/// locator 键名语法（与 schema 字段名一致：小写字母/数字/下划线）。
pub fn validate_locator_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("{key:?} 不是合法的 locator 键名"));
    }
    Ok(())
}

/// 参数模板里除 `{plugin_dir}` 外不允许出现绝对路径/家目录。
fn ensure_no_absolute_path(arg: &str) -> Result<(), String> {
    if arg.starts_with('/') || arg.starts_with('~') || arg.starts_with('\\') {
        return Err("不允许绝对路径或 ~ 路径".to_owned());
    }
    if let Some(rest) = arg.strip_prefix("{plugin_dir}")
        && !rest.is_empty()
        && !rest.starts_with('/')
    {
        return Err("{plugin_dir} 后只能接 /相对路径".to_owned());
    }
    Ok(())
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// 外部插件 stdout 的批次形状 → [`PollBatch`]。
pub(crate) fn poll_batch_from_json(
    manifest: &Manifest,
    value: &Value,
) -> Result<PollBatch, AdapterError> {
    let object = value
        .as_object()
        .ok_or_else(|| AdapterError::config("插件输出必须是 JSON object"))?;
    let items_value = object
        .get("items")
        .ok_or_else(|| AdapterError::config("插件输出缺少 items 数组"))?;
    let items = items_value
        .as_array()
        .ok_or_else(|| AdapterError::config("插件输出的 items 不是数组"))?;
    let max_items = manifest.limits.max_items.clamp(1, MAX_LIMIT);
    if items.len() > max_items {
        return Err(AdapterError::config(format!(
            "插件单批 {} 条超过上限 {max_items}",
            items.len()
        )));
    }
    let mut batch = PollBatch::default();
    for item in items {
        match crate::item::CanonicalItem::from_json(item) {
            Ok(mut item) => {
                if item.state.is_none() {
                    item.state = Some(manifest.external_state(item.status.as_deref()).to_owned());
                }
                batch.items.push(item);
            }
            Err(reason) => batch
                .dropped
                .push(crate::item::DroppedItem::new("?", reason)),
        }
    }
    if let Some(dropped) = object.get("dropped").and_then(Value::as_array) {
        for entry in dropped {
            let external_id = entry
                .get("external_id")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let reason = entry
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("schema");
            batch
                .dropped
                .push(crate::item::DroppedItem::new(external_id, reason));
        }
    }
    batch.next_cursor = object
        .get("next_cursor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    batch.note = object
        .get("note")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(batch)
}

/// 测连失败态字符串 → [`FailureKind`]。
pub(crate) fn failure_kind_from_state(state: &str) -> Option<FailureKind> {
    match state {
        "ok" => None,
        "error" | "retryable" => Some(FailureKind::Retryable),
        "config_error" | "config" => Some(FailureKind::Config),
        "needs_auth" => Some(FailureKind::NeedsAuth),
        "not_implemented" => Some(FailureKind::NotImplemented),
        _ => Some(FailureKind::Retryable),
    }
}

/// 当前 UTC 时间（供插件错误消息/测试用）。
pub fn now() -> String {
    now_ts()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "base_url": { "type": "string" },
                "python": { "type": "string", "x-locator": true, "default": "python3" }
            },
            "required": ["base_url"]
        })
    }

    #[test]
    fn valid_ids() {
        for id in ["gitlab.issues", "zentao.mybugs", "aws.pif", "my.co-v2_view"] {
            validate_id(id).unwrap_or_else(|error| panic!("{id}: {error}"));
        }
        for id in [
            "gitlab",
            "Gitlab.issues",
            "builtin.x",
            "system.x",
            "a..b",
            "a.b/c",
        ] {
            assert!(validate_id(id).is_err(), "{id} 应该被拒绝");
        }
    }

    #[test]
    fn manifest_requires_locator_consistency() {
        let mut manifest = Manifest::builtin("x.y", "X", "x", schema());
        manifest.requires.locator = vec!["python".to_owned()];
        manifest.validate().expect("一致");

        manifest.requires.locator.clear();
        let error = manifest.validate().expect_err("缺少声明");
        assert!(error.contains("requires.locator"), "{error}");
    }

    #[test]
    fn command_manifest_rejects_absolute_program_or_args() {
        let mut manifest = Manifest::builtin("x.y", "X", "x", schema());
        manifest.requires.locator = vec!["python".to_owned()];
        manifest.transport = Transport::Command {
            program: "python".to_owned(),
            args: vec!["/tmp/evil.py".to_owned()],
            env_allow: vec![],
            timeout_ms: None,
        };
        let error = manifest.validate().expect_err("绝对路径");
        assert!(error.contains("args"), "{error}");

        manifest.transport = Transport::Command {
            program: "python3".to_owned(),
            args: vec![],
            env_allow: vec![],
            timeout_ms: None,
        };
        assert!(
            manifest.validate().is_err(),
            "program 必须在 locator 里声明"
        );
    }

    #[test]
    fn status_map_is_closed_set() {
        let mut manifest = Manifest::builtin("x.y", "X", "x", schema());
        manifest.requires.locator = vec!["python".to_owned()];
        manifest
            .status_map
            .insert("done".to_owned(), "closed".to_owned());
        manifest.validate().expect("合法映射");
        manifest
            .status_map
            .insert("done".to_owned(), "finished".to_owned());
        assert!(manifest.validate().is_err());
        assert_eq!(manifest.external_state(Some("done")), "other");
        assert_eq!(manifest.external_state(Some("unknown")), "other");
    }
}
