//! adapter 注册表：内置插件都实现 [`Adapter`]，由 manifest 描述自己。
//!
//! 注意：本文件**不再持有具体产品名**——路由、校验、GUI 渲染都从 manifest 读；
//! 这里只负责把编译进本体的 adapter 列出来（ADR-0021「内置与第三方同一契约」）。

use std::sync::Arc;

use serde_json::Value;

use crate::adapters::github::GitHubAdapter;
use crate::adapters::gitlab::GitLabAdapter;
use crate::adapters::pif::PifAdapter;
use crate::adapters::wps::WpsAdapter;
use crate::adapters::zentao::ZentaoAdapter;
use crate::adapters::zentao_mybugs::ZentaoMyBugsAdapter;
use crate::config::{Config, Credentials};
use crate::error::{AdapterError, FailureKind, TestOutcome};
use crate::item::{CanonicalItem, PollBatch};
use crate::plugin::{Catalog, Manifest, Plugin, normalize_id};
use crate::schema;

/// 数据源 adapter：拉取 + 测连 + 自描述。
///
/// 约定（ADR-0021）：
/// - `poll` 只返回 canonical item 与 opaque cursor，不碰数据库；
/// - `status` 原样吐源侧状态，canonical 状态由 manifest.status_map 映射（内核做，不由 adapter 猜）；
/// - 失败用 [`AdapterError`] 的四类语义，不抛裸错误、不打印凭据。
pub trait Adapter: Send + Sync {
    /// 自描述：id/schema/transport/status_map/limits。
    fn manifest(&self) -> Manifest;

    /// 测连（不产生 item、不写 cursor）。
    fn test_connection(&self, config: &Config, credential: Option<&Credentials>) -> TestOutcome;

    /// 拉一页。
    fn poll(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError>;

    /// 按外部 id 回查最新状态（可选能力）。
    ///
    /// 有些源只列「当前待办」：外部对象一关闭就从列表里消失，`poll` 永远看不到它，
    /// 对账也就没机会写回。内核对「已建链但本轮没出现」的未完成任务用这个方法补一次
    /// 精确回查；不支持时返回 `not_implemented`，调用方降级为「本轮没有这些条目」。
    fn refresh(
        &self,
        _config: &Config,
        _credential: Option<&Credentials>,
        _external_ids: &[String],
    ) -> Result<Vec<CanonicalItem>, AdapterError> {
        Err(AdapterError {
            kind: FailureKind::NotImplemented,
            message: "该插件不支持按 id 回查".to_owned(),
        })
    }
}

/// 内置插件 id（顺序稳定，`/v1/plugins` 与测试都按它排）。
pub const BUILTIN_IDS: [&str; 6] = [
    "aws.pif",
    "github.issues",
    "gitlab.issues",
    "wps.sheet",
    "zentao.mybugs",
    "zentao.tasks",
];

/// 编译进本体的 adapter 列表。
pub fn builtin_adapters() -> Vec<Arc<dyn Adapter>> {
    vec![
        Arc::new(GitLabAdapter::default()),
        Arc::new(GitHubAdapter::default()),
        Arc::new(ZentaoAdapter::default()),
        Arc::new(ZentaoMyBugsAdapter::default()),
        Arc::new(PifAdapter),
        Arc::new(WpsAdapter),
    ]
}

/// 内置插件 id。
pub fn kinds() -> Vec<&'static str> {
    BUILTIN_IDS.to_vec()
}

/// 按 id 取 adapter（旧 kind 也认）。
pub fn adapter_for(id: &str) -> Option<Arc<dyn Adapter>> {
    let normalized = normalize_id(id);
    builtin_adapters()
        .into_iter()
        .find(|adapter| adapter.manifest().id == normalized)
}

/// 内置插件目录（不含外部插件）。
pub fn builtin_catalog() -> Catalog {
    Catalog::from_builtins(
        builtin_adapters()
            .into_iter()
            .map(Plugin::builtin)
            .collect(),
    )
}

/// 校验源配置（按插件 schema；旧 kind 也认）。
pub fn validate_source_config(id: &str, config: &Value) -> Result<(), AdapterError> {
    let catalog = builtin_catalog();
    let plugin = catalog
        .resolve(id)
        .ok_or_else(|| AdapterError::config(format!("未知数据源类型 {id}")))?;
    plugin.validate_source_config(config)
}

/// 取一个必填凭据字段（缺失 → `needs_auth`，不泄露其他字段）。
pub fn require_credential<'a>(
    credential: Option<&'a Credentials>,
    field: &str,
) -> Result<&'a str, AdapterError> {
    credential
        .and_then(|credentials| credentials.get(field))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdapterError::needs_auth(format!("缺少凭据字段 {field}，请重新配置")))
}

/// 校验凭据字段：schema.required 里的 x-secret 字段必须齐。
pub fn validate_credential_fields(
    plugin: &Plugin,
    credential: Option<&Credentials>,
) -> Result<(), AdapterError> {
    let schema = plugin.schema();
    let secrets = schema::secret_fields(schema);
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| secrets.iter().any(|secret| secret == name))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let Some(credential) = credential else {
        if required.is_empty() {
            return Ok(());
        }
        return Err(AdapterError::needs_auth(format!(
            "缺少凭据：{}",
            required.join(", ")
        )));
    };
    let missing: Vec<&str> = required
        .iter()
        .filter(|name| {
            credential
                .get(name)
                .is_none_or(|value| value.trim().is_empty())
        })
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(AdapterError::needs_auth(format!(
            "缺少凭据字段：{}",
            missing.join(", ")
        )));
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let unknown: Vec<&str> = credential
        .field_names()
        .into_iter()
        .filter(|name| properties.is_none_or(|p| !p.contains_key(*name)))
        .collect();
    if !unknown.is_empty() {
        return Err(AdapterError::config(format!(
            "未知凭据字段：{}",
            unknown.join(", ")
        )));
    }
    Ok(())
}
