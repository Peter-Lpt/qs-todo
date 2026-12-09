//! 内置集成模板（新建集成页只读目录，issue 6）。
//!
//! 模板是 adapter 注册表的投影：`schema` 直接取 `config_schema()`（与配置页渲染、
//! 保存校验同源），`defaults` 只收集 schema 里显式声明的 `default`，不另写第二份字段定义。

use serde_json::{Map, Value};

use crate::adapter::adapter_for;

/// 新建集成页的一个内置模板（只读：GUI 选中后据此预填表单）。
#[derive(Debug, Clone)]
pub struct Template {
    /// 集成 id，与 `sources.id` 前缀、`integrations/<kind>/` 对齐。
    pub kind: &'static str,
    /// 展示名（中文）。
    pub name: &'static str,
    /// 一句话说明（中文）。
    pub description: &'static str,
    /// 是否 push-only（不自动拉取，靠外部 POST /v1/ingest 推送）。
    pub push_only: bool,
    /// 配置 schema（adapter 的 `config_schema()`，ADR-0012 子集）。
    pub schema: Value,
    /// schema 各 property 的默认值；没有默认值的字段不出现，全无默认则为 `{}`。
    pub defaults: Value,
}

/// 模板元数据（按 `kind` 字典序，GUI 展示顺序稳定）。
const BUILTIN: [(&str, &str, &str, bool); 5] = [
    (
        "gitlab",
        "GitLab",
        "按项目拉取 GitLab issue 成待办（REST v4，可按 opened/closed 过滤）",
        false,
    ),
    (
        "pif",
        "AWS · PIF",
        "本机 CLI 桥接：调用本机 AWS 助手脚本拉 PIF（复用本机登录态，无需填密钥；命令路径走配置或环境变量）",
        false,
    ),
    (
        "wps",
        "WPS 365 · 表格待办",
        "本机 CLI 桥接：用本机 WPS CLI 按链接读多维表格，按列名把行拉成待办（无需填密钥；命令路径走配置或环境变量）",
        false,
    ),
    (
        "zentao",
        "禅道",
        "从执行（execution）拉取 bug/task 成待办（禅道 REST API v1）",
        false,
    ),
    (
        "zentao_bugs",
        "禅道 · 我的 Bug",
        "本机 CLI 桥接：调用本机禅道脚本拉「我的 Bug」（复用本机登录态；命令路径走配置或环境变量）",
        false,
    ),
];

/// 5 个内置模板（`gitlab`/`pif`/`wps`/`zentao`/`zentao_bugs`，按 `kind` 字典序）。
///
/// 每个模板都必须有对应内置 adapter（`builtin_adapters()`）；缺了说明注册表被改漏，
/// 由 `tests/templates.rs` 的断言兜住。
pub fn templates() -> Vec<Template> {
    BUILTIN
        .iter()
        .map(|(kind, name, description, push_only)| {
            let schema = adapter_for(kind)
                .unwrap_or_else(|| panic!("内置模板 {kind} 没有对应 adapter"))
                .config_schema();
            Template {
                kind,
                name,
                description,
                push_only: *push_only,
                defaults: defaults_of(&schema),
                schema,
            }
        })
        .collect()
}

/// 收集 schema properties 里的 `default`：无默认值的字段不出现。
fn defaults_of(schema: &Value) -> Value {
    let mut defaults = Map::new();
    if let Some(properties) = schema["properties"].as_object() {
        for (name, prop) in properties {
            if let Some(default) = prop.get("default") {
                defaults.insert(name.clone(), default.clone());
            }
        }
    }
    Value::Object(defaults)
}
