//! 插件目录、机器层配置与「项目/机器」配置分层（ADR-0023）。
//!
//! - 项目层：`config/qs.config.json`（可提交）只放非敏感、跨机器一致的值；
//! - 机器层：`<data_dir>/machine.json`（0600，不进仓库）放凭据与 x-locator（解释器/命令路径）；
//! - 源实例层：`local.db.sources.config` 放该实例自己的项目值，运行时按
//!   defaults < common < 源配置 < 机器值 合成一份交给插件。
//!
//! 旧库升级：v1 的 5 个 kind 一次性改写成新插件 id，并把凭据/路径迁到机器层。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use qs_core::{ErrorCode, QsError};
use qs_integrations::adapter::validate_credential_fields;
use qs_integrations::config::Credentials;
use qs_integrations::{Catalog, Config, Plugin, builtin_catalog, normalize_id};
use qs_store::StoreError;
use qs_store::sources as store_sources;
use serde_json::{Map, Value, json};

/// 机器层配置版本。
pub const MACHINE_VERSION: &str = "qs.machine.v1";

/// 插件目录（内置 + `<data_dir>/plugins` 外部插件）。
pub fn catalog(data_dir: &Path) -> Arc<Catalog> {
    let mut catalog = builtin_catalog();
    let errors = catalog.load_plugins_dir(&data_dir.join("plugins"));
    for error in &errors {
        eprintln!(
            "qs-serve: 外部插件未加载 {}：{}",
            error.path.display(),
            error.message
        );
    }
    Arc::new(catalog)
}

/// 源行对应的插件（`plugin_id` 优先，旧 `kind` 归一）。
pub fn plugin_for<'a>(catalog: &'a Catalog, source: &Value) -> Option<&'a Plugin> {
    let raw = source["plugin_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or_else(|| source["kind"].as_str())?;
    catalog.get(raw)
}

/// 新建/编辑源时用插件 schema 校验（serve 是唯一校验入口，store 不依赖插件层）。
pub fn validate_source(
    plugin: &Plugin,
    config: &Value,
    credential: Option<&Value>,
) -> Result<(), QsError> {
    plugin
        .validate_source_config(config)
        .map_err(adapter_error)?;
    let credential = credential
        .filter(|value| !value.as_object().is_some_and(|object| object.is_empty()))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let parsed = Credentials::from_json(&credential).map_err(adapter_error)?;
    validate_credential_fields(plugin, Some(&parsed)).map_err(adapter_error)?;
    Ok(())
}

fn adapter_error(error: qs_integrations::AdapterError) -> QsError {
    QsError::with_details(
        ErrorCode::InvalidConfig,
        error.message.clone(),
        json!({ "kind": error.kind.as_str() }),
    )
}

/// 合成交给插件的一份配置：defaults < common < 源配置 < 机器层（仅 x-locator）。
///
/// x-secret 只经 [`credentials`] 注入，绝不进 config：adapter 会校验 config 且禁止
/// 凭据出现在配置里（schema 规则），合进来必然报 invalid_config。
pub fn effective_config(
    plugin: &Plugin,
    source: &Value,
    common: &Value,
    machine: &Value,
) -> Config {
    let schema = plugin.schema();
    let mut merged = plugin.defaults();
    if let (Some(target), Some(values)) = (merged.as_object_mut(), common.as_object()) {
        for (key, value) in values {
            if schema["properties"][key]["x-common"]
                .as_bool()
                .unwrap_or(false)
            {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    if let (Some(target), Some(values)) = (merged.as_object_mut(), source["config"].as_object()) {
        target.extend(values.clone());
    }
    if let (Some(target), Some(values)) = (merged.as_object_mut(), machine.as_object()) {
        for (key, value) in values {
            let property = &schema["properties"][key];
            let machine_key = property["x-locator"].as_bool().unwrap_or(false);
            if machine_key {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    merged
}

/// 运行时凭据：凭据文件（v1 兼容）+ 机器层 x-secret 值。
pub fn credentials(
    plugin: &Plugin,
    credential_file: Option<&Value>,
    machine: &Value,
) -> Result<Option<Credentials>, QsError> {
    let mut secrets = Map::new();
    // 旧 creds 文件先铺底，机器层 x-secret 后写（机器层优先，轮换密钥立即生效）。
    if let Some(credential_file) = credential_file.and_then(Value::as_object) {
        for (key, value) in credential_file {
            secrets.insert(key.clone(), value.clone());
        }
    }
    let schema = plugin.schema();
    if let Some(properties) = schema["properties"].as_object() {
        for (key, property) in properties {
            if property["x-secret"].as_bool().unwrap_or(false)
                && let Some(value) = machine.get(key).and_then(Value::as_str)
            {
                secrets.insert(key.clone(), Value::String(value.to_owned()));
            }
        }
    }
    if secrets.is_empty() {
        return Ok(None);
    }
    Credentials::from_json(&Value::Object(secrets))
        .map(Some)
        .map_err(adapter_error)
}

// ---------- 机器层配置（machine.json） ----------

pub fn machine_path(data_dir: &Path) -> PathBuf {
    data_dir.join("machine.json")
}

pub fn load_machine(data_dir: &Path) -> Value {
    let path = machine_path(data_dir);
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|error| {
            eprintln!("qs-serve: machine.json 解析失败（按空处理）：{error}");
            empty_machine()
        }),
        Err(_) => empty_machine(),
    }
}

fn empty_machine() -> Value {
    json!({ "version": MACHINE_VERSION, "sources": {} })
}

/// 写机器层配置：动前备份 `machine.json.bak`，文件 0600。
pub fn save_machine(data_dir: &Path, machine: &Value) -> Result<(), QsError> {
    let path = machine_path(data_dir);
    if path.is_file() {
        // 旧文件解析失败时拒绝覆盖：否则一次写回就会把整机凭据/路径冲掉（只剩 .bak）。
        if let Ok(raw) = fs::read_to_string(&path)
            && serde_json::from_str::<Value>(&raw).is_err()
        {
            return Err(QsError::with_details(
                ErrorCode::InvalidConfig,
                format!(
                    "machine.json 解析失败，拒绝覆盖：{}（先修好或删除该文件）",
                    path.display()
                ),
                json!({ "path": path.display().to_string() }),
            ));
        }
        let _ = fs::copy(&path, path.with_extension("json.bak"));
    }
    fs::create_dir_all(data_dir).map_err(io_error)?;
    fs::write(
        &path,
        serde_json::to_string_pretty(machine).unwrap_or_default() + "\n",
    )
    .map_err(io_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 机器层是否存有该源的任一 `x-secret` 值（旧版表单/升级把凭据写在 `machine.json`）。
///
/// 运行时凭据 = 凭据文件 + 机器层 x-secret（机器层优先），所以判断「已有凭据」必须把
/// 机器层算进去，否则旧源在 GUI 里会显示「未配置」。
pub fn machine_has_secret(schema: &Value, machine: &Value) -> bool {
    schema["properties"].as_object().is_some_and(|properties| {
        properties.iter().any(|(key, property)| {
            property["x-secret"].as_bool().unwrap_or(false)
                && machine
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
        })
    })
}

/// 某个源实例的机器值。
pub fn machine_values(machine: &Value, source_id: &str) -> Value {
    machine["sources"][source_id]["values"]
        .as_object()
        .map(|values| Value::Object(values.clone()))
        .unwrap_or_else(|| json!({}))
}

/// 删源时清掉机器层残留（locator/secret），避免同 id 重建时继承旧路径。
pub fn remove_machine_source(data_dir: &Path, source_id: &str) -> Result<(), QsError> {
    let mut machine = load_machine(data_dir);
    let Some(sources) = machine["sources"].as_object_mut() else {
        return Ok(());
    };
    if sources.remove(source_id).is_none() {
        return Ok(());
    }
    save_machine(data_dir, &machine)
}

/// 合并写入某个源实例的机器值（`null` 删除该键），返回落盘后的值。
pub fn update_machine_values(
    data_dir: &Path,
    source_id: &str,
    patch: &Value,
) -> Result<Value, QsError> {
    let mut machine = load_machine(data_dir);
    if !machine["sources"].is_object() {
        machine["sources"] = json!({});
    }
    machine["sources"][source_id]["values"] =
        merge_objects(&machine_values(&machine, source_id), patch);
    save_machine(data_dir, &machine)?;
    Ok(machine_values(&machine, source_id))
}

/// 去掉空串/Null 的机器值（表单留空 = 保留已保存值，不清空路径）。
pub fn prune_empty(values: &Value) -> Value {
    let kept: Map<String, Value> = values
        .as_object()
        .map(|object| {
            object
                .iter()
                .filter(|(_, value)| match value {
                    Value::Null => false,
                    Value::String(text) => !text.trim().is_empty(),
                    _ => true,
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    Value::Object(kept)
}

fn merge_objects(base: &Value, patch: &Value) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            if value.is_null() {
                out.remove(key);
            } else {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

// ---------- 旧库升级（一次性，幂等） ----------

/// v1 kind → 新插件 id；配置里需要迁到机器层的键（旧名 → 新 schema 键）。
const LOCATOR_RENAMES: [(&str, &str, &str); 6] = [
    // 新插件 schema 里没有对应字段的旧键，用 legacy_ 前缀保留在机器层（不丢、插件忽略）。
    ("zentao_bugs", "python", "legacy_python"),
    ("zentao_bugs", "script", "legacy_script"),
    ("pif", "python", "python"),
    ("pif", "script", "aws_pif_script"),
    ("wps", "cli", "wps_cli"),
    ("wps", "resolve_script", "wps_resolve_script"),
];

/// 把 v1 的 5 个源改写成插件实例：id/kind → 新 id，凭据与路径 → 机器层。
pub fn upgrade_legacy_sources(
    local: &qs_store::Db,
    data_dir: &Path,
    catalog: &Catalog,
) -> Result<usize, StoreError> {
    let mut changed = 0;
    let mut machine = load_machine(data_dir);
    for row in store_sources::list(local)? {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let raw = row["plugin_id"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| row["kind"].as_str())
            .unwrap_or_default();
        let new_id = normalize_id(raw);
        if new_id == raw && !matches!(raw, "zentao_bugs" | "pif" | "wps" | "gitlab" | "zentao") {
            continue;
        }
        let schema = catalog
            .get(raw)
            .map(|plugin| plugin.schema().clone())
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let config = row["config"].as_object().cloned().unwrap_or_default();
        let credential_file = store_sources::read_credential(data_dir, id).unwrap_or(None);
        let (mut project, mut values, credential) = split_config(
            Some(&schema),
            &Value::Object(config.clone()),
            credential_file.as_ref(),
            raw,
        );
        // 旧键改名后仍留一份原名（未知字段不丢，插件不认识的键会被忽略）。
        for (legacy_kind, old_key, new_key) in LOCATOR_RENAMES {
            if legacy_kind != raw {
                continue;
            }
            if let Some(value) = config.get(old_key)
                && let Some(object) = values.as_object_mut()
            {
                object.insert(new_key.to_owned(), value.clone());
                object.insert(format!("legacy_{old_key}"), value.clone());
            }
        }
        // 已知旧键从项目值里摘掉（迁到机器层），避免个人路径进项目文件。
        if let Some(object) = project.as_object_mut() {
            for (legacy_kind, old_key, _) in LOCATOR_RENAMES {
                if legacy_kind == raw {
                    object.remove(old_key);
                }
            }
        }
        if let Some(credential) = credential
            && let Some(object) = credential.as_object()
        {
            for (key, value) in object {
                if let Some(values) = values.as_object_mut() {
                    values.insert(key.clone(), value.clone());
                }
            }
        }
        machine["sources"][id]["values"] = merge_objects(&machine_values(&machine, id), &values);
        let body = json!({
            "plugin_id": new_id,
            "config": project,
            "config_schema": schema,
        });
        store_sources::update(local, id, &body, data_dir)?;
        changed += 1;
    }
    if changed > 0 {
        save_machine(data_dir, &machine).map_err(StoreError::Core)?;
    }
    Ok(changed)
}

/// 按 schema 把一份源配置拆成「项目值 / 机器值 / 凭据」。
pub fn split_config(
    schema: Option<&Value>,
    config: &Value,
    credential: Option<&Value>,
    _kind: &str,
) -> (Value, Value, Option<Value>) {
    let properties = schema
        .and_then(|schema| schema["properties"].as_object())
        .cloned()
        .unwrap_or_default();
    let mut project = Map::new();
    let mut machine = Map::new();
    let mut secrets = Map::new();
    if let Some(config) = config.as_object() {
        for (key, value) in config {
            let property = properties.get(key);
            if property.is_some_and(|property| property["x-locator"].as_bool().unwrap_or(false)) {
                machine.insert(key.clone(), value.clone());
            } else if property
                .is_some_and(|property| property["x-secret"].as_bool().unwrap_or(false))
            {
                secrets.insert(key.clone(), value.clone());
            } else {
                project.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(credential) = credential.and_then(Value::as_object) {
        secrets.extend(credential.clone());
    }
    (
        Value::Object(project),
        Value::Object(machine),
        (!secrets.is_empty()).then_some(Value::Object(secrets)),
    )
}

/// 新建集成页的插件目录（含机器层字段声明，GUI 据此渲染两段表单）。
pub fn templates(catalog: &Catalog) -> Vec<Value> {
    catalog
        .plugins()
        .iter()
        .map(|plugin| {
            let schema = plugin.schema();
            let mut machine_fields = Vec::new();
            let mut source_fields = Vec::new();
            if let Some(properties) = schema["properties"].as_object() {
                for (key, property) in properties {
                    let machine_level = property["x-locator"].as_bool().unwrap_or(false)
                        || property["x-secret"].as_bool().unwrap_or(false);
                    let target = if machine_level {
                        &mut machine_fields
                    } else {
                        &mut source_fields
                    };
                    target.push(Value::String(key.clone()));
                }
            }
            json!({
                "kind": plugin.id(),
                "name": plugin.manifest.name,
                "description": plugin.manifest.description,
                "push_only": false,
                "builtin": plugin.is_builtin(),
                "schema": schema,
                "defaults": plugin.defaults(),
                "machine_fields": machine_fields,
                "source_fields": source_fields,
            })
        })
        .collect()
}

fn io_error(error: std::io::Error) -> QsError {
    QsError::new(ErrorCode::InternalError, format!("machine config: {error}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{builtin_catalog, credentials, effective_config};

    #[test]
    fn effective_config_keeps_secrets_out_and_credentials_reads_them() {
        let catalog = builtin_catalog();
        let plugin = catalog.get_exact("zentao.mybugs").expect("内置插件");
        let source =
            json!({ "config": { "base_url": "http://zentao.test", "type": "assignedTo" } });
        let machine =
            json!({ "account": "lipt", "password": "secret", "base_url": "http://ignored" });

        let config = effective_config(plugin, &source, &json!({}), &machine);
        assert_eq!(config["base_url"], json!("http://zentao.test"));
        assert!(
            config.get("account").is_none(),
            "凭据绝不能出现在 config（adapter 校验会拒绝）"
        );

        let credentials = credentials(plugin, None, &machine)
            .expect("credentials 构造")
            .expect("机器层有凭据");
        assert_eq!(credentials.get("account"), Some("lipt"));
        assert_eq!(credentials.get("password"), Some("secret"));
    }
}
