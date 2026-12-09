//! 执行/会话模型：心跳过期判定。
//!
//! 会话结束**不**自动完成任务（ADR-0003）；这里只负责把心跳超时的 running
//! 执行标成 `lost`，并记 `execution.lost` 事件（changes 表），供视图/SSE 消费。

use ::time::Duration;
use qs_core::QsError;
use qs_core::hlc::Hlc;
use qs_core::time as core_time;
use rusqlite::params;
use serde_json::{Value, json};

use crate::{Db, db_err};

/// 心跳超过该秒数未更新即判 lost（与 `qs-api::limits::HEARTBEAT_STALE_SECONDS` 同值）。
pub const HEARTBEAT_STALE_SECONDS: i64 = 300;

/// 任务当前 running 的执行 id（同任务可能多个，取最近开始的）。
pub fn running_for_task(db: &Db, task_id: &str) -> Result<Option<String>, QsError> {
    db.conn()
        .query_row(
            "SELECT id FROM executions
             WHERE task_id = ?1 AND status = 'running' AND deleted_at IS NULL
             ORDER BY started_at DESC LIMIT 1",
            params![task_id],
            |row| row.get::<_, String>(0),
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(db_err(other)),
        })
}

/// 把心跳超时的 running 执行标成 lost，返回每条 change（`execution.lost` 事件）。
///
/// 由视图读取路径按需调用（惰性判定），不动任务状态。
pub fn mark_lost(db: &Db, stale_seconds: i64) -> Result<Vec<Value>, QsError> {
    let now = core_time::now();
    let at = core_time::format_ts(now);
    let cutoff = core_time::format_ts(now - Duration::seconds(stale_seconds.max(1)));
    let stale: Vec<String> = {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT id FROM executions
                 WHERE status = 'running' AND deleted_at IS NULL
                   AND COALESCE(heartbeat_at, started_at) < ?1",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![cutoff], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let mut changes = Vec::new();
    for id in stale {
        let mutation_id = qs_core::new_id().to_string();
        let device_id = "server";
        let hlc = Hlc::now(device_id).to_string();
        let fields = json!({
            "status": {"was": "running", "now": "lost"},
            "ended_at": {"was": null, "now": at},
        });
        let tx = db.conn().unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO mutations (id, kind, request, result, created_at, applied_at)
             VALUES (?1, 'system', '{}', '{}', ?2, ?2)",
            params![mutation_id, at],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE executions SET status = 'lost', ended_at = ?1, rev = rev + 1, updated_at = ?1
             WHERE id = ?2",
            params![at, id],
        )
        .map_err(db_err)?;
        tx.execute(
            "INSERT INTO changes (mutation_id, entity, entity_id, op, fields, hlc, device_id, at)
             VALUES (?1, 'execution', ?2, 'execution.lost', ?3, ?4, ?5, ?6)",
            params![mutation_id, id, fields.to_string(), hlc, device_id, at],
        )
        .map_err(db_err)?;
        let seq = tx.last_insert_rowid();
        tx.commit().map_err(db_err)?;
        changes.push(json!({
            "seq": seq,
            "entity": "execution",
            "entity_id": id,
            "op": "execution.lost",
            "fields": fields,
        }));
    }
    Ok(changes)
}
