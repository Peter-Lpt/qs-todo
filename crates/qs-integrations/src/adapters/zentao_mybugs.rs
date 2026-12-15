//! 禅道「我的 Bug」（内置：不再依赖用户 `~/.agents` 下的个人脚本）。
//!
//! 禅道 REST API v1 没有「我的 Bug」全局视图（只有 executions→tasks），所以这里走网页端
//! 的 legacy 登录 + `my&f=work&mode=bug` 列表页，但**实现完全在内置 Rust 里**：
//! - 登录：`GET user&f=login` 拿 `zentaosid` → `GET user&f=refreshRandom` 拿验证码 →
//!   `POST user&f=login&t=json`，密码 = `md5(md5(password) + verifyRand)`（禅道 legacy 规则）；
//! - 列表：`GET index.php?m=my&f=work&mode=bug&type=...`，数据在页面属性
//!   `zui-create-dtable="{...}"` 里（HTML 实体转义后的 JSON），翻页直到 `recTotal`；
//! - 模块名：仅在配置了 `module` 过滤时才额外请求一次产品浏览页解析 `模块ID→名字`。
//!
//! 只读：不写回禅道（ADR-0021 pull-only）。会话 cookie 只在一次 poll 的内存里存在。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};

use super::{
    check_item, classify_status, drop_item, http_timeout, json_id, local_ts, opt_str, transport,
    transport_error,
};
use crate::adapter::{Adapter, require_credential};
use crate::config::{Config, Credentials, clamp, integer_or, require_string, string_or};
use crate::cursor::PageCursor;
use crate::error::{AdapterError, TestOutcome};
use crate::http::{HttpRequest, Transport, encode_component};
use crate::item::{CanonicalItem, DroppedItem, PollBatch};
use crate::md5;
use crate::plugin::Manifest;
use crate::schema;

/// 列表页每页条数（网页端固定 100，和 CLI 脚本一致）。
const PAGE_SIZE: usize = 100;
/// 单批上限。
const MAX_LIMIT: i64 = 500;
/// 默认最多拉取条数。
const DEFAULT_LIMIT: i64 = 100;
/// 防死循环：最多翻 50 页。
const MAX_PAGES: usize = 50;

/// 禅道「我的 Bug」adapter。
#[derive(Default)]
pub struct ZentaoMyBugsAdapter {
    /// 测试注入；`None` 时用进程级共享 reqwest。
    transport: Option<Arc<dyn Transport>>,
}

/// 一次 poll 内的登录会话。
struct Session {
    base: String,
    cookie: String,
}

/// 网页端会校验这几个头（缺 X-Requested-With/Referer 时列表页会回落到登录页）。
fn browser_headers(base: &str) -> Vec<(&'static str, String)> {
    vec![
        ("User-Agent", "Mozilla/5.0".to_owned()),
        ("X-Requested-With", "XMLHttpRequest".to_owned()),
        ("Referer", format!("{base}/index.php?m=user&f=login")),
    ]
}

impl ZentaoMyBugsAdapter {
    /// 生产构造。
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试构造。
    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport: Some(transport),
        }
    }

    /// 配置 schema：唯一事实源是 `integrations/zentao.mybugs/schema.json`。
    pub fn schema() -> Value {
        serde_json::from_str(include_str!(
            "../../../../integrations/zentao.mybugs/schema.json"
        ))
        .expect("schema.json 必须合法")
    }

    fn base_url(config: &Config) -> Result<String, AdapterError> {
        Ok(require_string(config, "base_url")?
            .trim_end_matches('/')
            .to_owned())
    }

    fn timeout(config: &Config) -> Result<std::time::Duration, AdapterError> {
        http_timeout(config)
    }

    /// legacy 登录，返回带 cookie 的会话。
    fn login(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
    ) -> Result<Session, AdapterError> {
        let base = Self::base_url(config)?;
        // account 与 password 都是凭据（schema x-secret），只能从凭据通道取。
        let account = require_credential(credential, "account")?;
        let password = require_credential(credential, "password")?;
        let timeout = Self::timeout(config)?;
        let transport = transport(&self.transport)?;

        // 1) 登录页：拿初始 zentaosid。
        let headers_owned = browser_headers(&base);
        let headers: Vec<(&str, &str)> = headers_owned
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let url = format!("{base}/index.php?m=user&f=login");
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("禅道", error))?;
        if !response.is_success() {
            return Err(classify_status("禅道", response.status));
        }
        let mut cookie = cookie_value(&response, "zentaosid")
            .ok_or_else(|| AdapterError::config("禅道登录页没有下发 zentaosid cookie"))?;

        // 2) 验证码（refreshRandom 返回随机数，登录时作为 verifyRand）。
        let url = format!("{base}/index.php?m=user&f=refreshRandom");
        let cookie_header = format!("zentaosid={cookie}");
        let mut headers = headers;
        headers.push(("Cookie", cookie_header.as_str()));
        let response = transport
            .get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            )
            .map_err(|error| transport_error("禅道", error))?;
        if !response.is_success() {
            return Err(classify_status("禅道", response.status));
        }
        let verify_rand = first_digits(&response.body)
            .ok_or_else(|| AdapterError::config("禅道 refreshRandom 没有返回验证码"))?;
        if let Some(updated) = cookie_value(&response, "zentaosid") {
            cookie = updated;
        }

        // 3) 登录：password = md5(md5(password) + verifyRand)。
        let password_hash = md5::hex(format!("{}{}", md5::hex(password), verify_rand));
        let body = form_encode(&[
            ("account", account),
            ("password", password_hash.as_str()),
            ("verifyRand", verify_rand.as_str()),
            ("keepLogin", "0"),
        ]);
        let url = format!("{base}/index.php?m=user&f=login&t=json");
        let cookie_header = format!("zentaosid={cookie}");
        let mut headers = headers_owned
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        headers.push(("Cookie", cookie_header.as_str()));
        let response = transport
            .post(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                &body,
                timeout,
            )
            .map_err(|error| transport_error("禅道", error))?;
        if !response.is_success() {
            return Err(classify_status("禅道", response.status));
        }
        if !response.body.contains("success") {
            return Err(AdapterError::needs_auth(
                "禅道登录失败：账号或密码错误（检查凭据里的 password）",
            ));
        }
        if let Some(updated) = cookie_value(&response, "zentaosid") {
            cookie = updated;
        }
        Ok(Session { base, cookie })
    }

    /// 拉取指定口径的 Bug 列表（自动翻页 + 可选模块过滤）。
    fn fetch(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        limit: i64,
    ) -> Result<(Session, Vec<Value>), AdapterError> {
        schema::validate_config(&Self::schema(), config)?;
        let session = self.login(config, credential)?;
        let timeout = Self::timeout(config)?;
        let transport = transport(&self.transport)?;
        let bug_type = string_or(config, "type", "assignedTo");
        let per_page_num = clamp(limit, 1, PAGE_SIZE as i64) as usize;
        let per_page = per_page_num.to_string();

        let mut rows: Vec<Value> = Vec::new();
        let mut total: usize = 0;
        let mut page = 1usize;
        loop {
            let url = format!(
                "{}/index.php?m=my&f=work&mode=bug&type={}&param=0&orderBy=id_desc&recTotal={}&recPerPage={}&pageID={}",
                session.base,
                encode_component(&bug_type),
                total,
                per_page,
                page
            );
            let cookie_header = format!("zentaosid={}", session.cookie);
            let browser = browser_headers(&session.base);
            let mut headers: Vec<(&str, &str)> = browser
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            headers.push(("Cookie", cookie_header.as_str()));
            let response = transport
                .get(
                    &HttpRequest {
                        url: &url,
                        headers: &headers,
                    },
                    timeout,
                )
                .map_err(|error| transport_error("禅道", error))?;
            if !response.is_success() {
                return Err(classify_status("禅道", response.status));
            }
            let page_rows = parse_bugs(&response.body)?;
            if total == 0 {
                total = parse_rec_total(&response.body).unwrap_or(0);
            }
            if page_rows.is_empty() {
                break;
            }
            let page_len = page_rows.len();
            rows.extend(page_rows);
            if total > 0 && rows.len() >= total {
                break;
            }
            if page_len < per_page_num {
                break;
            }
            page += 1;
            if page > MAX_PAGES {
                break;
            }
        }

        if let Some(keyword) = opt_str(config, "module") {
            let names = self.module_names(&session, config, &transport, timeout, &rows)?;
            rows.retain(|bug| match bug.get("module").and_then(json_id) {
                Some(module_id) => {
                    module_id == keyword
                        || names
                            .get(&module_id)
                            .is_some_and(|name| name.contains(&keyword))
                }
                None => false,
            });
        }
        if rows.len() > limit as usize {
            rows.truncate(limit as usize);
        }
        Ok((session, rows))
    }

    /// 解析产品模块 `ID→名字`（只在配置 module 过滤时调用）。
    fn module_names(
        &self,
        session: &Session,
        _config: &Config,
        transport: &Arc<dyn Transport>,
        timeout: std::time::Duration,
        rows: &[Value],
    ) -> Result<BTreeMap<String, String>, AdapterError> {
        let mut products: Vec<String> = rows
            .iter()
            .filter_map(|bug| bug.get("product").and_then(json_id))
            .collect();
        products.sort();
        products.dedup();
        let mut names = BTreeMap::new();
        for product in products.into_iter().take(5) {
            let url = format!(
                "{}/index.php?m=bug&f=browse&productID={}&branch=0&moduleID=0",
                session.base, product
            );
            let cookie_header = format!("zentaosid={}", session.cookie);
            let browser = browser_headers(&session.base);
            let mut headers: Vec<(&str, &str)> = browser
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            headers.push(("Cookie", cookie_header.as_str()));
            let response = transport
                .get(
                    &HttpRequest {
                        url: &url,
                        headers: &headers,
                    },
                    timeout,
                )
                .map_err(|error| transport_error("禅道", error))?;
            if !response.is_success() {
                continue;
            }
            for (id, name) in parse_module_pairs(&response.body) {
                names.insert(id, name);
            }
        }
        Ok(names)
    }
}

impl Adapter for ZentaoMyBugsAdapter {
    fn manifest(&self) -> Manifest {
        crate::plugin::Manifest::builtin(
            "zentao.mybugs",
            "禅道「我的 Bug」",
            "zentao_mybugs",
            Self::schema(),
        )
        .with_description("内置禅道网页端登录：拉取「我的 Bug」（指派/创建/解决/关闭）")
        .with_status_map(&[
            ("active", "open"),
            ("resolved", "closed"),
            ("closed", "closed"),
        ])
    }

    fn test_connection(&self, config: &Config, credential: Option<&Credentials>) -> TestOutcome {
        let started = Instant::now();
        match self.login(config, credential) {
            Ok(session) => TestOutcome::ok(
                started.elapsed().as_millis() as u64,
                format!("禅道登录成功（{}）", session.base),
            ),
            Err(error) => TestOutcome::failed(started.elapsed().as_millis() as u64, error),
        }
    }

    fn poll(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        cursor: Option<&str>,
    ) -> Result<PollBatch, AdapterError> {
        let limit = clamp(integer_or(config, "limit", DEFAULT_LIMIT)?, 1, MAX_LIMIT);
        let (session, rows) = self.fetch(config, credential, limit)?;
        let base_url = session.base;

        let mut batch = PollBatch::default();
        let mut seen = Vec::with_capacity(rows.len());
        for bug in &rows {
            if let Some(updated) = bug_timestamp(bug).as_deref().and_then(local_ts) {
                seen.push(updated);
            }
            match map_bug(bug, Some(&base_url)) {
                Ok(item) => match check_item(&item) {
                    Ok(()) => batch.items.push(item),
                    Err(dropped) => batch.dropped.push(dropped),
                },
                Err(dropped) => batch.dropped.push(dropped),
            }
        }

        // 网页端没有服务端增量参数：每轮返回当前列表，靠 cursor 水位做幂等与后续增量。
        let mut cursor = PageCursor::decode(cursor);
        cursor.advance(false, &seen);
        batch.next_cursor = Some(cursor.encode());
        Ok(batch)
    }

    /// 按 bugID 回查详情：列表只返回「当前指派给我」的条目，已解决/已关闭的 Bug
    /// 会从列表消失，本地待办就永远等不到写回。详情接口 `&t=json` 的 data 里是完整 Bug。
    fn refresh(
        &self,
        config: &Config,
        credential: Option<&Credentials>,
        external_ids: &[String],
    ) -> Result<Vec<CanonicalItem>, AdapterError> {
        if external_ids.is_empty() {
            return Ok(Vec::new());
        }
        schema::validate_config(&Self::schema(), config)?;
        let session = self.login(config, credential)?;
        let timeout = Self::timeout(config)?;
        let transport = transport(&self.transport)?;
        let cookie_header = format!("zentaosid={}", session.cookie);
        let browser = browser_headers(&session.base);
        let mut items = Vec::with_capacity(external_ids.len());
        let mut failed = 0usize;
        for external_id in external_ids {
            let url = format!(
                "{}/index.php?m=bug&f=view&bugID={}&t=json",
                session.base,
                encode_component(external_id)
            );
            let mut headers: Vec<(&str, &str)> = browser
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            headers.push(("Cookie", cookie_header.as_str()));
            let Ok(response) = transport.get(
                &HttpRequest {
                    url: &url,
                    headers: &headers,
                },
                timeout,
            ) else {
                failed += 1;
                continue;
            };
            if !response.is_success() {
                failed += 1;
                continue;
            }
            let Ok(bug) = parse_bug_detail(&response.body) else {
                failed += 1;
                continue;
            };
            match map_bug(&bug, Some(&session.base)) {
                Ok(item) if check_item(&item).is_ok() => items.push(item),
                _ => failed += 1,
            }
        }
        // 单条失败不拖垮整轮（详情可能刚好被删/无权限）；全失败才报可重试。
        if failed == external_ids.len() {
            return Err(AdapterError::retryable(format!(
                "禅道详情回查失败（{failed}/{}）",
                external_ids.len()
            )));
        }
        Ok(items)
    }
}

/// 详情页 `&t=json`：`{"status":"success","data":"<再包一层 JSON 的字符串>"}`。
fn parse_bug_detail(body: &str) -> Result<Value, AdapterError> {
    let envelope: Value = serde_json::from_str(body)
        .map_err(|error| AdapterError::config(format!("禅道详情不是合法 JSON：{error}")))?;
    if envelope.get("status").and_then(Value::as_str) != Some("success") {
        return Err(AdapterError::config("禅道详情返回非 success"));
    }
    let data = match envelope.get("data") {
        Some(Value::String(text)) => serde_json::from_str(text).map_err(|error| {
            AdapterError::config(format!("禅道详情 data 不是合法 JSON：{error}"))
        })?,
        Some(value) if value.is_object() => value.clone(),
        _ => return Err(AdapterError::config("禅道详情缺少 data")),
    };
    data.get("bug")
        .filter(|bug| bug.is_object())
        .cloned()
        .ok_or_else(|| AdapterError::config("禅道详情缺少 bug"))
}

/// Bug 的源更新时间：`lastEditedDate` → `assignedDate` → `openedDate`。
fn bug_timestamp(bug: &Value) -> Option<String> {
    ["lastEditedDate", "assignedDate", "openedDate"]
        .iter()
        .find_map(|field| opt_str(bug, field))
}

/// 单条 Bug → canonical item；缺 id/标题进 `dropped`。
fn map_bug(bug: &Value, base_url: Option<&str>) -> Result<CanonicalItem, DroppedItem> {
    let Some(id) = bug.get("id").and_then(json_id) else {
        return Err(drop_item("?", "id"));
    };
    let Some(title) = opt_str(bug, "title") else {
        return Err(drop_item(id, "title"));
    };
    let mut item = CanonicalItem::new(id.clone(), "bug", title);
    item.summary = opt_str(bug, "steps");
    item.status = opt_str(bug, "status");
    item.priority = bug.get("pri").and_then(json_id);
    item.actor = opt_str(bug, "assignedTo").or_else(|| opt_str(bug, "openedBy"));
    item.due_at = opt_str(bug, "deadline").as_deref().and_then(local_ts);
    item.url = base_url.map(|base| {
        format!(
            "{}/index.php?m=bug&f=view&bugID={id}",
            base.trim_end_matches('/')
        )
    });
    item.source_updated_at = bug_timestamp(bug).as_deref().and_then(local_ts);
    item.ext = json!({
        "product": bug.get("product").cloned().unwrap_or(Value::Null),
        "productName": bug.get("productName").cloned().unwrap_or(Value::Null),
        "module": bug.get("module").cloned().unwrap_or(Value::Null),
        "severity": bug.get("severity").cloned().unwrap_or(Value::Null),
        "status": bug.get("status").cloned().unwrap_or(Value::Null),
        "type": bug.get("type").cloned().unwrap_or(Value::Null),
        "pri": bug.get("pri").cloned().unwrap_or(Value::Null),
        "deadline": bug.get("deadline").cloned().unwrap_or(Value::Null),
        "assignedTo": bug.get("assignedTo").cloned().unwrap_or(Value::Null),
        "openedBy": bug.get("openedBy").cloned().unwrap_or(Value::Null),
        "openedDate": bug.get("openedDate").cloned().unwrap_or(Value::Null),
        "lastEditedDate": bug.get("lastEditedDate").cloned().unwrap_or(Value::Null),
    });
    item.raw = bug.clone();
    Ok(item)
}

/// 从列表页 HTML 提取 Bug 数组。
fn parse_bugs(html: &str) -> Result<Vec<Value>, AdapterError> {
    let attribute = attribute_value(html, "zui-create-dtable=\"").ok_or_else(|| {
        AdapterError::config("页面里没有找到 Bug 列表属性（未登录或禅道版本差异）")
    })?;
    let decoded = html_unescape(attribute);
    let data = extract_data_array(&decoded)
        .ok_or_else(|| AdapterError::config("Bug 列表属性里没有 data 数组（禅道版本差异）"))?;
    serde_json::from_str::<Vec<Value>>(data)
        .map_err(|error| AdapterError::config(format!("Bug data 不是合法 JSON：{error}")))
}

/// 取 `recTotal=数字`（分页总数）。
fn parse_rec_total(html: &str) -> Option<usize> {
    let index = html.find("recTotal=")? + "recTotal=".len();
    let digits: String = html[index..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 解析模块树里的 `"key":"<id>","text":"<name>"` 对。
fn parse_module_pairs(html: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut rest = html;
    while let Some(index) = rest.find("\"key\":\"") {
        let after_key = &rest[index + "\"key\":\"".len()..];
        let Some(quote) = after_key.find('"') else {
            break;
        };
        let key = &after_key[..quote];
        let after_key = &after_key[quote + 1..];
        let Some(text_index) = after_key.find("\"text\":\"") else {
            rest = after_key;
            continue;
        };
        let after_text = &after_key[text_index + "\"text\":\"".len()..];
        let Some(quote) = after_text.find('"') else {
            break;
        };
        let text = &after_text[..quote];
        if key.chars().all(|c| c.is_ascii_digit()) {
            pairs.push((key.to_owned(), html_unescape(text)));
        }
        rest = &after_text[quote + 1..];
    }
    pairs
}

/// 取 HTML 属性值（属性用双引号包裹；值内部的引号已转义成实体）。
fn attribute_value<'a>(html: &'a str, needle: &str) -> Option<&'a str> {
    let index = html.find(needle)? + needle.len();
    let rest = &html[index..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// 找 `"data"` 后的数组并做括号匹配（字符串里的括号不算）。
fn extract_data_array(text: &str) -> Option<&str> {
    let data_index = text.find("\"data\"")?;
    let colon = text[data_index..].find(':')? + data_index;
    let start = text[colon..].find('[')? + colon;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..start + offset + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 最小 HTML 实体反转义（DTable 属性里常见这些）。
fn html_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// 从响应头取指定 cookie 的值（同名头用换行保存）。
fn cookie_value(response: &crate::http::HttpResponse, name: &str) -> Option<String> {
    let header = response.header("set-cookie")?;
    for line in header.split('\n') {
        for pair in line.split(';') {
            let pair = pair.trim();
            if let Some(value) = pair.strip_prefix(&format!("{name}="))
                && !value.is_empty()
            {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// 取响应体里第一段连续数字。
fn first_digits(body: &str) -> Option<String> {
    let start = body.find(|c: char| c.is_ascii_digit())?;
    let digits: String = body[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// 表单编码（application/x-www-form-urlencoded）。
fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", encode_component(name), encode_component(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "id": 73383,
            "title": "修改任务截止日期",
            "product": 9,
            "productName": "示例产品",
            "module": 1203,
            "severity": 3,
            "pri": 3,
            "type": "codeerror",
            "status": "active",
            "assignedTo": "user-a",
            "openedBy": "user-b",
            "openedDate": "2026-12-09 09:48:18",
            "assignedDate": "2026-12-09 09:48:18",
            "lastEditedDate": "",
            "deadline": "2026-12-20"
        })
    }

    #[test]
    fn maps_bug_fields_and_url() {
        let item = map_bug(&sample(), Some("http://zentao.example.com/zentao/")).expect("item");
        assert_eq!(item.external_id, "73383");
        assert_eq!(item.kind, "bug");
        assert_eq!(item.status.as_deref(), Some("active"));
        assert_eq!(item.priority.as_deref(), Some("3"));
        assert_eq!(item.actor.as_deref(), Some("user-a"));
        assert_eq!(item.due_at.as_deref(), Some("2026-12-20T00:00:00.000Z"));
        assert_eq!(
            item.source_updated_at.as_deref(),
            Some("2026-12-09T09:48:18.000Z")
        );
        assert_eq!(
            item.url.as_deref(),
            Some("http://zentao.example.com/zentao/index.php?m=bug&f=view&bugID=73383")
        );
    }

    #[test]
    fn missing_title_is_dropped() {
        let mut bug = sample();
        bug["title"] = json!("  ");
        assert_eq!(
            map_bug(&bug, None).expect_err("drop").reason,
            "schema:title"
        );
    }

    #[test]
    fn parses_dtable_attribute_with_entities() {
        let html = r#"<div class="x" zui-create-dtable="{&quot;data&quot;:[{&quot;id&quot;:1,&quot;title&quot;:&quot;报bug&quot;}],&quot;recTotal&quot;:3}"></div>"#;
        let bugs = parse_bugs(html).expect("parse");
        assert_eq!(bugs.len(), 1);
        assert_eq!(bugs[0]["title"], json!("报bug"));
        assert_eq!(
            parse_rec_total(r#"<a href="?recTotal=3&pageID=1">"#),
            Some(3)
        );
    }

    #[test]
    fn rejects_missing_dtable() {
        let error = parse_bugs("<html>登录</html>").expect_err("no dtable");
        assert_eq!(error.kind, crate::error::FailureKind::Config);
    }

    #[test]
    fn extracts_data_array_ignoring_brackets_in_strings() {
        let text = r#"{"data":[{"title":"a]b"}],"x":1}"#;
        assert_eq!(extract_data_array(text), Some(r#"[{"title":"a]b"}]"#));
    }

    #[test]
    fn parses_module_pairs() {
        let html = r#"{"key":"1203","text":"支付模块"},{"key":"1204","text":"订单"}"#;
        let pairs = parse_module_pairs(html);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ("1203".to_owned(), "支付模块".to_owned()));
    }

    #[test]
    fn parses_detail_envelope_and_maps_closed_bug() {
        let bug = sample();
        let envelope = json!({
            "status": "success",
            "data": json!({ "bug": bug }).to_string(),
        });
        let parsed = parse_bug_detail(&envelope.to_string()).expect("detail");
        assert_eq!(parsed["id"], json!(73383));
        let item = map_bug(&parsed, None).expect("item");
        assert_eq!(item.external_id, "73383");
        assert_eq!(item.status.as_deref(), Some("active"));
    }

    #[test]
    fn rejects_detail_without_bug() {
        let envelope = json!({ "status": "success", "data": "{}" });
        let error = parse_bug_detail(&envelope.to_string()).expect_err("no bug");
        assert_eq!(error.kind, crate::error::FailureKind::Config);
    }

    #[test]
    fn login_reads_account_from_credentials_not_config() {
        let adapter = ZentaoMyBugsAdapter::new();
        let error = match adapter.login(&json!({ "base_url": "http://zentao.test" }), None) {
            Ok(_) => panic!("没有凭据必须失败"),
            Err(error) => error,
        };
        assert_eq!(error.kind, crate::error::FailureKind::NeedsAuth);
        assert!(error.message.contains("account"), "{}", error.message);
    }
}
