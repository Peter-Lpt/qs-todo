//! 事件流（ADR-0003）：事件只从 changes 派生，供 `/v1/events` 历史回放与 SSE。
//!
//! `id` = changes.seq（客户端断线重连用 `since`/cursor）；SSE `data` 是完整事件 JSON。

use rusqlite::params;
use serde_json::{Value, json};

use crate::{Db, Result};

/// 已存储的一条变更事件。
#[derive(Debug, Clone)]
pub struct StoredEvent {
    /// changes.seq（SSE `id`）。
    pub seq: u64,
    /// 事件名（注册表内）。
    pub name: &'static str,
    /// 发生时间。
    pub at: String,
    /// 实体类型。
    pub entity: String,
    /// 实体 id。
    pub entity_id: String,
    /// 批次 id。
    pub mutation_id: String,
    /// Op 名。
    pub op: String,
    /// 字段 diff。
    pub fields: Value,
}

impl StoredEvent {
    /// 事件 JSON（`qs.event.v1`）。
    pub fn to_json(&self) -> Value {
        json!({
            "version": "qs.event.v1",
            "name": self.name,
            "at": self.at,
            "entity": self.entity,
            "entity_id": self.entity_id,
            "payload": {
                "seq": self.seq,
                "mutation_id": self.mutation_id,
                "op": self.op,
                "fields": self.fields,
            }
        })
    }

    /// SSE 帧：`id` + `event` + 紧凑 data。
    pub fn sse_frame(&self) -> String {
        format!(
            "id: {}\nevent: {}\ndata: {}\n\n",
            self.seq,
            self.name,
            compact_json(&self.to_json())
        )
    }
}

/// Op → 注册事件名（未注册的 Op 返回 `None`，事件流跳过）。
pub fn event_name(op: &str) -> Option<&'static str> {
    match op {
        "task.create" => Some("task.created"),
        "task.update" => Some("task.updated"),
        // 重排是批量 update：事件沿用 task.updated（每行一条），不新增事件名。
        "task.reorder" => Some("task.updated"),
        "task.complete" => Some("task.completed"),
        "task.reopen" => Some("task.reopened"),
        "task.delete" => Some("task.deleted"),
        "task.restore" => Some("task.restored"),
        // 回收站里彻底删除（不可恢复，30 天后自动发生）。
        "task.purge" => Some("task.purged"),
        "task.note" => Some("task.noted"),
        "item.created" => Some("item.created"),
        "item.updated" => Some("item.updated"),
        "item.deleted" => Some("item.deleted"),
        "group.created" => Some("group.created"),
        "group.renamed" => Some("group.renamed"),
        "group.archived" => Some("group.archived"),
        "dimension.set" => Some("dimension.set"),
        "execution.started" => Some("execution.started"),
        "execution.finished" => Some("execution.finished"),
        "execution.lost" => Some("execution.lost"),
        // 触发链 v1（ADR-0015）：分诊 / 派发 / 触发器 / hook 回调解锁为事件。
        "triage.recorded" => Some("triage.recorded"),
        "dispatch" => Some("dispatch.created"),
        "trigger.create" => Some("trigger.created"),
        "trigger.update" => Some("trigger.updated"),
        "trigger.delete" => Some("trigger.deleted"),
        "trigger.fire" => Some("trigger.fired"),
        "hook.finish" => Some("hook.finished"),
        _ => None,
    }
}

/// 写一行 `changes`（事件流的唯一物理写入口）；返回该行 `seq`。
///
/// 批次 Op（`mutation`）与 ingest 共用同一列序，避免两处 INSERT 各自漂移。
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_change(
    tx: &rusqlite::Transaction<'_>,
    mutation_id: &str,
    entity: &str,
    entity_id: &str,
    op: &str,
    fields: &Value,
    hlc: &str,
    device_id: &str,
    at: &str,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO changes (mutation_id, entity, entity_id, op, fields, hlc, device_id, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            mutation_id,
            entity,
            entity_id,
            op,
            fields.to_string(),
            hlc,
            device_id,
            at
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// 当前 head（最大 changes.seq）；空库为 0。
pub fn head(db: &Db) -> Result<u64> {
    let seq: i64 = db
        .conn()
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |row| {
            row.get(0)
        })?;
    Ok(seq.max(0) as u64)
}

/// 读取 `seq > since` 的事件（按 seq 升序，最多 `limit` 条；未注册 Op 跳过）。
pub fn after(db: &Db, since: u64, limit: u32) -> Result<Vec<StoredEvent>> {
    let limit = limit.clamp(1, 500);
    let mut stmt = db.conn().prepare(
        "SELECT seq, entity, entity_id, op, fields, at, mutation_id
         FROM changes WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![since as i64, limit as i64])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let op: String = row.get(3)?;
        let Some(name) = event_name(&op) else {
            continue;
        };
        let fields: String = row.get(4)?;
        events.push(StoredEvent {
            seq: row.get::<_, i64>(0)?.max(0) as u64,
            name,
            at: row.get(5)?,
            entity: row.get(1)?,
            entity_id: row.get(2)?,
            mutation_id: row.get(6)?,
            op,
            fields: serde_json::from_str(&fields).unwrap_or(Value::Null),
        });
    }
    Ok(events)
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}
