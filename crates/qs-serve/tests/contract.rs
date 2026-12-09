//! 契约测试：`contracts/v1/*.json` ↔ 内存桩 API ↔ 注册表，三方对拍。
//!
//! 1. `fixtures_roundtrip_through_stub_api`：按文件/用例顺序把每个请求发给
//!    `api::contract_router`，断言状态码与响应体（exact 键集相同 / subset 允许多键；
//!    `$uuid` `$int` `$ts` `$any` 为占位符）。
//! 2. `registries_match_capabilities_fixture`：注册表与 capabilities fixture 双向相等，
//!    防止 fixture 与代码漂移（契约先行原则）。

use std::collections::BTreeSet;
use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use qs_api::{COMMAND_NAMES, VIEWS};
use qs_core::error::ErrorCode;
use qs_core::version;
use qs_serve::api;
use serde_json::Value;
use tower::ServiceExt;

/// 测试用固定 token（与 `contract_router` 约定一致）。
const TOKEN: &str = "test-token";

/// fixture 文件顺序即执行顺序（有状态用例依赖前序结果，如 undo 幂等）。
const FIXTURES: [&str; 13] = [
    "capabilities",
    "commands",
    "events",
    "ingest",
    "mutations",
    "views",
    "triggers",
    "logs",
    "triage",
    "dispatches",
    "hook",
    "sources",
    "integrations",
];

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/v1")
}

fn load_fixture(name: &str) -> Value {
    let path = fixture_dir().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path:?}: {e}"))
}

/// 契约请求 URI：路径 + JSON query → `?a=b&filter[x]=y` 形式（百分号编码）。
fn build_query(query: &Value) -> String {
    let mut out = String::new();
    if let Some(map) = query.as_object() {
        for (key, value) in map {
            encode_pair(&mut out, key, value);
        }
    }
    out
}

fn encode_pair(out: &mut String, key: &str, value: &Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                encode_pair(out, &format!("{key}[{k}]"), v);
            }
        }
        Value::Array(items) => {
            for item in items {
                encode_pair(out, &format!("{key}[]"), item);
            }
        }
        other => {
            let text = match other {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => other.to_string(),
            };
            if !out.is_empty() {
                out.push('&');
            }
            out.push_str(&percent_encode(key));
            out.push('=');
            out.push_str(&percent_encode(&text));
        }
    }
}

/// 保留非保留字符 `A-Za-z0-9-._~`，其余 %XX（大写）。
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[tokio::test]
async fn fixtures_roundtrip_through_stub_api() {
    let router = api::contract_router(TOKEN);
    let mut total = 0usize;

    for name in FIXTURES {
        let doc = load_fixture(name);
        let cases = doc["cases"].as_array().unwrap_or_else(|| {
            panic!("{name}.json: missing cases array");
        });
        for case in cases {
            total += 1;
            run_case(&router, name, case).await;
        }
    }

    assert!(total >= 40, "用例数过少（{total}），fixture 被误删？");
    println!("contract cases: {total}");
}

async fn run_case(router: &axum::Router, file: &str, case: &Value) {
    let name = case["name"].as_str().unwrap_or("<unnamed>");
    let label = format!("{file}/{name}");
    let req_spec = &case["request"];
    let method = req_spec["method"].as_str().unwrap();
    let path = req_spec["path"].as_str().unwrap();

    let mut uri = path.to_owned();
    let query = build_query(&req_spec["query"]);
    if !query.is_empty() {
        uri.push('?');
        uri.push_str(&query);
    }

    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");

    let headers = req_spec["headers"].as_object().cloned().unwrap_or_default();
    let has_auth = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("authorization"));
    if !has_auth {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    for (key, value) in &headers {
        builder = builder.header(key.as_str(), value.as_str().unwrap());
    }

    let body = match req_spec.get("body") {
        Some(Value::Null) | None => Body::empty(),
        Some(v) => Body::from(serde_json::to_vec(v).unwrap()),
    };
    let request = builder
        .body(body)
        .unwrap_or_else(|e| panic!("{label}: {e}"));

    let response = router
        .clone()
        .oneshot(request)
        .await
        .unwrap_or_else(|e| panic!("{label}: route error {e}"));

    let expected = &case["response"];
    let want_status = expected["status"].as_u64().unwrap() as u16;
    assert_eq!(
        response.status(),
        StatusCode::from_u16(want_status).unwrap(),
        "{label}: status mismatch, body={}",
        read_body_text(response).await
    );
    let text = read_body_text(response).await;

    if let Some(want_text) = expected.get("body_text").and_then(Value::as_str) {
        assert_eq!(text, want_text, "{label}: body_text mismatch");
        return;
    }
    let Some(want_body) = expected.get("body") else {
        return;
    };
    let actual: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{label}: body is not JSON: {e}\n{text}"));

    if case["match"].as_str() == Some("exact") {
        assert!(
            match_exact(&actual, want_body),
            "{label}: exact mismatch\nactual: {actual}\nexpected: {want_body}"
        );
    } else {
        assert!(
            match_subset(&actual, want_body),
            "{label}: subset mismatch\nactual: {actual}\nexpected: {want_body}"
        );
    }
}

async fn read_body_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("utf8 body")
}

/// exact：对象键集必须一致；占位符仍按规则匹配。
fn match_exact(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (_, Value::String(ph)) if ph.starts_with('$') => placeholder(ph, actual),
        (Value::Object(a), Value::Object(e)) => {
            if a.len() != e.len() {
                return false;
            }
            e.iter()
                .all(|(k, v)| a.get(k).map(|av| match_exact(av, v)).unwrap_or(false))
        }
        (Value::Array(a), Value::Array(e)) => {
            a.len() == e.len() && a.iter().zip(e).all(|(av, ev)| match_exact(av, ev))
        }
        _ => actual == expected,
    }
}

/// subset：expected 的每个键都要在 actual 中出现并匹配，actual 可多键。
fn match_subset(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (_, Value::String(ph)) if ph.starts_with('$') => placeholder(ph, actual),
        (Value::Object(a), Value::Object(e)) => e
            .iter()
            .all(|(k, v)| a.get(k).map(|av| match_subset(av, v)).unwrap_or(false)),
        (Value::Array(a), Value::Array(e)) => {
            a.len() == e.len() && a.iter().zip(e).all(|(av, ev)| match_subset(av, ev))
        }
        _ => actual == expected,
    }
}

fn placeholder(ph: &str, actual: &Value) -> bool {
    match ph {
        "$uuid" => actual.as_str().map(is_uuid).unwrap_or(false),
        "$int" => actual.is_i64() || actual.is_u64(),
        "$ts" => actual
            .as_str()
            .map(|s| qs_core::time::parse_ts(s).is_ok())
            .unwrap_or(false),
        "$any" => true,
        _ => false,
    }
}

fn is_uuid(s: &str) -> bool {
    if s.len() != 36 {
        return false;
    }
    s.match_indices('-').map(|(i, _)| i).collect::<Vec<_>>() == vec![8, 13, 18, 23]
        && s.chars().all(|c| c == '-' || c.is_ascii_hexdigit())
}

/// 双向校验：注册表 == capabilities fixture；commands 名 == 注册表；
/// 反例错误码 ∈ 码表；正例版本 ∈ 已知常量。
#[test]
fn registries_match_capabilities_fixture() {
    let caps = load_fixture("capabilities");
    let body = &caps["cases"][0]["response"]["body"];
    assert_eq!(body["version"], version::CAPABILITIES);

    let fixture_list = |key: &str| -> Vec<String> {
        body[key]
            .as_array()
            .unwrap_or_else(|| panic!("capabilities.{key} missing"))
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };

    let views: Vec<String> = VIEWS.iter().map(|v| v.name.to_owned()).collect();
    assert_eq!(fixture_list("views"), views, "views drift");

    let commands: Vec<String> = COMMAND_NAMES.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(fixture_list("commands"), commands, "commands drift");

    let events: Vec<String> = qs_core::events::EVENTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(fixture_list("events"), events, "events drift");

    let ops: Vec<String> = qs_core::ops::OPS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(fixture_list("ops"), ops, "ops drift");

    let codes: Vec<String> = ErrorCode::ALL
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect();
    assert_eq!(fixture_list("error_codes"), codes, "error codes drift");

    assert_eq!(
        fixture_list("formats"),
        vec!["json".to_owned(), "md".to_owned(), "text".to_owned()]
    );

    // commands.json 注册表与 COMMAND_NAMES 双向相等
    let cmds = load_fixture("commands");
    let registry = cmds["cases"][0]["response"]["body"]["commands"]
        .as_array()
        .expect("commands registry array");
    let reg_names: Vec<String> = registry
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(reg_names, commands, "commands fixture registry drift");

    // 每个 fixture 用例：反例 code 合法、正例 version 合法
    let known_versions: BTreeSet<&str> = [
        version::VIEW,
        version::EVENT,
        version::EVENTS,
        version::BATCH,
        version::ITEM,
        version::COMMANDS,
        version::CAPABILITIES,
        version::SUBSCRIPTIONS,
        version::SOURCE_TEST,
        // 集成 poll 的新版本号（ADR-0016；qs-core::version 未收录，故在测试侧登记）。
        "qs.source_poll.v1",
        // 内置集成模板目录（同样在测试侧登记）。
        "qs.integrations.v1",
        version::ERROR,
        version::HEALTH,
    ]
    .into_iter()
    .collect();
    let known_codes: BTreeSet<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();

    for name in FIXTURES {
        let doc = load_fixture(name);
        for case in doc["cases"].as_array().unwrap() {
            let kind = case["kind"].as_str().unwrap_or("positive");
            let response_body = &case["response"]["body"];
            if kind == "negative" {
                let code = response_body["error"]["code"].as_str().unwrap_or_else(|| {
                    panic!("{name}/{}: negative case without error.code", case["name"])
                });
                assert!(
                    known_codes.contains(code),
                    "{name}/{}: unknown error code {code}",
                    case["name"]
                );
            } else if let Some(v) = response_body.get("version").and_then(Value::as_str) {
                assert!(
                    known_versions.contains(v),
                    "{name}/{}: unknown version {v}",
                    case["name"]
                );
            }
        }
    }
}
