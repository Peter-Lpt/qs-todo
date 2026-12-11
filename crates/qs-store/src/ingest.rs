//! ingest 落库（ADR-0011）：canonical item 幂等写入、staleness 丢弃、cursor 补写。
//!
//! 去重键固定 `(source, external_id)`；一次 ingest = 一个幂等批次（`mutation_id` 必填）。
//! cursor 在 local.db，与 items 不同库，提交后单独补写，安全性由批次幂等兜底。

use rusqlite::params;
use serde_json::{Map, Value, json};

use qs_core::error::{ErrorCode, QsError};
use qs_core::time::{format_ts, parse_ts};

use crate::{Db, Result, StoreError};

/// 单批 item 上限（ADR-0011 §7）。
pub const MAX_ITEMS: usize = 500;
/// 请求体上限（2 MiB）。
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

/// ingest 请求信封（已由 qs-serve 解析 JSON）。
#[derive(Debug, Clone)]
pub struct IngestRequest {
    /// 幂等键（必填）。
    pub mutation_id: String,
    /// 源 id（必须在 local.db.sources 注册）。
    pub source: String,
    /// 源游标（写 local.db.cursors）。
    pub cursor: Option<String>,
    /// canonical item 列表。
    pub items: Vec<Value>,
    /// 调用方自报丢弃项（原样并入响应）。
    pub client_dropped: Vec<Value>,
}

/// 单条丢弃原因。
#[derive(Debug, Clone)]
pub struct Dropped {
    /// 源侧条目 id。
    pub external_id: String,
    /// `stale` / `schema:<field>` / `source_mismatch`。
    pub reason: String,
}

impl Dropped {
    fn to_json(&self) -> Value {
        json!({ "external_id": self.external_id, "reason": self.reason })
    }
}

/// ingest 结果。
#[derive(Debug, Clone)]
pub struct IngestOutcome {
    /// 批次 id。
    pub mutation_id: String,
    /// 新建条数。
    pub created: u64,
    /// 更新条数。
    pub updated: u64,
    /// 无变化跳过条数。
    pub skipped: u64,
    /// 丢弃明细。
    pub dropped: Vec<Dropped>,
    /// cursor 是否已补写。
    pub cursor_saved: bool,
    /// 本批新建/更新的 item id（内部用：自动评估触发器，不进 HTTP 响应）。
    pub item_ids: Vec<String>,
}

impl IngestOutcome {
    /// 响应体（`qs.batch.v1` + applied/dropped/cursor_saved）。
    pub fn to_json(&self) -> Value {
        json!({
            "version": "qs.batch.v1",
            "mutation_id": self.mutation_id,
            "applied": {
                "created": self.created,
                "updated": self.updated,
                "skipped": self.skipped,
            },
            "dropped": self.dropped.iter().map(Dropped::to_json).collect::<Vec<_>>(),
            "cursor_saved": self.cursor_saved,
        })
    }
}

/// 单条 item 的落库结果。
enum ItemOutcome {
    Created { id: String, fields: Value },
    Updated { id: String, fields: Value },
    Skipped,
    Dropped(String),
}

/// 执行一次 ingest（幂等：同 `mutation_id` 重放返回首次结果）。
pub fn apply(qs: &Db, local: &Db, req: &IngestRequest) -> Result<IngestOutcome> {
    if req.mutation_id.trim().is_empty() {
        return Err(StoreError::Core(QsError::new(
            ErrorCode::MissingMutationId,
            "ingest requires client mutation_id for idempotent retry",
        )));
    }
    if !source_exists(local, &req.source)? {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::SourceNotConfigured,
            format!("source not registered: {}", req.source),
            json!({ "source": req.source }),
        )));
    }
    if req.items.len() > MAX_ITEMS {
        return Err(batch_too_large());
    }
    let body_bytes: usize = req.items.iter().map(|i| i.to_string().len()).sum();
    if body_bytes > MAX_BYTES {
        return Err(batch_too_large());
    }
    if let Some(stored) = replay(qs, &req.mutation_id)? {
        return Ok(stored);
    }
    let now = qs_core::now_ts();
    let tx = qs.conn().unchecked_transaction()?;
    tx.execute(
        "INSERT INTO mutations (id, kind, request, result, created_at, applied_at)
         VALUES (?1, 'ingest', ?2, '{}', ?3, ?3)",
        params![req.mutation_id, canonical_request(req), now],
    )?;
    let mut outcome = IngestOutcome {
        mutation_id: req.mutation_id.clone(),
        created: 0,
        updated: 0,
        skipped: 0,
        dropped: req
            .client_dropped
            .iter()
            .map(|d| Dropped {
                external_id: d["external_id"].as_str().unwrap_or("").to_owned(),
                reason: d["reason"].as_str().unwrap_or("").to_owned(),
            })
            .collect(),
        cursor_saved: false,
        item_ids: Vec::new(),
    };
    for raw in &req.items {
        match upsert_item(&tx, &req.source, raw, &now)? {
            ItemOutcome::Created { id, fields } => {
                outcome.created += 1;
                write_change(&tx, &req.mutation_id, "item.created", &id, &fields, &now)?;
                outcome.item_ids.push(id);
            }
            ItemOutcome::Updated { id, fields } => {
                outcome.updated += 1;
                write_change(&tx, &req.mutation_id, "item.updated", &id, &fields, &now)?;
                outcome.item_ids.push(id);
            }
            ItemOutcome::Skipped => outcome.skipped += 1,
            ItemOutcome::Dropped(reason) => outcome.dropped.push(Dropped {
                external_id: raw
                    .get("external_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                reason,
            }),
        }
    }
    // 自动闭环：本次写入的条目直接进入触发器评估（dry_run/冷却在 auto_fire 内处理）。
    crate::mutation::auto_fire_after_ingest(&tx, &req.mutation_id, &outcome.item_ids, &now)
        .map_err(StoreError::Core)?;
    let result = outcome.to_json();
    tx.execute(
        "UPDATE mutations SET result = ?1 WHERE id = ?2",
        params![result.to_string(), req.mutation_id],
    )?;
    tx.commit()?;
    if let Some(cursor) = &req.cursor
        && write_cursor(local, &req.source, cursor)?
    {
        outcome.cursor_saved = true;
    }
    Ok(outcome)
}

fn batch_too_large() -> StoreError {
    StoreError::Core(QsError::with_details(
        ErrorCode::BatchTooLarge,
        "ingest batch exceeds 500 items or 2MiB",
        json!({ "max_items": MAX_ITEMS, "max_bytes": MAX_BYTES }),
    ))
}

/// 幂等重放：同批次 id 已存在 → 反序列化首次结果。
fn replay(qs: &Db, mutation_id: &str) -> Result<Option<IngestOutcome>> {
    let stored: Option<String> = qs
        .conn()
        .query_row(
            "SELECT result FROM mutations WHERE id = ?1 AND kind = 'ingest'",
            [mutation_id],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let Some(result) = stored else {
        return Ok(None);
    };
    let value: Value = serde_json::from_str(&result).unwrap_or(Value::Null);
    Ok(Some(IngestOutcome {
        mutation_id: mutation_id.to_owned(),
        created: value["applied"]["created"].as_u64().unwrap_or(0),
        updated: value["applied"]["updated"].as_u64().unwrap_or(0),
        skipped: value["applied"]["skipped"].as_u64().unwrap_or(0),
        dropped: value["dropped"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|d| Dropped {
                        external_id: d["external_id"].as_str().unwrap_or("").to_owned(),
                        reason: d["reason"].as_str().unwrap_or("").to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        cursor_saved: value["cursor_saved"].as_bool().unwrap_or(false),
        item_ids: Vec::new(),
    }))
}

/// 校验并 upsert 一条 canonical item（ADR-0025：双状态轴 + 内容指纹）。
///
/// - `items.status`（本地收件箱态）只由 triage/已读写，这里不碰；
/// - 外部状态拆成 `external_status`（原样）与 `external_state`（封闭枚举）；
/// - `content_hash` 相同的重复拉取直接 skip，不产 changes；
/// - 时间落后但状态变了的旧快照只更新状态字段，不覆盖正文（对账依赖状态）。
fn upsert_item(
    tx: &rusqlite::Transaction<'_>,
    source: &str,
    raw: &Value,
    now: &str,
) -> Result<ItemOutcome> {
    let Some(external_id) = raw.get("external_id").and_then(Value::as_str) else {
        return Ok(ItemOutcome::Dropped("schema:external_id".to_owned()));
    };
    if external_id.is_empty() {
        return Ok(ItemOutcome::Dropped("schema:external_id".to_owned()));
    }
    for required in ["kind", "title"] {
        if raw.get(required).and_then(Value::as_str).is_none() {
            return Ok(ItemOutcome::Dropped(format!("schema:{required}")));
        }
    }
    if let Some(item_source) = raw.get("source").and_then(Value::as_str)
        && item_source != source
    {
        return Ok(ItemOutcome::Dropped("source_mismatch".to_owned()));
    }
    let Some(received_at) = raw
        .get("received_at")
        .and_then(Value::as_str)
        .and_then(|s| parse_ts(s).ok())
    else {
        return Ok(ItemOutcome::Dropped("schema:received_at".to_owned()));
    };
    let received_at = format_ts(received_at);
    let source_updated_at = raw
        .get("source_updated_at")
        .and_then(Value::as_str)
        .map(|s| parse_ts(s).map(format_ts))
        .transpose()
        .ok()
        .flatten();

    let mut stmt = tx.prepare(
        "SELECT id, rev, source_updated_at, external_status, external_state, content_hash
         FROM items WHERE source_id = ?1 AND external_id = ?2",
    )?;
    #[allow(clippy::type_complexity)]
    let existing: Option<(
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = stmt
        .query_row(params![source, external_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .ok();
    drop(stmt);

    let title = raw["title"].as_str().unwrap_or_default().to_owned();
    let kind = raw["kind"].as_str().unwrap_or_default().to_owned();
    let summary = raw
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let url = raw.get("url").and_then(Value::as_str).map(str::to_owned);
    // 源侧原始状态：原样保存，不解释。
    let external_status = raw.get("status").and_then(Value::as_str).map(str::to_owned);
    // canonical 外部状态：合法值直接用，缺省/非法归 other（不猜）。
    let external_state = raw
        .get("state")
        .and_then(Value::as_str)
        .filter(|state| qs_core::status::valid_external_state(state))
        .unwrap_or("other")
        .to_owned();
    let priority = raw
        .get("priority")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let due_at = raw
        .get("due_at")
        .and_then(Value::as_str)
        .map(|s| parse_ts(s).map(format_ts))
        .transpose()
        .ok()
        .flatten();
    let actor = raw.get("actor").and_then(Value::as_str).map(str::to_owned);
    let tags = raw
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| Value::Array(tags.clone()).to_string());
    let group_hint = raw
        .get("group_hint")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let ext = raw
        .get("ext")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
        .to_string();
    let raw_json = raw.to_string();
    let content_hash = qs_core::stable_hash(
        &json!({
            "kind": kind,
            "title": title,
            "summary": summary,
            "url": url,
            "priority": priority,
            "due_at": due_at,
            "actor": actor,
            "tags": tags,
            "group_hint": group_hint,
            "external_status": external_status,
            "external_state": external_state,
        })
        .to_string(),
    );

    let fields = json!({
        "kind": {"was": null, "now": kind},
        "title": {"was": null, "now": title},
        "status": {"was": null, "now": "new"},
        "received_at": {"was": null, "now": received_at},
    });

    match existing {
        None => {
            let id = qs_core::new_id().to_string();
            tx.execute(
                "INSERT INTO items (id, rev, source_id, external_id, kind, title, summary, url, raw, status,
                                    unread, priority, due_at, actor, tags, source_updated_at, group_hint,
                                    ext, received_at, external_status, external_state, external_updated_at,
                                    content_hash, created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'new', 1, ?9, ?10, ?11, ?12, ?13, ?14,
                         ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?21)",
                params![
                    id,
                    source,
                    external_id,
                    kind,
                    title,
                    summary,
                    url,
                    raw_json,
                    priority,
                    due_at,
                    actor,
                    tags,
                    source_updated_at,
                    group_hint,
                    ext,
                    received_at,
                    external_status,
                    external_state,
                    source_updated_at,
                    content_hash,
                    now
                ],
            )?;
            Ok(ItemOutcome::Created { id, fields })
        }
        Some((id, rev, stored_updated_at, stored_status, stored_state, stored_hash)) => {
            if stored_hash.as_deref() == Some(content_hash.as_str()) {
                // 内容没变：只有外部状态变了才写（reconcile 依赖它），否则真 skip。
                if stored_state.as_deref() != Some(external_state.as_str())
                    || stored_status.as_deref() != external_status.as_deref()
                {
                    tx.execute(
                        "UPDATE items SET rev = ?1, external_status = ?2, external_state = ?3,
                                external_updated_at = ?4, content_hash = ?5, updated_at = ?6
                         WHERE id = ?7",
                        params![
                            rev + 1,
                            external_status,
                            external_state,
                            source_updated_at,
                            content_hash,
                            now,
                            id
                        ],
                    )?;
                    return Ok(ItemOutcome::Updated {
                        id,
                        fields: json!({
                            "external_status": {"was": stored_status, "now": external_status},
                            "external_state": {"was": stored_state, "now": external_state},
                        }),
                    });
                }
                return Ok(ItemOutcome::Skipped);
            }
            let stale = matches!(
                (source_updated_at.as_deref(), stored_updated_at.as_deref()),
                (Some(incoming), Some(stored)) if incoming < stored
            );
            if stale {
                // 旧快照丢进 dropped（/v1 契约）：正文与状态都不回退，等下一次新快照。
                return Ok(ItemOutcome::Dropped("stale".to_owned()));
            }
            tx.execute(
                "UPDATE items SET rev = ?1, kind = ?2, title = ?3, summary = ?4, url = ?5, raw = ?6,
                        priority = ?7, due_at = ?8, actor = ?9, tags = ?10,
                        source_updated_at = ?11, group_hint = ?12, ext = ?13, received_at = ?14,
                        external_status = ?15, external_state = ?16, external_updated_at = ?17,
                        content_hash = ?18, updated_at = ?19
                 WHERE id = ?20",
                params![
                    rev + 1,
                    kind,
                    title,
                    summary,
                    url,
                    raw_json,
                    priority,
                    due_at,
                    actor,
                    tags,
                    source_updated_at,
                    group_hint,
                    ext,
                    received_at,
                    external_status,
                    external_state,
                    source_updated_at,
                    content_hash,
                    now,
                    id
                ],
            )?;
            Ok(ItemOutcome::Updated { id, fields })
        }
    }
}

fn write_change(
    tx: &rusqlite::Transaction<'_>,
    mutation_id: &str,
    op: &str,
    entity_id: &str,
    fields: &Value,
    at: &str,
) -> Result<()> {
    let hlc = qs_core::Hlc::now("ingest").to_string();
    crate::events::insert_change(
        tx,
        mutation_id,
        "item",
        entity_id,
        op,
        fields,
        &hlc,
        "ingest",
        at,
    )?;
    Ok(())
}

fn canonical_request(req: &IngestRequest) -> String {
    let mut map = Map::new();
    map.insert("kind".to_owned(), json!("ingest"));
    map.insert("source".to_owned(), json!(req.source));
    map.insert("cursor".to_owned(), json!(req.cursor));
    map.insert("items".to_owned(), Value::Array(req.items.clone()));
    serde_json::to_string(&map).unwrap_or_default()
}

/// 源是否已在 local.db 注册。
pub fn source_exists(local: &Db, source: &str) -> Result<bool> {
    let count: i64 = local.conn().query_row(
        "SELECT COUNT(*) FROM sources WHERE id = ?1",
        [source],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// 注册内置源（幂等；main 启动时调用）。
pub fn ensure_source(local: &Db, id: &str, kind: &str, name: &str) -> Result<()> {
    let now = qs_core::now_ts();
    local.conn().execute(
        "INSERT OR IGNORE INTO sources (id, kind, name, enabled, config, created_at, updated_at)
         VALUES (?1, ?2, ?3, 1, '{}', ?4, ?4)",
        params![id, kind, name, now],
    )?;
    Ok(())
}

/// 测连：返回源信息；未注册 → `None`（404）。
pub fn test_source(local: &Db, source: &str) -> Result<Option<Value>> {
    let row: Option<(String, String, i64)> = local
        .conn()
        .query_row(
            "SELECT kind, name, enabled FROM sources WHERE id = ?1",
            [source],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    Ok(row.map(|(kind, name, enabled)| {
        json!({
            "source": source,
            "kind": kind,
            "name": name,
            "enabled": enabled != 0,
        })
    }))
}

/// 读 cursor（`key` = source_id，事件流用 `"events"`）。
pub fn read_cursor(local: &Db, key: &str) -> Result<Option<String>> {
    let cursor: Option<String> = local
        .conn()
        .query_row(
            "SELECT cursor FROM cursors WHERE source_id = ?1",
            [key],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    Ok(cursor)
}

/// 写 cursor（提交后的独立可重复步骤）；返回是否写入成功。
pub fn write_cursor(local: &Db, key: &str, cursor: &str) -> Result<bool> {
    let now = qs_core::now_ts();
    let affected = local.conn().execute(
        "INSERT INTO cursors (source_id, cursor, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(source_id) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at",
        params![key, cursor, now],
    )?;
    Ok(affected > 0)
}
