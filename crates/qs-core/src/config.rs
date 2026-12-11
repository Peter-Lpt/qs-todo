//! 项目级配置（`config/qs.config.json`，当前版本 `qs.config.v2`）。
//!
//! v2（ADR-0023）：`kind` 更名 `plugin_id`（仍接受 v1 的 `kind` 作为读入别名）；
//! `integrations.common` 保留为项目层共享默认值；凭据仍只建议通过 GUI/凭据文件维护。
//! 读入兼容 v1，写回一律 v2（升级由 qs-store 的迁移负责备份与回滚）。
//!
//! 目标（ADR-0020）：把「跑起来需要的配置」从散落的环境变量、`local.db`、
//! `creds/*.json` 收敛到项目目录里一份文件——跟着仓库走、可版本化；
//! 含密钥的真实文件 **不进 git**，仓库只留 `config/qs.config.example.json`。
//!
//! 读取范围：`QS_CONFIG` 显式路径 > `<cwd>/config/qs.config.json` >
//! `<exe>/../../config/qs.config.json`（`cargo run` 时 exe 在 `target/debug`）。
//! 文件不存在返回 `None`（调用方回落到环境变量/数据库默认值）；
//! JSON 坏或字段类型不对返回 `Err(InvalidConfig)`——不静默吞错。
//!
//! `integrations.common` 原样保留为 JSON 对象：通用键的语义（哪个键对应
//! 哪个适配器字段）归 `qs-integrations`，内核只保证「它是对象」。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::error::{ErrorCode, QsError, Result};

/// 当前写回版本。
pub const VERSION: &str = "qs.config.v2";
/// 仍可读入的旧版本。
pub const LEGACY_VERSION: &str = "qs.config.v1";
/// 显式指定配置文件的环境变量。
pub const FILE_ENV: &str = "QS_CONFIG";
/// 相对项目根的默认位置。
pub const DEFAULT_RELATIVE_PATH: &str = "config/qs.config.json";
/// 示例文件（进 git）。
pub const EXAMPLE_RELATIVE_PATH: &str = "config/qs.config.example.json";
/// HTTP 服务默认监听地址。
pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8787";

/// 一份完整的项目配置。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectConfig {
    pub server: ServerConfig,
    pub integrations: IntegrationsConfig,
    /// 顶层未知键（向前兼容：读入保留、写回原样，不因新字段报错）。
    pub extra: Value,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            integrations: IntegrationsConfig::default(),
            extra: json!({}),
        }
    }
}

/// 服务端运行参数（`QS_ADDR` / `QS_TOKEN` / `QS_DATA_DIR` / 自动拉取周期）。
#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub addr: Option<String>,
    pub token: Option<String>,
    pub data_dir: Option<String>,
    pub poll_interval_seconds: Option<i64>,
    /// `server` 下未知键（原样保留）。
    pub extra: Value,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            addr: None,
            token: None,
            data_dir: None,
            poll_interval_seconds: None,
            extra: json!({}),
        }
    }
}

/// 集成配置：通用段 + 每个源自己的配置（含凭据）。
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationsConfig {
    /// 通用配置对象（`script`/`python`/`cli`/`timeout_ms` 这类所有源共享的取值）。
    pub common: Value,
    pub sources: Vec<SourceConfig>,
    /// `integrations` 下未知键（原样保留）。
    pub extra: Value,
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        Self {
            common: json!({}),
            sources: Vec::new(),
            extra: json!({}),
        }
    }
}

/// 单个集成源的种子配置；启动时按 `id` upsert 进 `local.db`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceConfig {
    pub id: String,
    /// 插件 id（如 `zentao.mybugs`；v1 里叫 `kind`，读入时兼容）。
    pub plugin_id: String,
    pub name: String,
    pub enabled: bool,
    /// 源的专有配置（不含通用键；通用键在 `integrations.common`）。
    pub config: Value,
    /// 凭据内容；非空时写到 `<data_dir>/creds/<id>.json`（0600）。
    pub credential: Value,
    /// 源对象里的未知键（原样保留，向前兼容）。
    pub extra: Value,
}

impl ProjectConfig {
    /// 解析 JSON 文本；`_` 开头的键当注释忽略。
    pub fn parse(raw: &str) -> Result<ProjectConfig> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|e| invalid(format!("config is not valid JSON: {e}")))?;
        let obj = root
            .as_object()
            .ok_or_else(|| invalid("config root must be an object"))?;
        if let Some(version) = obj.get("version").and_then(Value::as_str)
            && version != VERSION
            && version != LEGACY_VERSION
        {
            return Err(invalid(format!(
                "expect {VERSION} (or legacy {LEGACY_VERSION}), got {version}"
            )));
        }
        let mut extra = Map::new();
        for (key, value) in obj {
            if key != "server" && key != "integrations" && key != "version" && !key.starts_with('_')
            {
                extra.insert(key.clone(), value.clone());
            }
        }
        let server = match obj.get("server") {
            None | Some(Value::Null) => ServerConfig::default(),
            Some(value) => parse_server(value)?,
        };
        let integrations = match obj.get("integrations") {
            None | Some(Value::Null) => IntegrationsConfig::default(),
            Some(value) => parse_integrations(value)?,
        };
        Ok(ProjectConfig {
            server,
            integrations,
            extra: Value::Object(extra),
        })
    }

    /// 读文件；不存在返回 `Ok(None)`。
    pub fn read(path: &Path) -> Result<Option<ProjectConfig>> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(QsError::new(
                    ErrorCode::InternalError,
                    format!("read config {}: {error}", path.display()),
                ));
            }
        };
        ProjectConfig::parse(&raw).map(Some)
    }

    /// 写回文件：创建父目录、pretty JSON、unix 下 0600（含凭据）。
    pub fn write(&self, path: &Path) -> Result<()> {
        let body = serde_json::to_string_pretty(&self.to_value())
            .map_err(|e| internal(format!("serialize config: {e}")))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| internal(format!("create config dir {}: {e}", parent.display())))?;
        }
        std::fs::write(path, format!("{body}\n"))
            .map_err(|e| internal(format!("write config {}: {e}", path.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// 序列化成写回用的 JSON（省略空字段）。
    pub fn to_value(&self) -> Value {
        let mut server = Map::new();
        if let Some(value) = &self.server.addr {
            server.insert("addr".into(), json!(value));
        }
        if let Some(value) = &self.server.token {
            server.insert("token".into(), json!(value));
        }
        if let Some(value) = &self.server.data_dir {
            server.insert("data_dir".into(), json!(value));
        }
        if let Some(value) = self.server.poll_interval_seconds {
            server.insert("poll_interval_seconds".into(), json!(value));
        }
        if let Some(extra) = self.server.extra.as_object() {
            for (key, value) in extra {
                server.insert(key.clone(), value.clone());
            }
        }
        let common = if self.integrations.common.is_null() {
            json!({})
        } else {
            self.integrations.common.clone()
        };
        let sources = self
            .integrations
            .sources
            .iter()
            .map(SourceConfig::to_value)
            .collect::<Vec<_>>();
        let mut integrations = Map::new();
        integrations.insert("common".into(), common);
        integrations.insert("sources".into(), Value::Array(sources));
        if let Some(extra) = self.integrations.extra.as_object() {
            for (key, value) in extra {
                integrations.insert(key.clone(), value.clone());
            }
        }
        let mut root = Map::new();
        root.insert("version".into(), json!(VERSION));
        root.insert("server".into(), Value::Object(server));
        root.insert("integrations".into(), Value::Object(integrations));
        if let Some(extra) = self.extra.as_object() {
            for (key, value) in extra {
                root.insert(key.clone(), value.clone());
            }
        }
        Value::Object(root)
    }
}

impl SourceConfig {
    fn to_value(&self) -> Value {
        let mut row = Map::new();
        row.insert("id".into(), json!(self.id));
        row.insert("plugin_id".into(), json!(self.plugin_id));
        row.insert("name".into(), json!(self.name));
        row.insert("enabled".into(), json!(self.enabled));
        row.insert("config".into(), non_null_object(&self.config));
        if !is_empty_object(&self.credential) {
            row.insert("credential".into(), self.credential.clone());
        }
        if let Some(extra) = self.extra.as_object() {
            for (key, value) in extra {
                row.insert(key.clone(), value.clone());
            }
        }
        Value::Object(row)
    }
}

/// 示例配置：进 git、不含真实凭据，字段说明写在 `_` 注释键里。
pub fn example() -> Value {
    json!({
        "version": VERSION,
        "_readme": "复制本文件为 qs.config.json（已在 .gitignore）。凭据不要写进本文件：用 GUI 或用凭据文件；本机路径写进 <data_dir>/machine.json。",
        "server": {
            "addr": DEFAULT_HTTP_ADDR,
            "token": "",
            "data_dir": "~/.qs-todo",
            "poll_interval_seconds": 0
        },
        "integrations": {
            "_note": "项目层共享默认值（团队可提交）；源实例的 config 覆盖这里；机器层 locator 永远覆盖。",
            "common": {
                "timeout_ms": 10000,
                "python": "python3"
            },
            "sources": [
                {
                    "id": "zentao:mybugs",
                    "plugin_id": "zentao.mybugs",
                    "name": "禅道我的 Bug",
                    "enabled": false,
                    "config": {
                        "base_url": "https://zentao.example.com",
                        "type": "assignedTo",
                        "account": "your-name"
                    }
                }
            ]
        }
    })
}

/// 找到配置文件路径：显式环境变量 > `cwd/config/qs.config.json` > `<exe>/../../config/qs.config.json`。
///
/// `explicit` 为空串按未设置处理。只返回「存在的文件」，都不存在返回 `None`。
pub fn locate(explicit: Option<&Path>, cwd: &Path, exe_dir: Option<&Path>) -> Option<PathBuf> {
    let explicit = explicit.filter(|path| !path.as_os_str().is_empty());
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    let cwd_candidate = cwd.join(DEFAULT_RELATIVE_PATH);
    if cwd_candidate.is_file() {
        return Some(cwd_candidate);
    }
    if let Some(exe_dir) = exe_dir {
        // cargo run：exe = <root>/target/debug/qs-serve → 上两级是项目根。
        for up in [2, 3] {
            let mut root = exe_dir;
            for _ in 0..up {
                root = root.parent()?;
            }
            let candidate = root.join(DEFAULT_RELATIVE_PATH);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn parse_server(value: &Value) -> Result<ServerConfig> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("server must be an object"))?;
    let mut extra = Map::new();
    for (key, value) in obj {
        if !matches!(
            key.as_str(),
            "addr" | "token" | "data_dir" | "poll_interval_seconds"
        ) && !key.starts_with('_')
        {
            extra.insert(key.clone(), value.clone());
        }
    }
    let text = |key: &str| -> Result<Option<String>> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid(format!("server.{key} must be a string"))),
        }
    };
    let poll_interval_seconds = match obj.get("poll_interval_seconds") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .ok_or_else(|| invalid("server.poll_interval_seconds must be an integer"))?,
        ),
    };
    if let Some(seconds) = poll_interval_seconds
        && seconds < 0
    {
        return Err(invalid("server.poll_interval_seconds must be >= 0"));
    }
    Ok(ServerConfig {
        addr: text("addr")?.filter(|value| !value.is_empty()),
        token: text("token")?,
        data_dir: text("data_dir")?.filter(|value| !value.is_empty()),
        poll_interval_seconds,
        extra: Value::Object(extra),
    })
}

fn parse_integrations(value: &Value) -> Result<IntegrationsConfig> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("integrations must be an object"))?;
    let mut extra = Map::new();
    for (key, value) in obj {
        if key != "common" && key != "sources" && !key.starts_with('_') {
            extra.insert(key.clone(), value.clone());
        }
    }
    let common = match obj.get("common") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(_)) => obj["common"].clone(),
        Some(_) => return Err(invalid("integrations.common must be an object")),
    };
    let mut sources = Vec::new();
    if let Some(Value::Array(rows)) = obj.get("sources") {
        let mut seen = std::collections::BTreeSet::new();
        for row in rows {
            let source = parse_source(row)?;
            if !seen.insert(source.id.clone()) {
                return Err(invalid(format!(
                    "duplicated source id in config: {}",
                    source.id
                )));
            }
            sources.push(source);
        }
    } else if obj.get("sources").is_some_and(|v| !v.is_null()) {
        return Err(invalid("integrations.sources must be an array"));
    }
    Ok(IntegrationsConfig {
        common,
        sources,
        extra: Value::Object(extra),
    })
}

fn parse_source(value: &Value) -> Result<SourceConfig> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("each integrations.sources item must be an object"))?;
    let mut extra = Map::new();
    for (key, value) in obj {
        if !matches!(
            key.as_str(),
            "id" | "plugin_id" | "kind" | "name" | "enabled" | "config" | "credential"
        ) && !key.starts_with('_')
        {
            extra.insert(key.clone(), value.clone());
        }
    }
    let text = |key: &str| -> Result<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("integrations.sources[].{key} is required")))
    };
    let id = text("id")?;
    // v2 用 plugin_id；v1 用 kind（两者都给时以 plugin_id 为准）。
    let plugin_id = match obj.get("plugin_id").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => text("kind")?,
    };
    let name = match obj.get("name").and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => name.to_owned(),
        _ => id.clone(),
    };
    let enabled = match obj.get("enabled") {
        None | Some(Value::Null) => true,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid(format!("source {id}: enabled must be a boolean")))?,
    };
    let config = match obj.get("config") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(_)) => obj["config"].clone(),
        Some(_) => return Err(invalid(format!("source {id}: config must be an object"))),
    };
    let credential = match obj.get("credential") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(_)) => obj["credential"].clone(),
        Some(_) => {
            return Err(invalid(format!(
                "source {id}: credential must be an object"
            )));
        }
    };
    Ok(SourceConfig {
        id,
        plugin_id,
        name,
        enabled,
        config,
        credential,
        extra: Value::Object(extra),
    })
}

fn non_null_object(value: &Value) -> Value {
    if value.is_null() {
        json!({})
    } else {
        value.clone()
    }
}

fn is_empty_object(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn invalid(message: impl Into<String>) -> QsError {
    QsError::new(ErrorCode::InvalidConfig, message)
}

fn internal(message: impl Into<String>) -> QsError {
    QsError::new(ErrorCode::InternalError, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qs-config-{tag}-{}-{}",
            std::process::id(),
            crate::now_ts()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn parses_full_config() {
        let config = ProjectConfig::parse(
            r#"{
                "version": "qs.config.v1",
                "_note": "comment",
                "server": {"addr": "127.0.0.1:9000", "token": "t", "poll_interval_seconds": 60},
                "integrations": {
                    "common": {"timeout_ms": 20000, "python": "python3"},
                    "sources": [{"id": "s1", "plugin_id": "zentao.tasks", "config": {"base_url": "http://x"}}]
                }
            }"#,
        )
        .expect("parse");
        assert_eq!(config.server.addr.as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(config.server.poll_interval_seconds, Some(60));
        assert_eq!(config.integrations.common["timeout_ms"], json!(20000));
        assert_eq!(config.integrations.sources.len(), 1);
        assert_eq!(config.integrations.sources[0].name, "s1");
        assert!(config.integrations.sources[0].enabled);
    }

    #[test]
    fn empty_document_uses_defaults() {
        let config = ProjectConfig::parse("{}").expect("parse");
        assert_eq!(config, ProjectConfig::default());
        assert_eq!(config.to_value()["integrations"]["common"], json!({}));
    }

    #[test]
    fn keeps_unknown_keys_and_rejects_bad_types() {
        // 向前兼容：未知键读入保留、写回原样（ADR-0024）。
        let config = ProjectConfig::parse(r#"{"server": {"prot": 1}, "future": true}"#)
            .expect("unknown keys tolerated");
        assert_eq!(config.server.extra["prot"], json!(1));
        assert_eq!(config.to_value()["future"], json!(true));
        assert_eq!(config.to_value()["server"]["prot"], json!(1));

        let error = ProjectConfig::parse(r#"{"server": {"addr": 1}}"#).expect_err("reject");
        assert_eq!(error.code, ErrorCode::InvalidConfig);
        assert!(error.message.contains("addr"));

        let error = ProjectConfig::parse(r#"{"integrations": {"sources": [{"id": "a"}]}}"#)
            .expect_err("reject");
        assert!(error.message.contains("kind") || error.message.contains("plugin_id"));

        let error =
            ProjectConfig::parse(r#"{"integrations": {"common": []}}"#).expect_err("reject");
        assert!(error.message.contains("common"));
    }

    #[test]
    fn rejects_duplicated_source_ids() {
        let error = ProjectConfig::parse(
            r#"{"integrations": {"sources": [
                {"id": "a", "kind": "push"}, {"id": "a", "kind": "push"}
            ]}}"#,
        )
        .expect_err("reject");
        assert!(error.message.contains("duplicated"));
    }

    #[test]
    fn round_trips_and_writes_private_file() {
        let dir = temp_dir("write");
        let path = dir.join("config/qs.config.json");
        let config = ProjectConfig::parse(
            r#"{"server": {"token": "secret"}, "integrations": {
                "common": {"python": "python3"},
                "sources": [{"id": "pif:me", "plugin_id": "aws.pif", "config": {"state": "待办"},
                             "credential": {"token": "x"}}]
            }}"#,
        )
        .expect("parse");
        config.write(&path).expect("write");
        let again = ProjectConfig::read(&path).expect("read").expect("some");
        assert_eq!(config, again);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_none() {
        let dir = temp_dir("missing");
        assert_eq!(
            ProjectConfig::read(&dir.join("absent.json")).expect("read"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locate_prefers_env_then_cwd_then_exe_root() {
        let dir = temp_dir("locate");
        let cwd = dir.join("repo");
        let exe = cwd.join("target/debug");
        std::fs::create_dir_all(&exe).expect("dirs");
        assert_eq!(locate(None, &cwd, Some(&exe)), None);

        let file = cwd.join(DEFAULT_RELATIVE_PATH);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        std::fs::write(&file, "{}").expect("write");
        assert_eq!(locate(None, &cwd, Some(&exe)), Some(file.clone()));

        let other = dir.join("elsewhere.json");
        assert_eq!(
            locate(Some(&other), &cwd, Some(&exe)),
            Some(other.clone()),
            "显式路径即使不存在也返回（由调用方决定是否报错）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_v1_and_writes_v2() {
        let config = ProjectConfig::parse(
            r#"{"version": "qs.config.v1",
                "integrations": {"sources": [{"id": "a", "kind": "gitlab", "config": {}}]}}"#,
        )
        .expect("v1 readable");
        assert_eq!(config.integrations.sources[0].plugin_id, "gitlab");
        let written = config.to_value();
        assert_eq!(written["version"], json!("qs.config.v2"));
        assert_eq!(
            written["integrations"]["sources"][0]["plugin_id"],
            json!("gitlab")
        );
        assert!(written["integrations"]["sources"][0].get("kind").is_none());
    }

    #[test]
    fn rejects_future_version() {
        let error = ProjectConfig::parse(r#"{"version": "qs.config.v9"}"#).expect_err("reject");
        assert_eq!(error.code, ErrorCode::InvalidConfig);
    }

    #[test]
    fn example_is_valid() {
        ProjectConfig::parse(&example().to_string()).expect("example parses");
    }
}
