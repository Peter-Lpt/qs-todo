//! `Adapter` trait 与注册表（ADR-0012：新增一个集成 = schema + adapter，内核零改动）。
//!
//! `poll` 只做 HTTP 或本机 CLI 调用，不碰 DB；配置与凭据由调用方注入，
//! adapter 不读配置文件；仅「外部命令路径」允许环境变量兜底（配置值 > 环境变量 > 配置错）。

use serde_json::Value;

use crate::adapters::gitlab::GitLabAdapter;
use crate::adapters::pif::PifAdapter;
use crate::adapters::wps::WpsAdapter;
use crate::adapters::zentao::ZentaoAdapter;
use crate::adapters::zentao_bugs::ZentaoBugsAdapter;
use crate::config::{Config, Credentials};
use crate::error::{AdapterError, TestOutcome};
use crate::item::PollBatch;
use crate::schema;

/// 一个集成 = 一份配置 schema + 一个 adapter 实现。
pub trait Adapter: Send + Sync {
    /// 集成 id（`gitlab`/`zentao`/`zentao_bugs`/`pif`/`wps`），与 `sources.id`、
    /// `integrations/<id>/` 对齐。
    fn kind(&self) -> &'static str;

    /// 声明式配置 schema（ADR-0012 子集，配置页据此渲染，不认识具体集成）。
    fn config_schema(&self) -> Value;

    /// 统一测连（ADR-0012 规则 3）：不产 items、不写 DB、不发变更。
    fn test_connection(&self, config: &Config, credential: Option<&Credentials>) -> TestOutcome;

    /// 拉取一页 canonical item；`cursor` 由 adapter 解释（内核不透明）。
    ///
    /// 失败返回 [`AdapterError`]（可重试/配置错/需重登/未实现四态）；
    /// push-only 源返回 `Ok(PollBatch::push_only(reason))` 而不是伪造成功。
    fn poll(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError>;
}

/// 内置 adapter 清单。新增集成 = 这里加一行。
pub fn builtin_adapters() -> Vec<Box<dyn Adapter>> {
    vec![
        Box::new(GitLabAdapter::default()),
        Box::new(ZentaoAdapter::default()),
        Box::new(ZentaoBugsAdapter),
        Box::new(PifAdapter),
        Box::new(WpsAdapter),
    ]
}

/// 按 kind 取 adapter；未知 kind → `None`（内核据此回 `source_not_configured`）。
pub fn adapter_for(kind: &str) -> Option<Box<dyn Adapter>> {
    builtin_adapters()
        .into_iter()
        .find(|adapter| adapter.kind() == kind)
}

/// 已内置的 kind 列表（配置页/能力自检用）。
pub fn kinds() -> Vec<&'static str> {
    builtin_adapters()
        .iter()
        .map(|adapter| adapter.kind())
        .collect()
}

/// 校验「kind + config」这一对：未知 kind → 配置错；config 不符 schema → 配置错。
pub fn validate_source_config(kind: &str, config: &Value) -> Result<(), AdapterError> {
    let adapter = adapter_for(kind)
        .ok_or_else(|| AdapterError::config(format!("unknown integration kind: {kind}")))?;
    schema::validate_config(&adapter.config_schema(), config)
}

/// 绑定「adapter + 配置 + 凭据」的会话；给内核一个 `poll(cursor)` 视角。
pub struct SourceSession {
    adapter: Box<dyn Adapter>,
    config: Config,
    credential: Option<Credentials>,
}

impl std::fmt::Debug for SourceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 不打印 config/credential 值：config 可能有内网地址，credential 是密钥。
        f.debug_struct("SourceSession")
            .field("kind", &self.adapter.kind())
            .field("has_credential", &self.credential.is_some())
            .finish()
    }
}

impl SourceSession {
    /// 按 kind 建会话（配置/凭据先校验；凭据是 `credential_ref` 解析后的 JSON）。
    pub fn new(kind: &str, config: Value, credential: Option<Value>) -> Result<Self, AdapterError> {
        let adapter = adapter_for(kind)
            .ok_or_else(|| AdapterError::config(format!("unknown integration kind: {kind}")))?;
        let credential = credential
            .map(|value| Credentials::from_json(&value))
            .transpose()?;
        Self::bind(adapter, config, credential)
    }

    /// 用已构造的 adapter 建会话（测试注入 mock transport 时用）。
    pub fn bind(
        adapter: Box<dyn Adapter>,
        config: Value,
        credential: Option<Credentials>,
    ) -> Result<Self, AdapterError> {
        let schema = adapter.config_schema();
        schema::validate_config(&schema, &config)?;
        if let Some(credential) = &credential {
            validate_credential_fields(&schema, credential)?;
        }
        Ok(Self {
            adapter,
            config,
            credential,
        })
    }

    /// 集成 kind。
    pub fn kind(&self) -> &'static str {
        self.adapter.kind()
    }

    /// 底层 adapter（只读）。
    pub fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }

    /// 统一测连。
    pub fn test_connection(&self) -> TestOutcome {
        self.adapter
            .test_connection(&self.config, self.credential.as_ref())
    }

    /// 拉取一页。
    pub fn poll(&self, cursor: Option<&str>) -> Result<PollBatch, AdapterError> {
        self.adapter
            .poll(&self.config, self.credential.as_ref(), cursor)
    }
}

/// 凭据字段必须都在 schema 的 `x-secret` 声明里（拒绝未知字段，避免把敏感值写到错位置）。
pub fn validate_credential_fields(
    schema: &Value,
    credential: &Credentials,
) -> Result<(), AdapterError> {
    let secrets = schema::secret_fields(schema);
    for name in credential.field_names() {
        if !secrets.iter().any(|secret| secret == name) {
            return Err(AdapterError::config(format!(
                "unknown credential field: {name}"
            )));
        }
    }
    Ok(())
}

/// 凭据缺失时的统一失败（`needs_auth`，提示去设置页填 token）。
pub(crate) fn missing_credential(field: &str) -> AdapterError {
    AdapterError::needs_auth(format!(
        "缺少凭据 {field}（ADR-0012：只存引用，运行时注入；请在设置页重新填写）"
    ))
}

/// 取必填凭据字段；缺失/空白 → `needs_auth`（提示去设置页重填）。
pub(crate) fn require_credential<'a>(
    credential: Option<&'a Credentials>,
    field: &str,
) -> Result<&'a str, AdapterError> {
    credential
        .and_then(|credentials| credentials.get(field))
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| missing_credential(field))
}
