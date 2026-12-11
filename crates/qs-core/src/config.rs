//! 项目级配置（`config/qs.config.json`，版本 `qs.config.v1`）。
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

/// 配置文件版本。
pub const VERSION: &str = "qs.config.v1";
/// 显式指定配置文件的环境变量。
pub const FILE_ENV: &str = "QS_CONFIG";
/// 相对项目根的默认位置。
pub const DEFAULT_RELATIVE_PATH: &str = "config/qs.config.json";
/// 示例文件（进 git）。
pub const EXAMPLE_RELATIVE_PATH: &str = "config/qs.config.example.json";
/// HTTP 服务默认监听地址。
pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8787";

/// 一份完整的项目配置。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectConfig {
    pub server: ServerConfig,
    pub integrations: IntegrationsConfig,
}

/// 服务端运行参数（`QS_ADDR` / `QS_TOKEN` / `QS_DATA_DIR` / 自动拉取周期）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerConfig {
    pub addr: Option<String>,
    pub token: Option<String>,
    pub data_dir: Option<String>,
    pub poll_interval_seconds: Option<i64>,
}

/// 集成配置：通用段 + 每个源自己的配置（含凭据）。
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationsConfig {
    /// 通用配置对象（`script`/`python`/`cli`/`timeout_ms` 这类所有源共享的取值）。
    pub common: Value,
    pub sources: Vec<SourceConfig>,
}

impl Default for IntegrationsConfig {
    fn default() -> Self {
        Self {
            common: json!({}),
            sources: Vec::new(),
        }
    }
}

/// 单个集成源的种子配置；启动时按 `id` upsert 进 `local.db`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceConfig {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    /// 源的专有配置（不含通用键；通用键在 `integrations.common`）。
    pub config: Value,
    /// 凭据内容；非空时写到 `<data_dir>/creds/<id>.json`（0600）。
    pub credential: Value,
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
        {
            return Err(invalid(format!("expect {VERSION}, got {version}")));
        }
        reject_unknown(obj, &["version", "server", "integrations"])?;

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
        json!({
            "version": VERSION,
            "server": Value::Object(server),
            "integrations": {"common": common, "sources": sources},
        })
    }
}

impl SourceConfig {
    fn to_value(&self) -> Value {
        let mut row = Map::new();
        row.insert("id".into(), json!(self.id));
        row.insert("kind".into(), json!(self.kind));
        row.insert("name".into(), json!(self.name));
        row.insert("enabled".into(), json!(self.enabled));
        row.insert("config".into(), non_null_object(&self.config));
        if !is_empty_object(&self.credential) {
            row.insert("credential".into(), self.credential.clone());
        }
        Value::Object(row)
    }
}

/// 示例配置：进 git、不含真实凭据，字段说明写在 `_` 注释键里。
pub fn example() -> Value {
    json!({
        "version": VERSION,
        "_readme": "复制本文件为 qs.config.json（已在 .gitignore）；写入真实凭据后不要再提交。",
        "server": {
            "addr": DEFAULT_HTTP_ADDR,
            "token": "",
            "data_dir": "~/.qs-todo",
            "poll_interval_seconds": 0
        },
        "integrations": {
            "common": {
                "_note": "所有源共享的取值；源自己的 config 里同名键优先，留空则用下面这些。",
                "timeout_ms": 10000,
                "python": "python3",
                "pif_script": "",
                "zentao_bugs_script": "",
                "wps_cli": "wps365",
                "wps_resolve_script": ""
            },
            "sources": [
                {
                    "id": "zentao:open-aws",
                    "kind": "zentao",
                    "name": "禅道",
                    "enabled": false,
                    "config": {"base_url": "http://zentao.example.com"},
                    "credential": {"token": ""}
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
    reject_unknown(obj, &["addr", "token", "data_dir", "poll_interval_seconds"])?;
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
    })
}

fn parse_integrations(value: &Value) -> Result<IntegrationsConfig> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("integrations must be an object"))?;
    reject_unknown(obj, &["common", "sources"])?;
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
    Ok(IntegrationsConfig { common, sources })
}

fn parse_source(value: &Value) -> Result<SourceConfig> {
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("each integrations.sources item must be an object"))?;
    reject_unknown(
        obj,
        &["id", "kind", "name", "enabled", "config", "credential"],
    )?;
    let text = |key: &str| -> Result<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("integrations.sources[].{key} is required")))
    };
    let id = text("id")?;
    let kind = text("kind")?;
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
        kind,
        name,
        enabled,
        config,
        credential,
    })
}

/// 拒绝未知键，但允许 `_` 开头的注释键。
fn reject_unknown(obj: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    for key in obj.keys() {
        if key.starts_with('_') || allowed.contains(&key.as_str()) {
            continue;
        }
        return Err(invalid(format!(
            "unknown config key `{key}` (allowed: {})",
            allowed.join(", ")
        )));
    }
    Ok(())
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
                    "sources": [{"id": "s1", "kind": "zentao", "config": {"base_url": "http://x"}}]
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
    fn rejects_unknown_key_and_bad_types() {
        let error = ProjectConfig::parse(r#"{"server": {"prot": 1}}"#).expect_err("reject");
        assert_eq!(error.code, ErrorCode::InvalidConfig);
        assert!(error.message.contains("prot"));

        let error = ProjectConfig::parse(r#"{"integrations": {"sources": [{"id": "a"}]}}"#)
            .expect_err("reject");
        assert!(error.message.contains("kind"));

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
                "sources": [{"id": "pif:me", "kind": "pif", "config": {"state": "待办"},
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
    fn example_is_valid() {
        ProjectConfig::parse(&example().to_string()).expect("example parses");
    }
}
