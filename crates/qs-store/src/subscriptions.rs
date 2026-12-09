//! webhook 订阅（ADR-0003）：只存订阅（url + 事件名 + secret 引用），投递不在本层。
//!
//! `secret_ref` 按 ADR-0008 只存引用不存明文；本地 v1 以 `local` 表示「密钥在本机配置」。

use rusqlite::params;
use serde_json::{Value, json};

use crate::{Db, Result};

/// 新建订阅；返回响应体（`qs.subscriptions.v1`）。
pub fn create(qs: &Db, url: &str, events: &[String], secret_ref: Option<&str>) -> Result<Value> {
    let id = qs_core::new_id().to_string();
    let now = qs_core::now_ts();
    let events_json = serde_json::to_string(events).unwrap_or_else(|_| "[]".to_owned());
    qs.conn().execute(
        "INSERT INTO subscriptions (id, rev, url, events, secret_ref, created_at, updated_at)
         VALUES (?1, 1, ?2, ?3, ?4, ?5, ?5)",
        params![id, url, events_json, secret_ref, now],
    )?;
    Ok(json!({
        "version": "qs.subscriptions.v1",
        "id": id,
        "url": url,
        "events": events,
        "secret_set": secret_ref.is_some(),
        "created_at": now,
    }))
}
