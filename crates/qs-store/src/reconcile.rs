//! 外部状态 → 本地任务的规则回写（ADR-0025）。
//!
//! 只处理一种事实：外部对象进入终态（closed/cancelled）。`suggest` 只记录建议；
//! `complete` 才写回，且默认受 `user_modified` 守护——上次同步后任务被改过就跳过。
//! 幂等：同一 (source, external, 外部状态, 外部更新时间) 复用同一个 mutation_id 与审计行 id。

use qs_core::{ErrorCode, QsError, stable_hash};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::Db;
use crate::mutation::Mutations;

/// 一次对账决策的可配置参数（来自源实例配置，qs-store 不解释插件）。
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub mode: String,
    pub guards: Vec<String>,
}

impl Policy {
    pub fn from_config(config: &Value) -> Self {
        Self {
            mode: config["reconcile_mode"]
                .as_str()
                .unwrap_or("suggest")
                .to_owned(),
            guards: match config["reconcile_guard"]
                .as_str()
                .unwrap_or("user_modified")
            {
                "none" | "off" | "false" => Vec::new(),
                _ => vec!["user_modified".to_owned()],
            },
        }
    }

    fn allows(&self, guard: &str) -> bool {
        self.guards.iter().any(|name| name == guard)
    }
}

struct Link {
    task_id: Option<String>,
    last_task_updated_at: Option<String>,
    /// 链接行自身的更新时间：参与 mutation_id，避免「同一外部时间点重开再关闭」被当作重放。
    updated_at: String,
}

struct TaskState {
    status: String,
    done_source: Option<String>,
    updated_at: String,
}

/// 外部对象终态 → 本地任务。返回 `{outcome, task_id?, reason, mutation_id?}`。
#[allow(clippy::too_many_arguments)]
pub fn apply(
    db: &Db,
    device_id: &str,
    source_id: &str,
    external_id: &str,
    external_state: &str,
    external_status: Option<&str>,
    external_updated_at: Option<&str>,
    policy: &Policy,
) -> Result<Value, QsError> {
    let reason = format!(
        "外部状态 {}{}",
        external_status.unwrap_or(external_state),
        external_updated_at
            .map(|at| format!("（{at}）"))
            .unwrap_or_default()
    );
    if policy.mode == "ignore" {
        return Ok(json!({ "outcome": "policy_ignore", "reason": reason }));
    }
    let Some(link) = load_link(db, source_id, external_id)? else {
        return Ok(json!({ "outcome": "no_task", "reason": "尚未建立任务映射" }));
    };
    let Some(task_id) = link.task_id.clone() else {
        return Ok(json!({ "outcome": "no_task", "reason": "映射已解绑" }));
    };
    let Some(task) = load_task(db, &task_id)? else {
        return Ok(json!({ "outcome": "no_task", "reason": "任务已删除" }));
    };
    if task.status == "done" {
        let value = json!({
            "outcome": "already_done",
            "task_id": task_id,
            "reason": reason,
        });
        record(db, source_id, external_id, Some(&task_id), &value, None)?;
        return Ok(value);
    }
    // 守护：没有同步基线（升级回填的旧链接）按「可能被手改」处理，保守跳过；
    // 基线存在时，任务 updated_at 落后于基线才允许写回。
    let touched = link
        .last_task_updated_at
        .as_deref()
        .is_none_or(|last| task.updated_at.as_str() > last);
    if policy.allows("user_modified") && touched {
        let value = json!({
            "outcome": "skipped_user",
            "task_id": task_id,
            "reason": if link.last_task_updated_at.is_none() {
                "缺少同步基线（升级前建立的手工映射），保守不覆盖"
            } else {
                "上次同步后任务被手动改过"
            },
        });
        record(db, source_id, external_id, Some(&task_id), &value, None)?;
        return Ok(value);
    }
    if policy.mode == "suggest" {
        let value = json!({
            "outcome": "suggested",
            "task_id": task_id,
            "reason": format!("{reason}；建议完成"),
            "done_source": task.done_source,
        });
        record(db, source_id, external_id, Some(&task_id), &value, None)?;
        return Ok(value);
    }

    let mutation_id = sync_mutation_id(
        source_id,
        external_id,
        external_state,
        external_updated_at,
        &task_id,
        &link.updated_at,
    );
    let ops = vec![json!({ "op": "task.complete", "id": task_id, "done_source": "sync" })];
    Mutations::new(db, device_id).apply_system(&mutation_id, &ops, "sync")?;
    let after = load_task(db, &task_id)?;
    let value = json!({
        "outcome": "applied",
        "task_id": task_id,
        "reason": reason,
        "mutation_id": mutation_id,
    });
    record(
        db,
        source_id,
        external_id,
        Some(&task_id),
        &value,
        Some(
            after
                .as_ref()
                .map(|task| task.updated_at.as_str())
                .unwrap_or(""),
        ),
    )?;
    Ok(value)
}

fn sync_mutation_id(
    source_id: &str,
    external_id: &str,
    external_state: &str,
    external_updated_at: Option<&str>,
    task_id: &str,
    link_updated_at: &str,
) -> String {
    let fingerprint = stable_hash(
        &json!({
        "source_id": source_id,
        "external_id": external_id,
        "external_state": external_state,
        "external_updated_at": external_updated_at,
        "task_id": task_id,
        "link_updated_at": link_updated_at,
        })
        .to_string(),
    );
    format!("rc-{}", &fingerprint[..32.min(fingerprint.len())])
}

fn load_link(db: &Db, source_id: &str, external_id: &str) -> Result<Option<Link>, QsError> {
    db.conn()
        .query_row(
            "SELECT task_id, last_task_updated_at, updated_at FROM external_links
             WHERE source_id = ?1 AND external_id = ?2 AND deleted_at IS NULL AND unlinked_at IS NULL",
            params![source_id, external_id],
            |row| {
                Ok(Link {
                    task_id: row.get(0)?,
                    last_task_updated_at: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(db_error)
}

fn load_task(db: &Db, task_id: &str) -> Result<Option<TaskState>, QsError> {
    db.conn()
        .query_row(
            "SELECT status, done_source, updated_at FROM tasks
             WHERE id = ?1 AND deleted_at IS NULL",
            [task_id],
            |row| {
                Ok(TaskState {
                    status: row.get(0)?,
                    done_source: row.get(1)?,
                    updated_at: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(db_error)
}

fn record(
    db: &Db,
    source_id: &str,
    external_id: &str,
    task_id: Option<&str>,
    value: &Value,
    task_updated_at: Option<&str>,
) -> Result<(), QsError> {
    let id = format!(
        "rc-{}",
        stable_hash(
            &json!({
                "source_id": source_id,
                "external_id": external_id,
                "outcome": value["outcome"],
                "reason": value["reason"],
            })
            .to_string(),
        )
    );
    let now = qs_core::now_ts();
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO reconciliations
               (id, source_id, external_id, task_id, outcome, reason, mutation_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                source_id,
                external_id,
                task_id,
                value["outcome"].as_str().unwrap_or("unknown"),
                value["reason"].as_str().unwrap_or_default(),
                value["mutation_id"].as_str(),
                now,
            ],
        )
        .map_err(db_error)?;
    if task_id.is_some() {
        db.conn()
            .execute(
                "UPDATE external_links
                 SET last_outcome = ?1, last_reason = ?2, last_synced_at = ?3,
                     last_task_updated_at = COALESCE(?4, last_task_updated_at),
                     updated_at = ?3
                 WHERE source_id = ?5 AND external_id = ?6",
                params![
                    value["outcome"].as_str().unwrap_or("unknown"),
                    value["reason"].as_str().unwrap_or_default(),
                    now,
                    task_updated_at.filter(|at| !at.is_empty()),
                    source_id,
                    external_id,
                ],
            )
            .map_err(db_error)?;
    }
    Ok(())
}

fn db_error(error: rusqlite::Error) -> QsError {
    QsError::with_details(
        ErrorCode::InternalError,
        format!("reconcile db error: {error}"),
        json!({ "component": "reconcile" }),
    )
}

/// 删数据源时解除该源所有映射（软解绑）：同 id 重建源不会把旧任务重新认领。
pub fn unlink_source(db: &Db, source_id: &str, at: &str) -> Result<usize, QsError> {
    let affected = db
        .conn()
        .execute(
            "UPDATE external_links
                SET task_id = NULL, unlinked_at = ?1, updated_at = ?1
              WHERE source_id = ?2 AND task_id IS NOT NULL",
            params![at, source_id],
        )
        .map_err(|error| {
            QsError::new(ErrorCode::InternalError, format!("unlink source: {error}"))
        })?;
    Ok(affected)
}

/// 对账审计保留 90 天（和事件流一样只增不减会很占库）；按 created_at 的日期前缀删。
pub fn purge_older_than(db: &Db, keep_days: i64) -> Result<usize, QsError> {
    let affected = db
        .conn()
        .execute(
            "DELETE FROM reconciliations WHERE substr(created_at, 1, 10) < date('now', ?1)",
            params![format!("-{keep_days} days")],
        )
        .map_err(|error| {
            QsError::new(
                ErrorCode::InternalError,
                format!("purge reconciliations: {error}"),
            )
        })?;
    Ok(affected)
}
