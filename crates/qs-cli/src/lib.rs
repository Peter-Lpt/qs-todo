//! `qs` 命令行：子命令由 `/v1/commands` 注册表派生，CLI 不硬编码命令。
//!
//! CLI 不直连数据库，只 HTTP 调 `qs-serve`（ADR-0006 / ADR-0014）。
//! `qs <group> <verb> [key=value ...]` → `POST /v1/commands/{name}`，
//! 输出按 output_schema 渲染（view → text 表格，batch → changes 表格）。

pub mod agent;

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};

/// 连不上服务时的退出码（ADR-0009）。
pub const EXIT_UNREACHABLE: i32 = 7;

/// 一条命令的注册表条目（`/v1/commands` 的 commands[] 原样保留）。
#[derive(Debug, Clone, PartialEq)]
pub struct CommandMeta {
    pub name: String,
    pub scope: String,
    pub args_schema: Value,
    pub output_schema: Value,
}

impl CommandMeta {
    /// 从 `GET /v1/commands` 的响应体解析。
    pub fn list(body: &Value) -> Vec<CommandMeta> {
        body["commands"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(CommandMeta {
                            name: item["name"].as_str()?.to_owned(),
                            scope: item["scope"].as_str().unwrap_or("read").to_owned(),
                            args_schema: item["args_schema"].clone(),
                            output_schema: item["output_schema"].clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 参数白名单（args_schema.properties 的键）；空 = 无白名单。
    pub fn allowed_args(&self) -> Vec<&str> {
        self.args_schema["properties"]
            .as_object()
            .map(|props| props.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// 必填参数（args_schema.required）。
    pub fn required_args(&self) -> Vec<&str> {
        self.args_schema["required"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    fn arg_type(&self, key: &str) -> Option<&str> {
        self.args_schema["properties"][key]["type"].as_str()
    }
}

/// `--help` 文本：子命令集恒等于注册表（新增命令自动出现）。
pub fn help_text(registry: &[CommandMeta]) -> String {
    let mut lines = vec![
        "qs-todo CLI（HTTP 客户端，服务由 qs-serve 提供）".to_owned(),
        String::new(),
        "用法: qs [--server URL] [--token TOKEN] <group> <verb> [key=value ...]".to_owned(),
        "      qs health | qs capabilities".to_owned(),
        String::new(),
        "子命令（由 /v1/commands 注册表派生）:".to_owned(),
    ];
    for command in registry {
        let group = command.name.split_once('.').map_or("", |(g, _)| g);
        let verb = command.name.split_once('.').map_or("", |(_, v)| v);
        let mut args = command.required_args();
        let allowed = command.allowed_args();
        for key in allowed {
            if !args.contains(&key) {
                args.push(key);
            }
        }
        let arg_hint = if args.is_empty() {
            String::new()
        } else {
            format!(" [{}]", args.join(" "))
        };
        lines.push(format!(
            "  qs {group} {verb}{arg_hint}  （{}）",
            command.scope
        ));
    }
    lines.join("\n")
}

/// 解析子命令与参数：`["task","add","title=写周报"]` → (`task.add`, {"title": "写周报"})。
///
/// 命令不硬编码：候选名按 `group.verb` → `group` 顺序匹配注册表；
/// 无 `key=value` 时必须出现的必填参数按注册表顺序取位置参数。
pub fn resolve(
    registry: &[CommandMeta],
    argv: &[String],
) -> std::result::Result<(String, Value), String> {
    if argv.is_empty() {
        return Err("missing subcommand（qs --help 查看可用命令）".to_owned());
    }
    let find = |name: &str| registry.iter().find(|c| c.name == name);
    let (meta, positional_start) = if argv.len() >= 2 {
        let joined = format!("{}.{}", argv[0], argv[1]);
        match find(&joined) {
            Some(meta) => (meta, 2),
            None => match find(&argv[0]) {
                Some(meta) => (meta, 1),
                None => {
                    return Err(format!(
                        "unknown command: {}（qs --help 查看可用命令）",
                        argv[0]
                    ));
                }
            },
        }
    } else {
        match find(&argv[0]) {
            Some(meta) => (meta, 1),
            None => {
                return Err(format!(
                    "unknown command: {}（qs --help 查看可用命令）",
                    argv[0]
                ));
            }
        }
    };

    let mut args = BTreeMap::new();
    let mut positional = Vec::new();
    for token in &argv[positional_start..] {
        if token.starts_with("--") {
            return Err(format!("unknown flag: {token}"));
        }
        match token.split_once('=') {
            Some((key, value)) => {
                let allowed = meta.allowed_args();
                if !allowed.is_empty() && !allowed.contains(&key) {
                    return Err(format!(
                        "unknown argument: {key}（可用: {}）",
                        allowed.join(", ")
                    ));
                }
                args.insert(key.to_owned(), parse_value(meta.arg_type(key), value)?);
            }
            None => positional.push(token.clone()),
        }
    }

    // 位置参数按必填顺序补齐（e.g. `qs task add 写周报` → title）。
    let missing: Vec<&str> = meta
        .required_args()
        .into_iter()
        .filter(|key| !args.contains_key(*key))
        .collect();
    if missing.len() < positional.len() {
        return Err(format!("too many arguments（{}）", positional.join(" ")));
    }
    for (key, value) in missing.into_iter().zip(positional) {
        args.insert(key.to_owned(), parse_value(meta.arg_type(key), &value)?);
    }

    Ok((meta.name.clone(), Value::Object(args.into_iter().collect())))
}

fn parse_value(kind: Option<&str>, raw: &str) -> std::result::Result<Value, String> {
    Ok(match kind {
        Some("integer") => json!(
            raw.parse::<i64>()
                .map_err(|_| format!("expect integer: {raw}"))?
        ),
        Some("number") => json!(
            raw.parse::<f64>()
                .map_err(|_| format!("expect number: {raw}"))?
        ),
        Some("boolean") => json!(
            raw.parse::<bool>()
                .map_err(|_| format!("expect boolean: {raw}"))?
        ),
        _ => Value::String(raw.to_owned()),
    })
}

/// 把视图 JSON（`qs.view.v1`）渲染成对齐表格。
pub fn render_table(body: &Value) -> String {
    let Some(rows) = body["items"].as_array() else {
        return String::new();
    };
    let fields: Vec<String> = rows
        .first()
        .and_then(Value::as_object)
        .map(|row| row.keys().cloned().collect())
        .unwrap_or_default();
    if fields.is_empty() {
        return String::new();
    }
    let mut widths: Vec<usize> = fields.iter().map(|f| f.chars().count()).collect();
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            fields
                .iter()
                .enumerate()
                .map(|(idx, field)| {
                    let cell = display(row.get(field).unwrap_or(&Value::Null));
                    widths[idx] = widths[idx].max(cell.chars().count().min(40));
                    truncate(&cell, 40)
                })
                .collect()
        })
        .collect();

    let header = fields
        .iter()
        .enumerate()
        .map(|(idx, f)| format!("{:width$}", f, width = widths[idx]))
        .collect::<Vec<_>>()
        .join("  ");
    let mut out = vec![header.clone(), "-".repeat(header.chars().count())];
    for row in cells {
        out.push(
            row.iter()
                .enumerate()
                .map(|(idx, cell)| format!("{cell:width$}", width = widths[idx]))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned(),
        );
    }
    if let Some(total) = body["page"]["total"].as_u64() {
        out.push(String::new());
        out.push(format!("total: {total}  rev: {}", display(&body["rev"])));
    }
    out.join("\n")
}

/// 把批次 JSON（`qs.batch.v1`）渲染成 changes 表格。
pub fn render_batch(body: &Value) -> String {
    let Some(changes) = body["changes"].as_array() else {
        return String::new();
    };
    if changes.is_empty() {
        return "(no changes)".to_owned();
    }
    let mut lines = Vec::new();
    for change in changes {
        let fields = change["fields"]
            .as_object()
            .map(|fields| fields.keys().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        lines.push(format!(
            "{} {} {}  [{}]",
            display(&change["seq"]),
            display(&change["op"]),
            display(&change["entity_id"]),
            fields
        ));
    }
    if body["undo_hint"].is_object() {
        lines.push(format!(
            "undo: POST /v1/mutations/{}/undo",
            display(&body["mutation_id"])
                .trim_start_matches('"')
                .trim_end_matches('"')
        ));
    }
    lines.join("\n")
}

fn display(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(v) => v.clone(),
        other => other.to_string(),
    }
}

fn truncate(value: &str, max: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= max {
        value.to_owned()
    } else {
        let mut truncated: String = chars[..max.saturating_sub(1)].iter().collect();
        truncated.push('…');
        truncated
    }
}

/// 输出一次命令响应：view → 表格，batch → changes，其他 → pretty JSON。
pub fn render(body: &Value, output_schema: &Value) -> String {
    let reference = output_schema["$ref"].as_str().unwrap_or_default();
    match (body["version"].as_str().unwrap_or_default(), reference) {
        ("qs.view.v1", _) | (_, "qs.view.v1") => {
            let table = render_table(body);
            if table.is_empty() {
                "(empty)".to_owned()
            } else {
                table
            }
        }
        ("qs.batch.v1", _) | (_, "qs.batch.v1") => render_batch(body),
        _ => serde_json::to_string_pretty(body).unwrap_or_default(),
    }
}

/// 极简 HTTP 客户端：只访问本机 `qs-serve`（无 TLS/超时以外能力）。
pub struct Client {
    base: String,
    token: Option<String>,
}

impl Client {
    pub fn new(server: &str, token: Option<String>) -> Client {
        Client {
            base: server.trim_end_matches('/').to_owned(),
            token,
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
        let url = format!("{}{}", self.base, path);
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .context("build http client")?;
        let mut request = match method {
            "GET" => client.get(&url),
            _ => client
                .post(&url)
                .header("content-type", "application/json")
                .json(&body.unwrap_or_else(|| json!({}))),
        };
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let resp = match request.send() {
            Ok(resp) => resp,
            Err(err) => return Err(anyhow::Error::new(Unreachable(format!("{url}: {err}")))),
        };
        let status = resp.status().as_u16();
        let bytes = resp.bytes().context("read body")?;
        let value: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
        Ok((status, value))
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        let (status, value) = self.request("GET", path, None)?;
        if status == 200 {
            Ok(value)
        } else {
            Err(anyhow!(status_error(&value)))
        }
    }

    /// 取原始文本响应（日报 md 用；错误仍走 JSON 信封）。
    pub fn get_text(&self, path: &str) -> Result<String> {
        let url = format!("{}{}", self.base, path);
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .context("build http client")?;
        let mut request = client.get(&url);
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let resp = match request.send() {
            Ok(resp) => resp,
            Err(err) => return Err(anyhow::Error::new(Unreachable(format!("{url}: {err}")))),
        };
        let status = resp.status().as_u16();
        let bytes = resp.bytes().context("read body")?;
        if status == 200 {
            return String::from_utf8(bytes.to_vec()).context("body is not utf-8");
        }
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
        Err(anyhow!(status_error(&value)))
    }

    pub fn post(&self, path: &str, body: Value) -> Result<Value> {
        let (status, value) = self.request("POST", path, Some(body))?;
        if (200..300).contains(&status) {
            Ok(value)
        } else {
            Err(anyhow!(status_error(&value)))
        }
    }

    pub fn registry(&self) -> Result<Vec<CommandMeta>> {
        let body = self.get("/v1/commands").context("fetch command registry")?;
        Ok(CommandMeta::list(&body))
    }
}

/// 连接失败标记（退出码 7）。
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot reach {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

fn status_error(value: &Value) -> String {
    let code = value["error"]["code"].as_str().unwrap_or("error");
    let message = value["error"]["message"]
        .as_str()
        .unwrap_or("request failed");
    format!("{code}: {message}")
}
