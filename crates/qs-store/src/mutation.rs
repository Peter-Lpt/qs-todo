//! 唯一写入口：批次 Op + 同事务幂等 + undo（ADR-0002 / ADR-0010）。
//!
//! 本模块是 ADR-0002 I2-4 允许直接写行的两个白名单之一（另一个是 `migrate`）。
//! 所有写操作都在一个 SQLite 事务里完成：`mutations` + `changes` + 数据行一起提交，
//! 任一失败整批回滚（I2-2）。

use std::collections::HashSet;

use qs_core::hlc::Hlc;
use qs_core::{ErrorCode, QsError, time};
use rusqlite::{
    OptionalExtension, Transaction, params, params_from_iter, types::Value as SqlValue,
};
use serde_json::{Map, Value, json};

use crate::{Db, chain, db_err, events};

/// 单批 Op 上限（与 `qs-api::limits::MAX_OPS_PER_BATCH` 同值，两边需保持一致）。
const MAX_OPS_PER_BATCH: usize = 1000;

/// `apply` 的成功结果（`/v1/mutations` 响应体）。
#[derive(Debug, Clone)]
pub struct BatchOutcome {
    /// dry_run 时为 `None`。
    pub mutation_id: Option<String>,
    pub changes: Vec<Value>,
    /// dry_run 时为 `None`。
    pub undo_hint: Option<Value>,
    /// 同 id 重放（命中幂等记录）。
    pub replayed: bool,
}

/// `undo` 的成功结果（ADR-0010 第 9 条形状）。
#[derive(Debug, Clone)]
pub struct UndoOutcome {
    pub mutation_id: String,
    pub undoed: Vec<Value>,
    pub skipped: Vec<Value>,
}

/// 批次写入服务；`db` 必须是已 `migrate_qs` 的 qs.db。
pub struct Mutations<'a> {
    db: &'a Db,
    device_id: &'a str,
}

impl<'a> Mutations<'a> {
    /// 构造：`device_id` 写进每条 change 的 hlc（`local.db.meta.device_id`）。
    pub fn new(db: &'a Db, device_id: &'a str) -> Self {
        Self { db, device_id }
    }

    /// 执行一个批次（幂等键 = `mutation_id`）。
    pub fn apply(
        &self,
        mutation_id: &str,
        ops: &[Value],
        dry_run: bool,
    ) -> Result<BatchOutcome, QsError> {
        self.apply_kind(mutation_id, ops, dry_run, "user", None)
    }

    /// 系统批次（同步对账等）：kind=system，actor 标明来源；幂等与 changes 语义同用户批次。
    pub fn apply_system(
        &self,
        mutation_id: &str,
        ops: &[Value],
        actor: &str,
    ) -> Result<BatchOutcome, QsError> {
        self.apply_kind(mutation_id, ops, false, "system", Some(actor))
    }

    fn apply_kind(
        &self,
        mutation_id: &str,
        ops: &[Value],
        dry_run: bool,
        kind: &str,
        actor: Option<&str>,
    ) -> Result<BatchOutcome, QsError> {
        if ops.len() > MAX_OPS_PER_BATCH {
            return Err(QsError::with_details(
                ErrorCode::TooManyOps,
                "too many ops in one batch",
                json!({ "max": MAX_OPS_PER_BATCH, "got": ops.len() }),
            ));
        }
        // 先按 Op 注册表校验全部 op（未知 op 整批拒绝，ADR-0002 第 2 条）。
        let parsed: Vec<Op> = ops.iter().map(parse_op).collect::<Result<_, _>>()?;
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for op in &parsed {
            if let Some((entity, id)) = op.entity_ref()
                && !seen.insert((entity.to_owned(), id.to_owned()))
            {
                return Err(QsError::with_details(
                    ErrorCode::DuplicateEntityOp,
                    "same entity appears twice in one batch",
                    json!({ "entity": entity, "entity_id": id }),
                ));
            }
        }

        let request = canonical_json(&json!({ "kind": kind, "ops": ops }));
        let tx = self.db.conn().unchecked_transaction().map_err(db_err)?;

        // 幂等：同 id 同请求 → 原样返回首次结果；同 id 不同请求 → 409。
        let stored = tx
            .query_row(
                "SELECT request, result FROM mutations WHERE id = ?1",
                [mutation_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((stored_request, stored_result)) = stored {
            if stored_request != request {
                return Err(QsError::with_details(
                    ErrorCode::IdempotencyConflict,
                    "mutation id reused with a different body",
                    json!({ "mutation_id": mutation_id }),
                ));
            }
            return outcome_from_stored(mutation_id, &stored_result);
        }

        let applied_at = time::now_ts();
        tx.execute(
            "INSERT INTO mutations (id, kind, undo_of, request, result, actor, created_at, applied_at)
             VALUES (?1, ?2, NULL, ?3, '{}', ?4, ?5, ?5)",
            params![
                mutation_id,
                kind,
                request,
                actor.unwrap_or_else(|| batch_actor(&parsed)),
                applied_at
            ],
        )
        .map_err(db_err)?;

        let mut changes: Vec<Value> = Vec::new();
        for op in &parsed {
            apply_op(
                &tx,
                mutation_id,
                op,
                &applied_at,
                self.device_id,
                &mut changes,
            )?;
        }

        let is_create = parsed.iter().all(|op| matches!(op, Op::Create { .. }));
        let undo_hint = undo_hint_value(mutation_id, &applied_at, is_create);

        if dry_run {
            // 预览：changes 已算出（用于精确预测），事务回滚，不留任何行。
            for change in &mut changes {
                if let Some(obj) = change.as_object_mut() {
                    obj.insert("seq".to_owned(), Value::Null);
                }
            }
            tx.rollback().map_err(db_err)?;
            return Ok(BatchOutcome {
                mutation_id: None,
                changes,
                undo_hint: None,
                replayed: false,
            });
        }

        let result = json!({
            "version": qs_core::version::BATCH,
            "mutation_id": mutation_id,
            "changes": changes,
            "undo_hint": undo_hint,
        });
        tx.execute(
            "UPDATE mutations SET result = ?1 WHERE id = ?2",
            params![result.to_string(), mutation_id],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(BatchOutcome {
            mutation_id: Some(mutation_id.to_owned()),
            changes,
            undo_hint: Some(undo_hint),
            replayed: false,
        })
    }

    /// 撤销一个已 committed 批次（ADR-0010）：生成新补偿批次，原批次只写 `undone_by`。
    pub fn undo(&self, of_mutation_id: &str) -> Result<UndoOutcome, QsError> {
        let tx = self.db.conn().unchecked_transaction().map_err(db_err)?;
        let Some((kind, applied_at, undone_by)) = tx
            .query_row(
                "SELECT kind, applied_at, undone_by FROM mutations WHERE id = ?1",
                [of_mutation_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?
        else {
            return Err(QsError::with_details(
                ErrorCode::NotFound,
                "mutation not found",
                json!({ "mutation_id": of_mutation_id }),
            ));
        };
        if let Some(undone_by) = undone_by {
            return Err(QsError::with_details(
                ErrorCode::AlreadyUndone,
                "batch already undone",
                json!({ "undone_by": undone_by }),
            ));
        }
        if kind != "user" {
            return Err(QsError::with_details(
                ErrorCode::Forbidden,
                "only user batches can be undone",
                json!({ "mutation_id": of_mutation_id, "kind": kind }),
            ));
        }

        let batch_changes = load_batch_changes(&tx, of_mutation_id)?;
        if batch_changes.is_empty() {
            return Err(QsError::with_details(
                ErrorCode::NotFound,
                "mutation has no changes to undo",
                json!({ "mutation_id": of_mutation_id }),
            ));
        }

        // 窗口：create 类批次 7 天，其余 90 天（UTC）。
        let is_create = batch_changes.iter().all(|c| c.op.ends_with(".create"));
        let window_days = if is_create { 7 } else { 90 };
        let applied = time::parse_ts(&applied_at)
            .map_err(|_| QsError::new(ErrorCode::InternalError, "bad applied_at"))?;
        if (time::now() - applied).whole_days().unsigned_abs() > window_days {
            return Err(QsError::with_details(
                ErrorCode::UndoExpired,
                "undo window expired",
                json!({ "kind": "user", "applied_at": applied_at, "window_days": window_days }),
            ));
        }

        // 冲突：字段被更晚的批次改过 → 整批拒绝（严格原子）。
        let mut conflicts = Vec::new();
        for change in &batch_changes {
            for field in change.fields.keys() {
                if let Some(conflict) = later_change_touching(
                    &tx,
                    &change.entity,
                    &change.entity_id,
                    field,
                    &applied_at,
                    of_mutation_id,
                )? {
                    conflicts.push(conflict);
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(QsError::with_details(
                ErrorCode::UndoConflict,
                "field changed by a later batch; batch rejected",
                Value::Array(conflicts),
            ));
        }

        let at = time::now_ts();
        let undo_id = qs_core::new_id().to_string();
        let request = canonical_json(&json!({ "kind": "undo", "undo_of": of_mutation_id }));
        tx.execute(
            "INSERT INTO mutations (id, kind, undo_of, request, result, created_at, applied_at)
             VALUES (?1, 'undo', ?2, ?3, '{}', ?4, ?4)",
            params![undo_id, of_mutation_id, request, at],
        )
        .map_err(db_err)?;

        let mut new_changes: Vec<Value> = Vec::new();
        let mut undoed: Vec<Value> = Vec::new();
        for change in &batch_changes {
            invert_change(&tx, &undo_id, change, &at, self.device_id, &mut new_changes)?;
            undoed.push(json!({ "entity": change.entity, "entity_id": change.entity_id }));
        }

        let result = json!({
            "version": qs_core::version::BATCH,
            "mutation_id": undo_id,
            "changes": new_changes,
            "undo_hint": null,
        });
        tx.execute(
            "UPDATE mutations SET result = ?1, undone_by = ?2, undone_at = ?3 WHERE id = ?4",
            params![result.to_string(), undo_id, at, of_mutation_id],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(UndoOutcome {
            mutation_id: undo_id,
            undoed,
            skipped: Vec::new(),
        })
    }
}

// ---------- Op 解析 ----------

enum Op {
    Create(TaskDraft),
    Update {
        id: String,
        fields: Map<String, Value>,
    },
    /// 批量手动排序：ids 为目标顺序，按 index 写回 sort（一个事务/一个 mutation）。
    Reorder {
        ids: Vec<String>,
    },
    /// 合成任务组（ADR-0019）：建一个组行（父任务），把 ids 的子项挂上去。
    Bundle {
        id: Option<String>,
        ids: Vec<String>,
        title: Option<String>,
    },
    /// 解散任务组：子项 bundle_id 清空，组行软删。
    Unbundle {
        id: String,
    },
    Complete {
        id: String,
        done_source: Option<String>,
    },
    Note {
        id: String,
        text: String,
    },
    Reopen {
        id: String,
    },
    Delete {
        id: String,
    },
    Restore {
        id: String,
    },
    /// 回收站里彻底删除（硬删，不可恢复）；只允许对已软删的任务调用。
    Purge {
        id: String,
    },
    Attach {
        task_id: String,
        session_id: String,
        runner: String,
    },
    Heartbeat {
        execution_id: String,
    },
    Finish {
        execution_id: String,
        status: Option<String>,
        summary: Option<String>,
    },
    Lost {
        execution_id: String,
    },
    // ---------- 触发链 v1（ADR-0015） ----------
    Triage {
        id: Option<String>,
        item_id: String,
        state: String,
        reason: Option<String>,
        note: Option<String>,
        actor: Option<String>,
        task_id: Option<String>,
        dispatch_id: Option<String>,
    },
    ItemUpsert {
        id: Option<String>,
        fields: Map<String, Value>,
    },
    Dispatch {
        id: Option<String>,
        task_id: Option<String>,
        trigger_id: Option<String>,
        group_id: Option<String>,
        runner: Option<String>,
        repo: Option<String>,
        brief: Option<String>,
        auto_complete_task: bool,
    },
    TriggerCreate {
        id: Option<String>,
        fields: Map<String, Value>,
    },
    TriggerUpdate {
        id: String,
        fields: Map<String, Value>,
    },
    TriggerDelete {
        id: String,
    },
    TriggerFire {
        trigger_id: String,
        items: Vec<Value>,
        item_ids: Vec<String>,
    },
    HookFinish {
        hook_event_id: String,
        execution_id: Option<String>,
        task_id: Option<String>,
        status: String,
        summary: Option<String>,
    },
}

struct TaskDraft {
    title: String,
    priority: Option<String>,
    group_id: Option<String>,
    due_at: Option<String>,
    source_id: Option<String>,
    external_id: Option<String>,
    /// 来源原文链接（去空白，空串视为无）。
    url: Option<String>,
    /// 详情面板的描述（纯文本，可空）。
    description: Option<String>,
    /// 扩展位（ADR-0008）：来源附带的原始元数据（如禅道 openedDate）。
    ext: Option<Value>,
    tags: Option<Value>,
    sort: Option<i64>,
    /// 可选显式 id（种子/回放用；缺省生成 ULID）。
    id: Option<String>,
}

impl Op {
    fn entity_ref(&self) -> Option<(&'static str, &str)> {
        match self {
            Op::Create(_) => None, // 新建实体没有批次内 id 冲突
            Op::Reorder { .. } | Op::Bundle { .. } | Op::Unbundle { .. } => None, // 一个 op 覆盖多实体，id 校验在 parse/apply 阶段
            Op::Note { id, .. }
            | Op::Update { id, .. }
            | Op::Complete { id, .. }
            | Op::Reopen { id }
            | Op::Delete { id }
            | Op::Restore { id }
            | Op::Purge { id } => Some(("task", id)),
            Op::Attach { .. } => None, // 新建 execution，无批次内 id 冲突
            Op::Heartbeat { execution_id } | Op::Lost { execution_id } => {
                Some(("execution", execution_id))
            }
            Op::Finish { execution_id, .. } => Some(("execution", execution_id)),
            Op::Triage { item_id, .. } => Some(("item", item_id)),
            Op::ItemUpsert { id, .. } => id.as_deref().map(|id| ("item", id)),
            Op::Dispatch { .. } => None,
            Op::TriggerCreate { .. } => None,
            Op::TriggerUpdate { id, .. } | Op::TriggerDelete { id } => Some(("trigger", id)),
            Op::TriggerFire { trigger_id, .. } => Some(("trigger", trigger_id)),
            Op::HookFinish { hook_event_id, .. } => Some(("hook", hook_event_id)),
        }
    }
}

fn parse_op(raw: &Value) -> Result<Op, QsError> {
    let Some(name) = raw["op"].as_str() else {
        return Err(QsError::new(
            ErrorCode::InvalidArgument,
            "missing field: op",
        ));
    };
    match name {
        "task.create" => {
            let title = required_str(raw, "title")?;
            Ok(Op::Create(TaskDraft {
                id: optional_str(raw, "id")?,
                title,
                priority: optional_str(raw, "priority")?,
                group_id: optional_str(raw, "group_id")?,
                due_at: optional_ts(raw, "due_at")?,
                source_id: optional_str(raw, "source_id")?,
                external_id: optional_str(raw, "external_id")?,
                url: optional_url(raw, "url")?,
                description: optional_str(raw, "description")?,
                ext: optional_object(raw, "ext")?,
                tags: raw.get("tags").cloned().filter(|v| !v.is_null()),
                sort: raw["sort"].as_i64(),
            }))
        }
        "task.update" => {
            let id = required_str(raw, "id")?;
            let mut fields = Map::new();
            for (key, value) in raw.as_object().into_iter().flatten() {
                if key == "op" || key == "id" {
                    continue;
                }
                if !TASK_PATCH_FIELDS.contains(&key.as_str()) {
                    return Err(QsError::with_details(
                        ErrorCode::InvalidArgument,
                        format!("unknown field: {key}"),
                        json!({ "op": name, "field": key }),
                    ));
                }
                let value = if key == "due_at" && !value.is_null() {
                    let ts = value.as_str().ok_or_else(|| {
                        QsError::with_details(
                            ErrorCode::InvalidArgument,
                            "due_at must be a timestamp string",
                            json!({ "op": name, "field": "due_at" }),
                        )
                    })?;
                    Value::String(normalize_ts(ts)?)
                } else {
                    value.clone()
                };
                fields.insert(key.clone(), value);
            }
            Ok(Op::Update { id, fields })
        }
        "task.reorder" => {
            let Some(items) = raw.get("ids").and_then(Value::as_array) else {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "task.reorder requires ids array",
                    json!({ "op": name, "field": "ids" }),
                ));
            };
            if items.is_empty() {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "task.reorder requires a non-empty ids array",
                    json!({ "op": name, "field": "ids" }),
                ));
            }
            let mut ids = Vec::with_capacity(items.len());
            let mut seen: HashSet<&str> = HashSet::new();
            for item in items {
                let id = item.as_str().ok_or_else(|| {
                    QsError::with_details(
                        ErrorCode::InvalidArgument,
                        "ids must be an array of task id strings",
                        json!({ "op": name, "field": "ids" }),
                    )
                })?;
                if !seen.insert(id) {
                    return Err(QsError::with_details(
                        ErrorCode::InvalidArgument,
                        format!("duplicate task id in reorder: {id}"),
                        json!({ "op": name, "field": "ids", "value": id }),
                    ));
                }
                ids.push(id.to_owned());
            }
            Ok(Op::Reorder { ids })
        }
        "task.bundle" => {
            let Some(items) = raw.get("ids").and_then(Value::as_array) else {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "task.bundle requires ids array",
                    json!({ "op": name, "field": "ids" }),
                ));
            };
            let mut ids = Vec::with_capacity(items.len());
            let mut seen: HashSet<&str> = HashSet::new();
            for item in items {
                let id = item.as_str().ok_or_else(|| {
                    QsError::with_details(
                        ErrorCode::InvalidArgument,
                        "task.bundle requires ids to be strings",
                        json!({ "op": name, "field": "ids" }),
                    )
                })?;
                if !seen.insert(id) {
                    return Err(QsError::with_details(
                        ErrorCode::InvalidArgument,
                        "task.bundle ids must be unique",
                        json!({ "op": name, "field": "ids", "id": id }),
                    ));
                }
                ids.push(id.to_owned());
            }
            if ids.len() < 2 {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "task.bundle requires at least two ids",
                    json!({ "op": name, "field": "ids" }),
                ));
            }
            Ok(Op::Bundle {
                id: optional_str(raw, "id")?,
                ids,
                title: optional_str(raw, "title")?,
            })
        }
        "task.unbundle" => Ok(Op::Unbundle {
            id: required_str(raw, "id")?,
        }),
        "task.complete" => Ok(Op::Complete {
            id: required_str(raw, "id")?,
            done_source: optional_str(raw, "done_source")?,
        }),
        "task.note" => Ok(Op::Note {
            id: required_str(raw, "id")?,
            text: required_str(raw, "text")?,
        }),
        "task.reopen" => Ok(Op::Reopen {
            id: required_str(raw, "id")?,
        }),
        "task.delete" => Ok(Op::Delete {
            id: required_str(raw, "id")?,
        }),
        "task.restore" => Ok(Op::Restore {
            id: required_str(raw, "id")?,
        }),
        "task.purge" => Ok(Op::Purge {
            id: required_str(raw, "id")?,
        }),
        "execution.attach" => Ok(Op::Attach {
            task_id: required_str(raw, "task_id")?,
            session_id: required_str(raw, "session_id")?,
            runner: required_str(raw, "runner")?,
        }),
        "execution.heartbeat" => Ok(Op::Heartbeat {
            execution_id: execution_ref(raw)?,
        }),
        "execution.finish" => Ok(Op::Finish {
            execution_id: execution_ref(raw)?,
            status: optional_str(raw, "status")?,
            summary: optional_str(raw, "summary")?,
        }),
        "execution.lost" => Ok(Op::Lost {
            execution_id: execution_ref(raw)?,
        }),
        "item.upsert" => {
            let mut fields = Map::new();
            for (key, value) in raw.as_object().into_iter().flatten() {
                if !matches!(key.as_str(), "op" | "id") && !value.is_null() {
                    fields.insert(key.clone(), value.clone());
                }
            }
            Ok(Op::ItemUpsert {
                id: optional_str(raw, "id")?,
                fields,
            })
        }
        "triage" => {
            let state = required_str(raw, "state")?;
            if !matches!(state.as_str(), "valid" | "invalid" | "done" | "other") {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "triage.state must be valid|invalid|done|other",
                    json!({ "op": name, "field": "state", "value": state }),
                ));
            }
            let reason = optional_str(raw, "reason")?;
            let note = optional_str(raw, "note")?;
            let task_id = optional_str(raw, "task_id")?;
            let dispatch_id = optional_str(raw, "dispatch_id")?;
            if state == "valid" && task_id.is_none() && dispatch_id.is_none() {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "triage(valid) requires task_id or dispatch_id",
                    json!({ "op": name, "field": "task_id" }),
                ));
            }
            // invalid/done/other 允许不带 reason/note：界面上一键分诊不该再让人填原因。
            Ok(Op::Triage {
                id: optional_str(raw, "id")?,
                item_id: required_str(raw, "item_id")?,
                state,
                reason,
                note,
                actor: optional_str(raw, "actor")?,
                task_id,
                dispatch_id,
            })
        }
        "dispatch" => Ok(Op::Dispatch {
            id: optional_str(raw, "id")?,
            task_id: optional_str(raw, "task_id")?,
            trigger_id: optional_str(raw, "trigger_id")?,
            group_id: optional_str(raw, "group_id")?,
            runner: optional_str(raw, "runner")?,
            repo: optional_str(raw, "repo")?,
            brief: optional_str(raw, "brief")?,
            auto_complete_task: optional_bool(raw, "auto_complete_task", true)?,
        }),
        "trigger.create" => {
            let mut fields = Map::new();
            fields.insert("name".to_owned(), required_str(raw, "name")?.into());
            fields.insert(
                "enabled".to_owned(),
                optional_bool(raw, "enabled", true)?.into(),
            );
            fields.insert(
                "dry_run".to_owned(),
                optional_bool(raw, "dry_run", false)?.into(),
            );
            fields.insert("when".to_owned(), require_object(raw, "when")?);
            fields.insert("then".to_owned(), require_object(raw, "then")?);
            fields.insert(
                "cooldown_s".to_owned(),
                optional_i64(raw, "cooldown_s", 600)?.into(),
            );
            fields.insert(
                "max_per_batch".to_owned(),
                optional_i64(raw, "max_per_batch", 5)?.into(),
            );
            Ok(Op::TriggerCreate {
                id: optional_str(raw, "id")?,
                fields,
            })
        }
        "trigger.update" => {
            let id = required_str(raw, "id")?;
            let mut fields = Map::new();
            for key in [
                "name",
                "enabled",
                "dry_run",
                "when",
                "then",
                "cooldown_s",
                "max_per_batch",
            ] {
                if let Some(value) = raw.get(key).filter(|v| !v.is_null()) {
                    fields.insert(key.to_owned(), value.clone());
                }
            }
            if fields.is_empty() {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "trigger.update has no patch fields",
                    json!({ "op": name }),
                ));
            }
            Ok(Op::TriggerUpdate { id, fields })
        }
        "trigger.delete" => Ok(Op::TriggerDelete {
            id: required_str(raw, "id")?,
        }),
        "trigger.fire" => Ok(Op::TriggerFire {
            trigger_id: required_str(raw, "trigger_id").or_else(|_| required_str(raw, "id"))?,
            items: optional_array(raw, "items")?,
            item_ids: optional_array(raw, "item_ids")?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
        }),
        "hook.finish" => {
            let status = optional_str(raw, "status")?.unwrap_or_else(|| "done".to_owned());
            if !matches!(status.as_str(), "done" | "failed") {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "hook.finish status must be done|failed",
                    json!({ "op": name, "field": "status" }),
                ));
            }
            Ok(Op::HookFinish {
                hook_event_id: required_str(raw, "hook_event_id")
                    .or_else(|_| required_str(raw, "id"))?,
                execution_id: optional_str(raw, "execution_id")?,
                task_id: optional_str(raw, "task_id")?,
                status,
                summary: optional_str(raw, "summary")?,
            })
        }
        other if qs_core::ops::OPS.contains(&other) => Err(QsError::with_details(
            ErrorCode::NotImplemented,
            format!("op not implemented: {other}"),
            json!({ "op": other }),
        )),
        other => Err(QsError::with_details(
            ErrorCode::UnknownOp,
            format!("unknown op: {other}"),
            json!({ "op": other }),
        )),
    }
}

/// execution 操作的 id 别名：`execution_id` 或 `id`。
fn execution_ref(raw: &Value) -> Result<String, QsError> {
    required_str(raw, "execution_id").or_else(|_| required_str(raw, "id"))
}

fn required_str(raw: &Value, field: &str) -> Result<String, QsError> {
    raw[field]
        .as_str()
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            QsError::with_details(
                ErrorCode::InvalidArgument,
                format!("missing field: {field}"),
                json!({ "field": field }),
            )
        })
}

fn optional_str(raw: &Value, field: &str) -> Result<Option<String>, QsError> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("{field} must be a string"),
            json!({ "field": field }),
        )),
    }
}

fn optional_ts(raw: &Value, field: &str) -> Result<Option<String>, QsError> {
    optional_str(raw, field)?
        .map(|s| normalize_ts(&s))
        .transpose()
}

/// url 去空白：空白串等于没有链接（落 NULL），避免 GUI 展示空链接。
fn normalize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn optional_url(raw: &Value, field: &str) -> Result<Option<String>, QsError> {
    Ok(optional_str(raw, field)?.and_then(|s| normalize_url(&s)))
}

/// 可选 JSON 对象（`ext`：契约里始终是对象，缺省/null 视为没有）。
fn optional_object(raw: &Value, field: &str) -> Result<Option<Value>, QsError> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value.clone())),
        Some(_) => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("{field} must be an object"),
            json!({ "field": field }),
        )),
    }
}

fn optional_bool(raw: &Value, field: &str, default: bool) -> Result<bool, QsError> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("{field} must be a boolean"),
            json!({ "field": field }),
        )),
    }
}

fn optional_i64(raw: &Value, field: &str, default: i64) -> Result<i64, QsError> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value.as_i64().ok_or_else(|| {
            QsError::with_details(
                ErrorCode::InvalidArgument,
                format!("{field} must be an integer"),
                json!({ "field": field }),
            )
        }),
    }
}

fn optional_array(raw: &Value, field: &str) -> Result<Vec<Value>, QsError> {
    match raw.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(_) => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("{field} must be an array"),
            json!({ "field": field }),
        )),
    }
}

fn require_object(raw: &Value, field: &str) -> Result<Value, QsError> {
    match raw.get(field) {
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        _ => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("{field} must be an object"),
            json!({ "field": field }),
        )),
    }
}

fn normalize_ts(raw: &str) -> Result<String, QsError> {
    time::parse_ts(raw).map(time::format_ts).map_err(|_| {
        QsError::with_details(
            ErrorCode::InvalidArgument,
            "invalid timestamp",
            json!({ "value": raw }),
        )
    })
}

const TASK_PATCH_FIELDS: &[&str] = &[
    "title",
    "priority",
    "group_id",
    "due_at",
    "tags",
    "url",
    "description",
    "sort",
];

// ---------- 行读写 ----------

struct TaskRow {
    title: String,
    status: String,
    state: Option<String>,
    priority: Option<String>,
    group_id: Option<String>,
    due_at: Option<String>,
    completed_at: Option<String>,
    done_source: Option<String>,
    tags: String,
    url: Option<String>,
    description: Option<String>,
    sort: i64,
    deleted_at: Option<String>,
    bundle_id: Option<String>,
}

struct ExecutionRow {
    status: String,
    heartbeat_at: Option<String>,
}

fn require_execution(tx: &Transaction<'_>, id: &str, op: &str) -> Result<ExecutionRow, QsError> {
    tx.query_row(
        "SELECT status, heartbeat_at FROM executions WHERE id = ?1 AND deleted_at IS NULL",
        params![id],
        |row| {
            Ok(ExecutionRow {
                status: row.get(0)?,
                heartbeat_at: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(db_err)?
    .ok_or_else(|| {
        QsError::with_details(
            ErrorCode::NotFound,
            "execution not found",
            json!({ "entity": "execution", "entity_id": id, "op": op }),
        )
    })
}

/// 回收站保留天数（ADR-0018）：超过这个天数的软删任务由 serve 定时彻底删除。
pub const TRASH_KEEP_DAYS: i64 = 30;

/// 清掉回收站里超过保留期的任务，返回删除行数（serve 启动时与每小时各跑一次）。
///
/// 只删 `tasks` 行：事件/执行记录作为审计历史保留，不做级联删除。
pub fn purge_expired_trash(db: &Db) -> Result<usize, qs_core::QsError> {
    let conn = db.conn();
    let deleted = conn
        .execute(
            "DELETE FROM tasks WHERE deleted_at IS NOT NULL \
             AND julianday(deleted_at) < julianday('now') - ?1",
            [TRASH_KEEP_DAYS],
        )
        .map_err(db_err)?;
    Ok(deleted)
}

const TASK_COLUMNS: &str = "title, status, priority, group_id, due_at, completed_at, done_source, \
     tags, sort, deleted_at, state, url, description, bundle_id";

fn load_task(tx: &Transaction<'_>, id: &str) -> Result<Option<TaskRow>, QsError> {
    tx.query_row(
        &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
        [id],
        |row| {
            Ok(TaskRow {
                title: row.get(0)?,
                status: row.get(1)?,
                priority: row.get(2)?,
                group_id: row.get(3)?,
                due_at: row.get(4)?,
                completed_at: row.get(5)?,
                done_source: row.get(6)?,
                tags: row.get(7)?,
                sort: row.get(8)?,
                deleted_at: row.get(9)?,
                state: row.get(10)?,
                url: row.get(11)?,
                description: row.get(12)?,
                bundle_id: row.get(13)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

fn require_live_task(tx: &Transaction<'_>, id: &str, op: &str) -> Result<TaskRow, QsError> {
    let Some(row) = load_task(tx, id)? else {
        return Err(QsError::with_details(
            ErrorCode::NotFound,
            "task not found",
            json!({ "entity": "task", "entity_id": id, "op": op }),
        ));
    };
    if row.deleted_at.is_some() {
        return Err(QsError::with_details(
            ErrorCode::NotFound,
            "task is deleted",
            json!({ "entity": "task", "entity_id": id, "op": op }),
        ));
    }
    Ok(row)
}

#[derive(Clone, Copy)]
struct ChangeKey<'a> {
    entity: &'a str,
    entity_id: &'a str,
    op: &'a str,
}

fn ck<'a>(entity: &'a str, entity_id: &'a str, op: &'a str) -> ChangeKey<'a> {
    ChangeKey {
        entity,
        entity_id,
        op,
    }
}

fn write_change(
    tx: &Transaction<'_>,
    mutation_id: &str,
    key: ChangeKey<'_>,
    fields: &Map<String, Value>,
    at: &str,
    device_id: &str,
) -> Result<i64, QsError> {
    let hlc = Hlc::now(device_id).to_string();
    events::insert_change(
        tx,
        mutation_id,
        key.entity,
        key.entity_id,
        key.op,
        &Value::Object(fields.clone()),
        &hlc,
        device_id,
        at,
    )
    .map_err(db_err)
}

#[allow(clippy::too_many_arguments)]
fn push_change(
    tx: &Transaction<'_>,
    mutation_id: &str,
    key: ChangeKey<'_>,
    fields: Map<String, Value>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let seq = write_change(tx, mutation_id, key, &fields, at, device_id)?;
    out.push(json!({
        "seq": seq,
        "entity": key.entity,
        "entity_id": key.entity_id,
        "op": key.op,
        "fields": fields,
    }));
    Ok(())
}

fn diff_entry(was: Option<&str>, now: Option<&str>) -> Value {
    json!({
        "was": was.map(Value::from).unwrap_or(Value::Null),
        "now": now.map(Value::from).unwrap_or(Value::Null),
    })
}

// ---------- 执行单个 Op ----------

fn apply_op(
    tx: &Transaction<'_>,
    mutation_id: &str,
    op: &Op,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    match op {
        Op::Create(draft) => {
            create_task(tx, mutation_id, draft, at, device_id, out)?;
            Ok(())
        }
        Op::Note { id, text } => {
            require_live_task(tx, id, "task.note")?;
            let ext: String = tx
                .query_row("SELECT ext FROM tasks WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .map_err(db_err)?;
            let mut value: Value = serde_json::from_str(&ext).unwrap_or_else(|_| json!({}));
            if !value.is_object() {
                value = json!({});
            }
            let object = value.as_object_mut().expect("object");
            let notes = object.entry("notes").or_insert_with(|| json!([]));
            if !notes.is_array() {
                *notes = json!([]);
            }
            notes
                .as_array_mut()
                .expect("array")
                .push(json!({"text": text, "at": at}));
            tx.execute(
                "UPDATE tasks SET ext = ?1, rev = rev + 1, updated_at = ?2 WHERE id = ?3",
                params![value.to_string(), at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("note".to_owned(), diff_entry(None, Some(text)));
            push_change(
                tx,
                mutation_id,
                ck("task", id, "task.note"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Update { id, fields } => apply_update(tx, mutation_id, id, fields, at, device_id, out),
        Op::Reorder { ids } => apply_reorder(tx, mutation_id, ids, at, device_id, out),
        Op::Bundle { id, ids, title } => apply_bundle(
            tx,
            mutation_id,
            id.as_deref(),
            ids,
            title.as_deref(),
            at,
            device_id,
            out,
        ),
        Op::Unbundle { id } => apply_unbundle(tx, mutation_id, id, at, device_id, out),
        Op::Complete { id, done_source } => {
            complete_task(
                tx,
                mutation_id,
                id,
                done_source.as_deref().unwrap_or("user"),
                false,
                at,
                device_id,
                out,
            )?;
            Ok(())
        }
        Op::Reopen { id } => {
            let row = require_live_task(tx, id, "task.reopen")?;
            if row.status != "done" {
                return Ok(());
            }
            tx.execute(
                "UPDATE tasks SET status = 'todo', state = 'open', completed_at = NULL,
                                 done_source = NULL, done_at = NULL, hook_done_at = NULL,
                                 rev = rev + 1, updated_at = ?1
                 WHERE id = ?2",
                params![at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("status".to_owned(), diff_entry(Some("done"), Some("todo")));
            fields.insert("state".to_owned(), diff_entry(Some("done"), Some("open")));
            fields.insert(
                "completed_at".to_owned(),
                diff_entry(row.completed_at.as_deref(), None),
            );
            fields.insert(
                "done_source".to_owned(),
                diff_entry(row.done_source.as_deref(), None),
            );
            push_change(
                tx,
                mutation_id,
                ck("task", id, "task.reopen"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Delete { id } => {
            require_live_task(tx, id, "task.delete")?;
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                mutation_id,
                ck("task", id, "task.delete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Restore { id } => {
            let Some(row) = load_task(tx, id)? else {
                return Err(QsError::with_details(
                    ErrorCode::NotFound,
                    "task not found",
                    json!({ "entity": "task", "entity_id": id, "op": "task.restore" }),
                ));
            };
            let Some(deleted_at) = row.deleted_at.clone() else {
                return Err(QsError::with_details(
                    ErrorCode::NotFound,
                    "task is not deleted",
                    json!({ "entity": "task", "entity_id": id, "op": "task.restore" }),
                ));
            };
            tx.execute(
                "UPDATE tasks SET deleted_at = NULL, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(Some(&deleted_at), None));
            push_change(
                tx,
                mutation_id,
                ck("task", id, "task.restore"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Purge { id } => {
            let Some(row) = load_task(tx, id)? else {
                return Err(QsError::with_details(
                    ErrorCode::NotFound,
                    "task not found",
                    json!({ "entity": "task", "entity_id": id, "op": "task.purge" }),
                ));
            };
            if row.deleted_at.is_none() {
                // 没进回收站的任务只能先软删，避免误删在列表里点一下就没。
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "task is not in trash",
                    json!({ "entity": "task", "entity_id": id, "op": "task.purge" }),
                ));
            }
            tx.execute("DELETE FROM tasks WHERE id = ?1", [id])
                .map_err(db_err)?;
            // 彻底删除后解除外部对象映射：否则同一 external_id 再建任务会被「已链接」挡住，
            // 也对账留下一条永远查不到任务的死链（软解绑，不物理删）。
            tx.execute(
                "UPDATE external_links SET task_id = NULL, unlinked_at = ?1, updated_at = ?1
                 WHERE task_id = ?2",
                params![at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("id".to_owned(), json!(id));
            push_change(
                tx,
                mutation_id,
                ck("task", id, "task.purge"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Attach {
            task_id,
            session_id,
            runner,
        } => {
            require_live_task(tx, task_id, "execution.attach")?;
            let id = qs_core::new_id().to_string();
            tx.execute(
                "INSERT INTO executions
                   (id, rev, task_id, session_id, runner, status, started_at, heartbeat_at,
                    device_id, created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, 'running', ?5, ?5, ?6, ?5, ?5)",
                params![id, task_id, session_id, runner, at, device_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("task_id".to_owned(), diff_entry(None, Some(task_id)));
            fields.insert("session_id".to_owned(), diff_entry(None, Some(session_id)));
            fields.insert("runner".to_owned(), diff_entry(None, Some(runner)));
            fields.insert("status".to_owned(), diff_entry(None, Some("running")));
            fields.insert("started_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                mutation_id,
                ck("execution", &id, "execution.started"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Heartbeat { execution_id } => {
            let row = require_execution(tx, execution_id, "execution.heartbeat")?;
            if row.status != "running" {
                return Ok(()); // 已结束的执行心跳是 no-op
            }
            tx.execute(
                "UPDATE executions SET heartbeat_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, execution_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert(
                "heartbeat_at".to_owned(),
                diff_entry(row.heartbeat_at.as_deref(), Some(at)),
            );
            push_change(
                tx,
                mutation_id,
                ck("execution", execution_id, "execution.heartbeat"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Finish {
            execution_id,
            status,
            summary,
        } => {
            let row = require_execution(tx, execution_id, "execution.finish")?;
            if row.status != "running" {
                return Ok(());
            }
            let status = status.clone().unwrap_or_else(|| "done".to_owned());
            if !matches!(status.as_str(), "done" | "failed") {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "execution.finish status must be done|failed",
                    json!({ "op": "execution.finish", "field": "status" }),
                ));
            }
            tx.execute(
                "UPDATE executions SET status = ?1, ended_at = ?2, summary = ?3,
                                 rev = rev + 1, updated_at = ?2
                 WHERE id = ?4",
                params![status, at, summary, execution_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert(
                "status".to_owned(),
                diff_entry(Some("running"), Some(&status)),
            );
            fields.insert("ended_at".to_owned(), diff_entry(None, Some(at)));
            if let Some(summary) = &summary {
                fields.insert("summary".to_owned(), diff_entry(None, Some(summary)));
            }
            push_change(
                tx,
                mutation_id,
                ck("execution", execution_id, "execution.finished"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Lost { execution_id } => {
            let row = require_execution(tx, execution_id, "execution.lost")?;
            if row.status != "running" {
                return Ok(());
            }
            tx.execute(
                "UPDATE executions SET status = 'lost', ended_at = ?1, rev = rev + 1,
                                 updated_at = ?1
                 WHERE id = ?2",
                params![at, execution_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert(
                "status".to_owned(),
                diff_entry(Some("running"), Some("lost")),
            );
            fields.insert("ended_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                mutation_id,
                ck("execution", execution_id, "execution.lost"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::Triage {
            id,
            item_id,
            state,
            reason,
            note,
            actor,
            task_id,
            dispatch_id,
        } => {
            let item_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM items WHERE id = ?1 AND deleted_at IS NULL",
                    [item_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if item_status.is_none() {
                return Err(not_found("item", item_id, "triage"));
            }
            let triage_id = id.clone().unwrap_or_else(|| qs_core::new_id().to_string());
            let actor = actor.clone().unwrap_or_else(|| "user".to_owned());
            tx.execute(
                "INSERT INTO triage
                   (id, rev, item_id, state, task_id, dispatch_id, reason, note, actor, batch_id,
                    created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    triage_id,
                    item_id,
                    state,
                    task_id,
                    dispatch_id,
                    reason,
                    note,
                    actor,
                    mutation_id,
                    at
                ],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("item_id".to_owned(), diff_entry(None, Some(item_id)));
            fields.insert("state".to_owned(), diff_entry(None, Some(state)));
            if let Some(reason) = reason {
                fields.insert("reason".to_owned(), diff_entry(None, Some(reason)));
            }
            if let Some(note) = note {
                fields.insert("note".to_owned(), diff_entry(None, Some(note)));
            }
            fields.insert("actor".to_owned(), diff_entry(None, Some(&actor)));
            if let Some(task_id) = task_id {
                fields.insert("task_id".to_owned(), diff_entry(None, Some(task_id)));
            }
            if let Some(dispatch_id) = dispatch_id {
                fields.insert(
                    "dispatch_id".to_owned(),
                    diff_entry(None, Some(dispatch_id)),
                );
            }
            push_change(
                tx,
                mutation_id,
                ck("triage", &triage_id, "triage.recorded"),
                fields,
                at,
                device_id,
                out,
            )?;
            if item_status.as_deref() != Some("triaged") {
                tx.execute(
                    "UPDATE items SET status = 'triaged', rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                    params![at, item_id],
                )
                .map_err(db_err)?;
                let mut fields = Map::new();
                fields.insert(
                    "status".to_owned(),
                    diff_entry(item_status.as_deref(), Some("triaged")),
                );
                push_change(
                    tx,
                    mutation_id,
                    ck("item", item_id, "item.updated"),
                    fields,
                    at,
                    device_id,
                    out,
                )?;
            }
            if state == "done"
                && let Some(task_id) = task_id
            {
                complete_task(
                    tx,
                    mutation_id,
                    task_id,
                    "trigger",
                    false,
                    at,
                    device_id,
                    out,
                )?;
            }
            Ok(())
        }
        Op::ItemUpsert { id, fields } => {
            apply_item_upsert(tx, mutation_id, id, fields, at, device_id, out)
        }
        Op::Dispatch {
            id,
            task_id,
            trigger_id,
            group_id,
            runner,
            repo,
            brief,
            auto_complete_task,
        } => {
            let dispatch_id = insert_dispatch(
                tx,
                mutation_id,
                id.clone(),
                task_id.clone(),
                trigger_id.clone(),
                group_id.clone(),
                runner.clone(),
                repo.clone(),
                brief.clone(),
                *auto_complete_task,
                at,
                device_id,
                out,
            )?;
            if let Some(task_id) = task_id {
                mark_dispatched(tx, mutation_id, task_id, at, device_id, out)?;
            }
            let _ = dispatch_id;
            Ok(())
        }
        Op::TriggerCreate { id, fields } => {
            let trigger_id = id.clone().unwrap_or_else(|| qs_core::new_id().to_string());
            let name = fields["name"].as_str().unwrap_or_default().to_owned();
            let enabled = fields["enabled"].as_bool().unwrap_or(true);
            let dry_run = fields["dry_run"].as_bool().unwrap_or(false);
            let cooldown_s = fields["cooldown_s"].as_i64().unwrap_or(600);
            let max_per_batch = fields["max_per_batch"].as_i64().unwrap_or(5);
            let when = fields["when"].clone();
            let then = fields["then"].clone();
            tx.execute(
                "INSERT INTO triggers
                   (id, rev, name, enabled, dry_run, when_json, then_json, cooldown_s,
                    max_per_batch, created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    trigger_id,
                    name,
                    i64::from(enabled),
                    i64::from(dry_run),
                    when.to_string(),
                    then.to_string(),
                    cooldown_s,
                    max_per_batch,
                    at
                ],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("name".to_owned(), diff_entry(None, Some(&name)));
            fields.insert(
                "enabled".to_owned(),
                diff_entry(None, Some(if enabled { "true" } else { "false" })),
            );
            fields.insert(
                "dry_run".to_owned(),
                diff_entry(None, Some(if dry_run { "true" } else { "false" })),
            );
            fields.insert("when".to_owned(), json!({ "was": null, "now": when }));
            fields.insert("then".to_owned(), json!({ "was": null, "now": then }));
            fields.insert(
                "cooldown_s".to_owned(),
                diff_entry(None, Some(&cooldown_s.to_string())),
            );
            fields.insert(
                "max_per_batch".to_owned(),
                diff_entry(None, Some(&max_per_batch.to_string())),
            );
            push_change(
                tx,
                mutation_id,
                ck("trigger", &trigger_id, "trigger.create"),
                fields,
                at,
                device_id,
                out,
            )?;
            Ok(())
        }
        Op::TriggerUpdate { id, fields } => {
            apply_trigger_update(tx, mutation_id, id, fields, at, device_id, out)
        }
        Op::TriggerDelete { id } => {
            if chain::load_trigger_conn(tx, id)?.is_none() {
                return Err(not_found("trigger", id, "trigger.delete"));
            }
            tx.execute(
                "UPDATE triggers SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                mutation_id,
                ck("trigger", id, "trigger.delete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        Op::TriggerFire {
            trigger_id,
            items,
            item_ids,
        } => fire_trigger(
            tx,
            mutation_id,
            trigger_id,
            items,
            item_ids,
            at,
            device_id,
            out,
        ),
        Op::HookFinish {
            hook_event_id,
            execution_id,
            task_id,
            status,
            summary,
        } => hook_finish(
            tx,
            mutation_id,
            hook_event_id,
            execution_id.as_deref(),
            task_id.as_deref(),
            status,
            summary.as_deref(),
            at,
            device_id,
            out,
        ),
    }
}

fn not_found(entity: &str, id: &str, op: &str) -> QsError {
    QsError::with_details(
        ErrorCode::NotFound,
        format!("{entity} not found"),
        json!({ "entity": entity, "entity_id": id, "op": op }),
    )
}

fn sql_to_json(value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(n) => Value::from(n),
        SqlValue::Real(f) => Value::from(f),
        SqlValue::Text(s) => Value::String(s),
        SqlValue::Blob(_) => Value::Null,
    }
}

/// 插一条任务（`task.create` / 触发器 plan / 种子共用）；返回新 id。
#[allow(clippy::too_many_arguments)]
fn create_task(
    tx: &Transaction<'_>,
    mutation_id: &str,
    draft: &TaskDraft,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<String, QsError> {
    let id = draft
        .id
        .clone()
        .unwrap_or_else(|| qs_core::new_id().to_string());
    let tags = draft
        .tags
        .as_ref()
        .map_or_else(|| "[]".to_owned(), ToString::to_string);
    let ext = draft
        .ext
        .as_ref()
        .map_or_else(|| "{}".to_owned(), ToString::to_string);
    tx.execute(
        "INSERT INTO tasks
           (id, rev, title, status, priority, group_id, due_at, tags, ext, sort, state,
            source_id, external_id, url, description, created_at, updated_at)
         VALUES (?1, 1, ?2, 'todo', ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9, ?10, ?11, ?12, ?13, ?13)",
        params![
            id,
            draft.title,
            draft.priority,
            draft.group_id,
            draft.due_at,
            tags,
            ext,
            draft.sort.unwrap_or(0),
            draft.source_id,
            draft.external_id,
            draft.url,
            draft.description,
            at
        ],
    )
    .map_err(db_err)?;
    // 带来源的任务自动建映射（ADR-0025）：一个 task 可合并多个外部对象，这里只建 1:1 的首条。
    // 已指向别的活跃任务时拒绝（否则会抢走映射、把别人的任务改成完成）；已解绑/软删的可以重绑。
    if let (Some(source_id), Some(external_id)) = (&draft.source_id, &draft.external_id) {
        let existing: Option<(Option<String>, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT task_id, unlinked_at, deleted_at FROM external_links
                 WHERE source_id = ?1 AND external_id = ?2",
                params![source_id, external_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO external_links
                       (id, source_id, external_id, task_id, created_at, updated_at,
                        last_task_updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?5)",
                    params![format!("el-{id}"), source_id, external_id, id, at],
                )
                .map_err(db_err)?;
            }
            Some((linked, unlinked, _deleted)) => {
                if linked.as_deref() != Some(id.as_str()) && unlinked.is_none() && linked.is_some()
                {
                    return Err(QsError::with_details(
                        ErrorCode::InvalidArgument,
                        format!("external object already linked: {source_id}/{external_id}"),
                        json!({ "entity": "external_link", "source_id": source_id,
                                "external_id": external_id, "task_id": linked }),
                    ));
                }
                tx.execute(
                    "UPDATE external_links
                     SET task_id = ?1, unlinked_at = NULL, deleted_at = NULL,
                         last_task_updated_at = ?2, updated_at = ?2
                     WHERE source_id = ?3 AND external_id = ?4",
                    params![id, at, source_id, external_id],
                )
                .map_err(db_err)?;
            }
        }
    }
    let mut fields = Map::new();
    fields.insert("title".to_owned(), diff_entry(None, Some(&draft.title)));
    fields.insert("status".to_owned(), diff_entry(None, Some("todo")));
    fields.insert("state".to_owned(), diff_entry(None, Some("open")));
    if let Some(group) = &draft.group_id {
        fields.insert("group_id".to_owned(), diff_entry(None, Some(group)));
    }
    if let Some(due) = &draft.due_at {
        fields.insert("due_at".to_owned(), diff_entry(None, Some(due)));
    }
    if let Some(priority) = &draft.priority {
        fields.insert("priority".to_owned(), diff_entry(None, Some(priority)));
    }
    if let Some(source) = &draft.source_id {
        fields.insert("source_id".to_owned(), diff_entry(None, Some(source)));
    }
    if let Some(external) = &draft.external_id {
        fields.insert("external_id".to_owned(), diff_entry(None, Some(external)));
    }
    if let Some(url) = &draft.url {
        fields.insert("url".to_owned(), diff_entry(None, Some(url)));
    }
    if let Some(description) = &draft.description {
        fields.insert(
            "description".to_owned(),
            diff_entry(None, Some(description)),
        );
    }
    if let Some(ext) = &draft.ext {
        // 变更日志里 ext 记 JSON 文本（diff_entry 只收字符串）。
        let ext_text = ext.to_string();
        fields.insert("ext".to_owned(), diff_entry(None, Some(&ext_text)));
    }
    fields.insert("created_at".to_owned(), diff_entry(None, Some(at)));
    push_change(
        tx,
        mutation_id,
        ck("task", &id, "task.create"),
        fields,
        at,
        device_id,
        out,
    )?;
    Ok(id)
}

/// 置任务为 done（`hook` 时同时写 `hook_done_at`）；已是 done 则 no-op。
#[allow(clippy::too_many_arguments)]
fn complete_task(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: &str,
    done_source: &str,
    hook: bool,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<bool, QsError> {
    let row = require_live_task(tx, id, "task.complete")?;
    if row.status == "done" {
        return Ok(false);
    }
    tx.execute(
        "UPDATE tasks SET status = 'done', state = 'done', completed_at = ?1, done_at = ?1,
                         done_source = ?2, hook_done_at = CASE WHEN ?3 = 1 THEN ?1 ELSE hook_done_at END,
                         rev = rev + 1, updated_at = ?1
         WHERE id = ?4",
        params![at, done_source, i64::from(hook), id],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    fields.insert(
        "status".to_owned(),
        diff_entry(Some(&row.status), Some("done")),
    );
    fields.insert(
        "state".to_owned(),
        diff_entry(row.state.as_deref(), Some("done")),
    );
    fields.insert("completed_at".to_owned(), diff_entry(None, Some(at)));
    fields.insert("done_at".to_owned(), diff_entry(None, Some(at)));
    fields.insert(
        "done_source".to_owned(),
        diff_entry(None, Some(done_source)),
    );
    if hook {
        fields.insert("hook_done_at".to_owned(), diff_entry(None, Some(at)));
    }
    push_change(
        tx,
        mutation_id,
        ck("task", id, "task.complete"),
        fields,
        at,
        device_id,
        out,
    )?;
    Ok(true)
}

/// 任务进入 `dispatched`（幂等）。
fn mark_dispatched(
    tx: &Transaction<'_>,
    mutation_id: &str,
    task_id: &str,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let row = require_live_task(tx, task_id, "dispatch")?;
    if row.state.as_deref() == Some("dispatched") || row.status == "done" {
        return Ok(());
    }
    tx.execute(
        "UPDATE tasks SET state = 'dispatched', rev = rev + 1, updated_at = ?1 WHERE id = ?2",
        params![at, task_id],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    fields.insert(
        "state".to_owned(),
        diff_entry(row.state.as_deref(), Some("dispatched")),
    );
    push_change(
        tx,
        mutation_id,
        ck("task", task_id, "task.update"),
        fields,
        at,
        device_id,
        out,
    )
}

/// 插一条派发单（`dispatch` op / 触发器 plan 共用）；返回新 id。
#[allow(clippy::too_many_arguments)]
#[allow(clippy::fn_params_excessive_bools)]
fn insert_dispatch(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: Option<String>,
    task_id: Option<String>,
    trigger_id: Option<String>,
    group_id: Option<String>,
    runner: Option<String>,
    repo: Option<String>,
    brief: Option<String>,
    auto_complete_task: bool,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<String, QsError> {
    let dispatch_id = id.unwrap_or_else(|| qs_core::new_id().to_string());
    tx.execute(
        "INSERT INTO dispatches
           (id, rev, task_id, group_id, trigger_id, status, runner, repo, brief,
            auto_complete_task, batch_id, created_at, updated_at)
         VALUES (?1, 1, ?2, ?3, ?4, 'pending', ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            dispatch_id,
            task_id,
            group_id,
            trigger_id,
            runner,
            repo,
            brief,
            i64::from(auto_complete_task),
            mutation_id,
            at
        ],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    if let Some(task_id) = &task_id {
        fields.insert("task_id".to_owned(), diff_entry(None, Some(task_id)));
    }
    if let Some(trigger_id) = &trigger_id {
        fields.insert("trigger_id".to_owned(), diff_entry(None, Some(trigger_id)));
    }
    if let Some(person) = &runner {
        fields.insert("runner".to_owned(), diff_entry(None, Some(person)));
    }
    if let Some(repo) = &repo {
        fields.insert("repo".to_owned(), diff_entry(None, Some(repo)));
    }
    if let Some(brief) = &brief {
        fields.insert("brief".to_owned(), diff_entry(None, Some(brief)));
    }
    fields.insert("status".to_owned(), diff_entry(None, Some("pending")));
    push_change(
        tx,
        mutation_id,
        ck("dispatch", &dispatch_id, "dispatch"),
        fields,
        at,
        device_id,
        out,
    )?;
    Ok(dispatch_id)
}

const ITEM_UPSERT_FIELDS: &[&str] = &[
    "source_id",
    "external_id",
    "kind",
    "title",
    "body",
    "url",
    "summary",
    "priority",
    "due_at",
    "actor",
    "tags",
    "group_hint",
    "status",
    "unread",
    "read_at",
    "received_at",
];

fn item_field_sql(key: &str, value: &Value) -> Result<SqlValue, QsError> {
    match key {
        "tags" => Ok(SqlValue::Text(value.to_string())),
        "unread" => Ok(SqlValue::Integer(i64::from(
            value.as_bool().unwrap_or(true),
        ))),
        "due_at" | "read_at" | "received_at" => match value {
            Value::Null => Ok(SqlValue::Null),
            Value::String(ts) => Ok(SqlValue::Text(normalize_ts(ts)?)),
            _ => Err(invalid_value(key)),
        },
        _ => Ok(json_to_sql(value)),
    }
}

fn apply_item_upsert(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: &Option<String>,
    fields: &Map<String, Value>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    for key in fields.keys() {
        if !ITEM_UPSERT_FIELDS.contains(&key.as_str()) {
            return Err(QsError::with_details(
                ErrorCode::InvalidArgument,
                format!("unknown field: {key}"),
                json!({ "op": "item.upsert", "field": key }),
            ));
        }
    }
    let existing: Option<String> = match id {
        Some(id) => tx
            .query_row(
                "SELECT id FROM items WHERE id = ?1 AND deleted_at IS NULL",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?,
        None => match (
            fields.get("source_id").and_then(Value::as_str),
            fields.get("external_id").and_then(Value::as_str),
        ) {
            (Some(source), Some(external)) => tx
                .query_row(
                    "SELECT id FROM items WHERE source_id = ?1 AND external_id = ?2 AND deleted_at IS NULL",
                    params![source, external],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?,
            _ => None,
        },
    };
    match existing {
        Some(item_id) => {
            let mut diff = Map::new();
            let mut sets: Vec<String> = Vec::new();
            let mut values: Vec<SqlValue> = Vec::new();
            for (key, value) in fields {
                let old: SqlValue = tx
                    .query_row(
                        &format!("SELECT {key} FROM items WHERE id = ?1"),
                        [&item_id],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                let new = item_field_sql(key, value)?;
                if old == new {
                    continue;
                }
                values.push(new.clone());
                sets.push(format!("{key} = ?{}", values.len()));
                diff.insert(
                    key.clone(),
                    json!({ "was": sql_to_json(old), "now": sql_to_json(new) }),
                );
            }
            if diff.is_empty() {
                return Ok(());
            }
            values.push(SqlValue::Text(at.to_owned()));
            let at_idx = values.len();
            values.push(SqlValue::Text(item_id.clone()));
            let sql = format!(
                "UPDATE items SET {}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
                sets.join(", "),
                at_idx,
                values.len()
            );
            tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
            push_change(
                tx,
                mutation_id,
                ck("item", &item_id, "item.updated"),
                diff,
                at,
                device_id,
                out,
            )
        }
        None => {
            let source = fields
                .get("source_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_value("source_id"))?;
            let external = fields
                .get("external_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_value("external_id"))?;
            let title = fields
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_value("title"))?;
            let item_id = id.clone().unwrap_or_else(|| qs_core::new_id().to_string());
            let kind = fields
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("message");
            let status = fields
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("new");
            let received_at = match fields.get("received_at") {
                Some(Value::String(ts)) => normalize_ts(ts)?,
                _ => at.to_owned(),
            };
            let mut columns = vec![
                "id",
                "rev",
                "source_id",
                "external_id",
                "kind",
                "title",
                "status",
                "unread",
                "received_at",
                "created_at",
                "updated_at",
            ];
            let mut values = vec![
                SqlValue::Text(item_id.clone()),
                SqlValue::Integer(1),
                SqlValue::Text(source.to_owned()),
                SqlValue::Text(external.to_owned()),
                SqlValue::Text(kind.to_owned()),
                SqlValue::Text(title.to_owned()),
                SqlValue::Text(status.to_owned()),
                SqlValue::Integer(1),
                SqlValue::Text(received_at),
                SqlValue::Text(at.to_owned()),
                SqlValue::Text(at.to_owned()),
            ];
            for key in [
                "body",
                "url",
                "summary",
                "priority",
                "due_at",
                "actor",
                "tags",
                "group_hint",
                "read_at",
                "unread",
            ] {
                if let Some(value) = fields.get(key) {
                    columns.push(key);
                    values.push(item_field_sql(key, value)?);
                }
            }
            let placeholders = (1..=columns.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO items ({}) VALUES ({placeholders})",
                columns.join(", ")
            );
            tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
            let mut change = Map::new();
            change.insert("title".to_owned(), diff_entry(None, Some(title)));
            change.insert("source_id".to_owned(), diff_entry(None, Some(source)));
            change.insert("external_id".to_owned(), diff_entry(None, Some(external)));
            change.insert("status".to_owned(), diff_entry(None, Some(status)));
            push_change(
                tx,
                mutation_id,
                ck("item", &item_id, "item.created"),
                change,
                at,
                device_id,
                out,
            )
        }
    }
}

fn apply_trigger_update(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: &str,
    fields: &Map<String, Value>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let Some(current) = chain::load_trigger_conn(tx, id)? else {
        return Err(not_found("trigger", id, "trigger.update"));
    };
    let mut diff = Map::new();
    let mut sets: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();
    for (key, value) in fields {
        let (old, new, sql_value) = match key.as_str() {
            "name" => {
                let new = value
                    .as_str()
                    .ok_or_else(|| invalid_value("name"))?
                    .to_owned();
                (
                    Value::String(current.name.clone()),
                    Value::String(new.clone()),
                    SqlValue::Text(new),
                )
            }
            "enabled" => {
                let new = value.as_bool().ok_or_else(|| invalid_value("enabled"))?;
                (
                    Value::Bool(current.enabled),
                    Value::Bool(new),
                    SqlValue::Integer(i64::from(new)),
                )
            }
            "dry_run" => {
                let new = value.as_bool().ok_or_else(|| invalid_value("dry_run"))?;
                (
                    Value::Bool(current.dry_run),
                    Value::Bool(new),
                    SqlValue::Integer(i64::from(new)),
                )
            }
            "when" => (
                current.when.clone(),
                value.clone(),
                SqlValue::Text(value.to_string()),
            ),
            "then" => (
                current.then.clone(),
                value.clone(),
                SqlValue::Text(value.to_string()),
            ),
            "cooldown_s" => {
                let new = value.as_i64().ok_or_else(|| invalid_value("cooldown_s"))?;
                (
                    Value::from(current.cooldown_s),
                    Value::from(new),
                    SqlValue::Integer(new),
                )
            }
            "max_per_batch" => {
                let new = value
                    .as_i64()
                    .ok_or_else(|| invalid_value("max_per_batch"))?;
                (
                    Value::from(current.max_per_batch),
                    Value::from(new),
                    SqlValue::Integer(new),
                )
            }
            other => {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    format!("unknown field: {other}"),
                    json!({ "op": "trigger.update", "field": other }),
                ));
            }
        };
        if old == new {
            continue;
        }
        diff.insert(key.clone(), json!({ "was": old, "now": new }));
        values.push(sql_value);
        sets.push(format!("{key} = ?{}", values.len()));
    }
    if diff.is_empty() {
        return Ok(());
    }
    values.push(SqlValue::Text(at.to_owned()));
    let at_idx = values.len();
    values.push(SqlValue::Text(id.to_owned()));
    let sql = format!(
        "UPDATE triggers SET {}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
        sets.join(", "),
        at_idx,
        values.len()
    );
    tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
    push_change(
        tx,
        mutation_id,
        ck("trigger", id, "trigger.update"),
        diff,
        at,
        device_id,
        out,
    )
}

/// ingest 落库后自动评估触发器（ADR-0015）：enabled && !dry_run 且命中本次变化条目时，
/// 以 `{source_mutation}:{trigger_id}` 为 fire 批次 id 执行 then 计划；同 ingest 重放不二次执行。
pub(crate) fn auto_fire_after_ingest(
    tx: &Transaction<'_>,
    source_mutation: &str,
    item_ids: &[String],
    at: &str,
) -> Result<(), QsError> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let items = chain::load_items_conn(tx, item_ids)?;
    if items.is_empty() {
        return Ok(());
    }
    let trigger_ids: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT id FROM triggers
                  WHERE enabled = 1 AND dry_run = 0 AND deleted_at IS NULL
                  ORDER BY created_at, id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    for trigger_id in trigger_ids {
        let Some(trigger) = chain::load_trigger_conn(tx, &trigger_id)? else {
            continue;
        };
        if chain::in_cooldown(&trigger, at) {
            continue;
        }
        if !items.iter().any(|item| chain::matches(&trigger.when, item)) {
            continue;
        }
        let fire_id = format!("{source_mutation}:{trigger_id}");
        let exists = tx
            .query_row("SELECT 1 FROM mutations WHERE id = ?1", [&fire_id], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map_err(db_err)?
            .is_some();
        if exists {
            continue;
        }
        let request = json!({
            "kind": "trigger.fire.auto",
            "source_mutation": source_mutation,
            "trigger": trigger_id,
        })
        .to_string();
        tx.execute(
            "INSERT INTO mutations (id, kind, undo_of, request, result, actor, created_at, applied_at)
             VALUES (?1, 'system', NULL, ?2, '{}', 'trigger', ?3, ?3)",
            params![fire_id, request, at],
        )
        .map_err(db_err)?;
        let mut changes: Vec<Value> = Vec::new();
        fire_trigger(
            tx,
            &fire_id,
            &trigger_id,
            &items,
            &[],
            at,
            "ingest",
            &mut changes,
        )?;
        let result = json!({
            "kind": "trigger.fire.auto",
            "trigger_id": trigger_id,
            "source_mutation": source_mutation,
            "changes": changes.len(),
        })
        .to_string();
        tx.execute(
            "UPDATE mutations SET result = ?1 WHERE id = ?2",
            params![result, fire_id],
        )
        .map_err(db_err)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fire_trigger(
    tx: &Transaction<'_>,
    mutation_id: &str,
    trigger_id: &str,
    items: &[Value],
    item_ids: &[String],
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let Some(trigger) = chain::load_trigger_conn(tx, trigger_id)? else {
        return Err(not_found("trigger", trigger_id, "trigger.fire"));
    };
    if !trigger.enabled {
        return Err(QsError::with_details(
            ErrorCode::Forbidden,
            "trigger is disabled",
            json!({ "entity": "trigger", "entity_id": trigger_id }),
        ));
    }
    let candidates: Vec<Value> = if items.is_empty() {
        chain::load_items_conn(tx, item_ids)?
    } else {
        items.to_vec()
    };
    if chain::in_cooldown(&trigger, at) {
        chain::write_log(
            tx,
            &qs_core::new_id().to_string(),
            "debug",
            "trigger",
            Some(mutation_id),
            Some(trigger_id),
            Some(mutation_id),
            None,
            None,
            "trigger in cooldown; skipped",
            &json!({ "cooldown_s": trigger.cooldown_s, "last_fired_at": trigger.last_fired_at }),
            at,
        )?;
        return Ok(());
    }
    let hits: Vec<&Value> = candidates
        .iter()
        .filter(|item| chain::matches(&trigger.when, item))
        .take(trigger.max_per_batch.max(0) as usize)
        .collect();
    let matched: Vec<Value> = hits.iter().map(|item| item["id"].clone()).collect();
    if trigger.dry_run {
        let plans: Vec<Value> = hits
            .iter()
            .map(|item| chain::plan_for(&trigger.then, item, &trigger, at))
            .collect();
        chain::write_log(
            tx,
            &qs_core::new_id().to_string(),
            "info",
            "trigger",
            Some(mutation_id),
            Some(trigger_id),
            Some(mutation_id),
            None,
            None,
            &format!("dry-run: matched {} item(s), plan not applied", hits.len()),
            &json!({ "matched": matched, "plans": plans }),
            at,
        )?;
        return Ok(());
    }
    let mut created: Vec<Value> = Vec::new();
    for item in &hits {
        let plan = chain::plan_for(&trigger.then, item, &trigger, at);
        let task = &plan["task"];
        let priority = task["priority"].as_str().map(str::to_owned);
        let mut task_id = task["id"].as_str().map(str::to_owned);
        if plan["action"] == "dispatch" {
            if task_id.is_none() {
                let draft = TaskDraft {
                    id: None,
                    title: task["title"].as_str().unwrap_or("未命名派发").to_owned(),
                    priority,
                    group_id: None,
                    due_at: None,
                    source_id: None,
                    external_id: None,
                    url: None,
                    description: None,
                    ext: None,
                    tags: None,
                    sort: None,
                };
                let id = create_task(tx, mutation_id, &draft, at, device_id, out)?;
                created.push(json!({ "type": "task", "id": id }));
                task_id = Some(id);
            }
            let dispatch = &plan["dispatch"];
            let dispatch_id = insert_dispatch(
                tx,
                mutation_id,
                None,
                task_id.clone(),
                Some(trigger.id.clone()),
                None,
                dispatch["runner"].as_str().map(str::to_owned),
                dispatch["repo"].as_str().map(str::to_owned),
                dispatch["brief"].as_str().map(str::to_owned),
                dispatch["auto_complete_task"].as_bool().unwrap_or(true),
                at,
                device_id,
                out,
            )?;
            created.push(json!({ "type": "dispatch", "id": dispatch_id }));
            if let Some(task_id) = &task_id {
                mark_dispatched(tx, mutation_id, task_id, at, device_id, out)?;
            }
        } else {
            let draft = TaskDraft {
                id: None,
                title: task["title"].as_str().unwrap_or("未命名待办").to_owned(),
                priority,
                group_id: None,
                due_at: task["due_at"].as_str().map(str::to_owned),
                source_id: None,
                external_id: None,
                url: None,
                description: None,
                ext: None,
                tags: None,
                sort: None,
            };
            let id = create_task(tx, mutation_id, &draft, at, device_id, out)?;
            created.push(json!({ "type": "task", "id": id }));
        }
    }
    let fire_count = trigger.fire_count + hits.len() as i64;
    let ok_count = trigger.ok_count + hits.len() as i64;
    tx.execute(
        "UPDATE triggers SET last_fired_at = ?1, fire_count = ?2, ok_count = ?3,
                             rev = rev + 1, updated_at = ?1
         WHERE id = ?4",
        params![at, fire_count, ok_count, trigger_id],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    fields.insert(
        "last_fired_at".to_owned(),
        diff_entry(trigger.last_fired_at.as_deref(), Some(at)),
    );
    fields.insert(
        "fire_count".to_owned(),
        diff_entry(
            Some(&trigger.fire_count.to_string()),
            Some(&fire_count.to_string()),
        ),
    );
    fields.insert(
        "ok_count".to_owned(),
        diff_entry(
            Some(&trigger.ok_count.to_string()),
            Some(&ok_count.to_string()),
        ),
    );
    push_change(
        tx,
        mutation_id,
        ck("trigger", trigger_id, "trigger.fire"),
        fields,
        at,
        device_id,
        out,
    )?;
    chain::write_log(
        tx,
        &qs_core::new_id().to_string(),
        "info",
        "trigger",
        Some(mutation_id),
        Some(trigger_id),
        Some(mutation_id),
        None,
        None,
        &format!(
            "matched {} item(s), applied {} change(s)",
            hits.len(),
            created.len()
        ),
        &json!({ "matched": matched, "created": created }),
        at,
    )
}

#[allow(clippy::too_many_arguments)]
fn hook_finish(
    tx: &Transaction<'_>,
    mutation_id: &str,
    hook_event_id: &str,
    execution_id: Option<&str>,
    task_id: Option<&str>,
    status: &str,
    summary: Option<&str>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    // 幂等：同一 hook_event_id 的重复回调只处理一次（唯一索引兜底）。
    let seen: Option<String> = tx
        .query_row(
            "SELECT id FROM logs WHERE hook_event_id = ?1",
            [hook_event_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if seen.is_some() {
        return Ok(());
    }
    let execution: Option<(String, Option<String>, Option<String>)> = match execution_id {
        Some(id) => tx
            .query_row(
                "SELECT id, task_id, dispatch_id FROM executions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?,
        None => None,
    };
    if execution_id.is_some() && execution.is_none() {
        return Err(not_found(
            "execution",
            execution_id.unwrap_or_default(),
            "hook.finish",
        ));
    }
    let mut resolved_task = task_id.map(str::to_owned);
    if resolved_task.is_none() {
        resolved_task = execution.as_ref().and_then(|(_, task, _)| task.clone());
    }
    let mut auto_complete = true;
    let mut dispatch_id: Option<String> = None;
    if let Some((_, _, id)) = &execution {
        dispatch_id = id.clone();
    }
    if let Some(id) = &dispatch_id {
        let row: Option<(Option<String>, i64)> = tx
            .query_row(
                "SELECT task_id, auto_complete_task FROM dispatches
                 WHERE id = ?1 AND deleted_at IS NULL",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        if let Some((task, auto)) = row {
            auto_complete = auto != 0;
            if resolved_task.is_none() {
                resolved_task = task;
            }
        }
    }
    let mut recorded = false;
    if let Some((id, _, _)) = &execution {
        let new_status = if status == "failed" { "failed" } else { "done" };
        tx.execute(
            "UPDATE executions SET status = ?1, ended_at = ?2, summary = COALESCE(?3, summary),
                                   hook_event_id = ?4, hook_done_at = ?2,
                                   rev = rev + 1, updated_at = ?2
             WHERE id = ?5",
            params![new_status, at, summary, hook_event_id, id],
        )
        .map_err(db_err)?;
        let mut fields = Map::new();
        fields.insert(
            "status".to_owned(),
            diff_entry(Some("running"), Some(new_status)),
        );
        fields.insert("ended_at".to_owned(), diff_entry(None, Some(at)));
        if let Some(summary) = summary {
            fields.insert("summary".to_owned(), diff_entry(None, Some(summary)));
        }
        fields.insert(
            "hook_event_id".to_owned(),
            diff_entry(None, Some(hook_event_id)),
        );
        fields.insert("hook_done_at".to_owned(), diff_entry(None, Some(at)));
        push_change(
            tx,
            mutation_id,
            ck("execution", id, "execution.finished"),
            fields,
            at,
            device_id,
            out,
        )?;
        recorded = true;
    }
    if status == "done"
        && auto_complete
        && let Some(task) = &resolved_task
    {
        complete_task(tx, mutation_id, task, "hook", true, at, device_id, out)?;
        recorded = true;
    }
    if !recorded && resolved_task.is_none() {
        return Err(QsError::with_details(
            ErrorCode::NotFound,
            "hook.finish resolved no execution or task",
            json!({ "entity": "hook", "hook_event_id": hook_event_id }),
        ));
    }
    let level = if status == "failed" { "warn" } else { "info" };
    chain::write_log(
        tx,
        &qs_core::new_id().to_string(),
        level,
        "hook",
        Some(mutation_id),
        None,
        Some(mutation_id),
        execution.as_ref().map(|(id, _, _)| id.as_str()),
        Some(hook_event_id),
        &format!("hook finished: {status}"),
        &json!({
            "status": status,
            "task_id": resolved_task,
            "auto_complete_task": auto_complete,
            "summary": summary,
        }),
        at,
    )
}

fn batch_actor(ops: &[Op]) -> &'static str {
    if ops.iter().any(|op| {
        matches!(
            op,
            Op::TriggerCreate { .. }
                | Op::TriggerUpdate { .. }
                | Op::TriggerDelete { .. }
                | Op::TriggerFire { .. }
        )
    }) {
        "trigger"
    } else if ops.iter().any(|op| matches!(op, Op::HookFinish { .. })) {
        "hook"
    } else {
        "user"
    }
}

/// 批量手动排序：先全量校验（任一 id 不存在/已删除则整批失败、不落任何行），
/// 再按 ids 顺序把 sort 写成 0,1,2…；每行一条 `task.reorder` change，整批可 undo。
fn apply_reorder(
    tx: &Transaction<'_>,
    mutation_id: &str,
    ids: &[String],
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids {
        rows.push(require_live_task(tx, id, "task.reorder")?);
    }
    for (index, row) in rows.into_iter().enumerate() {
        let new_sort = index as i64;
        let id = &ids[index];
        tx.execute(
            "UPDATE tasks SET sort = ?1, rev = rev + 1, updated_at = ?2 WHERE id = ?3",
            params![new_sort, at, id],
        )
        .map_err(db_err)?;
        let mut fields = Map::new();
        fields.insert(
            "sort".to_owned(),
            json!({ "was": Value::from(row.sort), "now": Value::from(new_sort) }),
        );
        push_change(
            tx,
            mutation_id,
            ck("task", id, "task.reorder"),
            fields,
            at,
            device_id,
            out,
        )?;
    }
    Ok(())
}

/// 合成任务组：建一个组行（父任务），再让子项的 `bundle_id` 指向它。
///
/// 组行是**普通任务**（能带标题/描述/执行绑定），列表靠「有没有子项指向我」认出它是组。
/// 层次只允许一层：子项本身不能再有子项，子项也不能已经在别的组里。
#[allow(clippy::too_many_arguments)]
fn apply_bundle(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: Option<&str>,
    ids: &[String],
    title: Option<&str>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let mut rows = Vec::with_capacity(ids.len());
    for child in ids {
        let row = require_live_task(tx, child, "task.bundle")?;
        if row.bundle_id.is_some() {
            return Err(QsError::with_details(
                ErrorCode::InvalidArgument,
                "task is already in a bundle",
                json!({ "op": "task.bundle", "entity": "task", "entity_id": child }),
            ));
        }
        rows.push(row);
    }
    let parent = id.map_or_else(|| qs_core::new_id().to_string(), str::to_owned);
    if load_task(tx, &parent)?.is_some() {
        return Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            "bundle id already exists",
            json!({ "op": "task.bundle", "entity": "task", "entity_id": parent }),
        ));
    }
    // 标题默认取第一项的标题，多于一项时补「等 N 项」——不弹窗也能有个能读的名字。
    let title = match title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.to_owned(),
        None if ids.len() > 1 => format!("{} 等 {} 项", rows[0].title, ids.len()),
        None => rows[0].title.clone(),
    };
    // 组行排在子项前面（子项顺序不变）。
    let sort = rows.iter().map(|row| row.sort).min().unwrap_or(0) - 1;
    tx.execute(
        "INSERT INTO tasks
           (id, rev, title, status, priority, group_id, due_at, tags, ext, sort, state,
            created_at, updated_at)
         VALUES (?1, 1, ?2, 'todo', NULL, ?3, NULL, '[]', '{}', ?4, 'open', ?5, ?5)",
        params![parent, title, rows[0].group_id, sort, at],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    fields.insert("title".to_owned(), diff_entry(None, Some(&title)));
    fields.insert("status".to_owned(), diff_entry(None, Some("todo")));
    fields.insert("state".to_owned(), diff_entry(None, Some("open")));
    fields.insert("created_at".to_owned(), diff_entry(None, Some(at)));
    push_change(
        tx,
        mutation_id,
        ck("task", &parent, "task.bundle"),
        fields,
        at,
        device_id,
        out,
    )?;
    for child in ids {
        tx.execute(
            "UPDATE tasks SET bundle_id = ?1, rev = rev + 1, updated_at = ?2 WHERE id = ?3",
            params![parent, at, child],
        )
        .map_err(db_err)?;
        let mut fields = Map::new();
        fields.insert(
            "bundle_id".to_owned(),
            json!({ "was": Value::Null, "now": Value::String(parent.clone()) }),
        );
        push_change(
            tx,
            mutation_id,
            ck("task", child, "task.bundle"),
            fields,
            at,
            device_id,
            out,
        )?;
    }
    Ok(())
}

/// 解散任务组：子项清空 `bundle_id` 回到列表，组行本身软删（它只是组的载体）。
fn apply_unbundle(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: &str,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    require_live_task(tx, id, "task.unbundle")?;
    let children: Vec<String> = {
        let mut statement = tx
            .prepare(
                "SELECT id FROM tasks WHERE bundle_id = ?1 AND deleted_at IS NULL ORDER BY sort, id",
            )
            .map_err(db_err)?;
        let rows = statement
            .query_map([id], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?
    };
    if children.is_empty() {
        return Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            "task is not a bundle",
            json!({ "op": "task.unbundle", "entity": "task", "entity_id": id }),
        ));
    }
    for child in &children {
        tx.execute(
            "UPDATE tasks SET bundle_id = NULL, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
            params![at, child],
        )
        .map_err(db_err)?;
        let mut fields = Map::new();
        fields.insert(
            "bundle_id".to_owned(),
            json!({ "was": Value::String(id.to_owned()), "now": Value::Null }),
        );
        push_change(
            tx,
            mutation_id,
            ck("task", child, "task.unbundle"),
            fields,
            at,
            device_id,
            out,
        )?;
    }
    tx.execute(
        "UPDATE tasks SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
        params![at, id],
    )
    .map_err(db_err)?;
    let mut fields = Map::new();
    fields.insert(
        "deleted_at".to_owned(),
        json!({ "was": Value::Null, "now": Value::String(at.to_owned()) }),
    );
    push_change(
        tx,
        mutation_id,
        ck("task", id, "task.unbundle"),
        fields,
        at,
        device_id,
        out,
    )
}

fn apply_update(
    tx: &Transaction<'_>,
    mutation_id: &str,
    id: &str,
    fields: &Map<String, Value>,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let row = require_live_task(tx, id, "task.update")?;
    let mut diff = Map::new();
    let mut sets: Vec<(String, SqlValue)> = Vec::new();
    for (field, value) in fields {
        let (old_json, new_json, sql_value) = match field.as_str() {
            "title" => {
                let new = value
                    .as_str()
                    .ok_or_else(|| invalid_value(field))?
                    .to_owned();
                (
                    Value::String(row.title.clone()),
                    Value::String(new.clone()),
                    SqlValue::Text(new),
                )
            }
            "priority" => {
                let new = opt_str(value)?;
                (
                    row.priority.clone().map_or(Value::Null, Value::String),
                    new.clone().map_or(Value::Null, Value::String),
                    new.map_or(SqlValue::Null, SqlValue::Text),
                )
            }
            "group_id" => {
                let new = opt_str(value)?;
                (
                    row.group_id.clone().map_or(Value::Null, Value::String),
                    new.clone().map_or(Value::Null, Value::String),
                    new.map_or(SqlValue::Null, SqlValue::Text),
                )
            }
            "due_at" => {
                let new = opt_str(value)?;
                (
                    row.due_at.clone().map_or(Value::Null, Value::String),
                    new.clone().map_or(Value::Null, Value::String),
                    new.map_or(SqlValue::Null, SqlValue::Text),
                )
            }
            "tags" => {
                let old = serde_json::from_str(&row.tags).unwrap_or(Value::Null);
                (old, value.clone(), SqlValue::Text(value.to_string()))
            }
            "url" => {
                let new = opt_str(value)?.and_then(|s| normalize_url(&s));
                (
                    row.url.clone().map_or(Value::Null, Value::String),
                    new.clone().map_or(Value::Null, Value::String),
                    new.map_or(SqlValue::Null, SqlValue::Text),
                )
            }
            "description" => {
                let new = opt_str(value)?;
                (
                    row.description.clone().map_or(Value::Null, Value::String),
                    new.clone().map_or(Value::Null, Value::String),
                    new.map_or(SqlValue::Null, SqlValue::Text),
                )
            }
            "sort" => {
                let new = value.as_i64().ok_or_else(|| invalid_value(field))?;
                (
                    Value::from(row.sort),
                    Value::from(new),
                    SqlValue::Integer(new),
                )
            }
            other => {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    format!("unknown field: {other}"),
                    json!({ "field": other }),
                ));
            }
        };
        if old_json == new_json {
            continue;
        }
        diff.insert(field.clone(), json!({ "was": old_json, "now": new_json }));
        sets.push((field.clone(), sql_value));
    }
    if diff.is_empty() {
        return Ok(());
    }
    let assignments = sets
        .iter()
        .enumerate()
        .map(|(i, (col, _))| format!("{col} = ?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "UPDATE tasks SET {assignments}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
        sets.len() + 1,
        sets.len() + 2
    );
    let mut values: Vec<SqlValue> = sets.into_iter().map(|(_, v)| v).collect();
    values.push(SqlValue::Text(at.to_owned()));
    values.push(SqlValue::Text(id.to_owned()));
    tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
    push_change(
        tx,
        mutation_id,
        ck("task", id, "task.update"),
        diff,
        at,
        device_id,
        out,
    )
}

fn opt_str(value: &Value) -> Result<Option<String>, QsError> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(invalid_value("field")),
    }
}

fn invalid_value(field: &str) -> QsError {
    QsError::with_details(
        ErrorCode::InvalidArgument,
        format!("invalid value for {field}"),
        json!({ "field": field }),
    )
}

// ---------- 撤销 ----------

struct ChangeRow {
    entity: String,
    entity_id: String,
    op: String,
    fields: Map<String, Value>,
}

fn load_batch_changes(tx: &Transaction<'_>, mutation_id: &str) -> Result<Vec<ChangeRow>, QsError> {
    let mut stmt = tx
        .prepare(
            "SELECT entity, entity_id, op, fields FROM changes
             WHERE mutation_id = ?1 ORDER BY seq",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([mutation_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    rows.into_iter()
        .map(|(entity, entity_id, op, fields)| {
            let fields: Map<String, Value> = serde_json::from_str(&fields).unwrap_or_default();
            Ok(ChangeRow {
                entity,
                entity_id,
                op,
                fields,
            })
        })
        .collect()
}

fn later_change_touching(
    tx: &Transaction<'_>,
    entity: &str,
    entity_id: &str,
    field: &str,
    after_at: &str,
    exclude_mutation: &str,
) -> Result<Option<Value>, QsError> {
    let mut stmt = tx
        .prepare(
            "SELECT c.mutation_id, c.fields, c.at FROM changes c
             JOIN mutations m ON m.id = c.mutation_id
             WHERE c.entity = ?1 AND c.entity_id = ?2 AND c.mutation_id != ?3
               AND (m.applied_at > ?4
                    OR (m.applied_at = ?4
                        AND m.rowid > (SELECT rowid FROM mutations WHERE id = ?3)))
             ORDER BY c.seq",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(
            params![entity, entity_id, exclude_mutation, after_at],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    for (mutation_id, fields, at) in rows {
        let fields: Map<String, Value> = serde_json::from_str(&fields).unwrap_or_default();
        if fields.contains_key(field) {
            return Ok(Some(json!({
                "entity": entity,
                "entity_id": entity_id,
                "field": field,
                "conflicting_mutation_id": mutation_id,
                "at": at,
            })));
        }
    }
    Ok(None)
}

fn invert_change(
    tx: &Transaction<'_>,
    undo_id: &str,
    change: &ChangeRow,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    match change.op.as_str() {
        "task.create" => {
            // 撤销 create = 软删该行。
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.delete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "task.delete" => {
            tx.execute(
                "UPDATE tasks SET deleted_at = NULL, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let was = change
                .fields
                .get("deleted_at")
                .and_then(|v| v["now"].as_str())
                .map(str::to_owned);
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(was.as_deref(), None));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.restore"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "task.complete" => {
            tx.execute(
                "UPDATE tasks SET status = 'todo', completed_at = NULL, done_source = NULL,
                                 rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("status".to_owned(), diff_entry(Some("done"), Some("todo")));
            fields.insert("completed_at".to_owned(), diff_entry(Some(at), None));
            fields.insert("done_source".to_owned(), diff_entry(Some("user"), None));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.reopen"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "task.reopen" => {
            tx.execute(
                "UPDATE tasks SET status = 'done', completed_at = ?1, done_source = 'user',
                                 rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("status".to_owned(), diff_entry(Some("todo"), Some("done")));
            fields.insert("completed_at".to_owned(), diff_entry(None, Some(at)));
            fields.insert("done_source".to_owned(), diff_entry(None, Some("user")));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.complete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "task.reorder" => {
            // 批量重排的补偿：整批把 sort 写回旧值（一个 undo 批次内逐行补偿）。
            let Some(entry) = change.fields.get("sort") else {
                return Ok(());
            };
            let was = entry["was"].clone();
            let now = entry["now"].clone();
            tx.execute(
                "UPDATE tasks SET sort = ?1, rev = rev + 1, updated_at = ?2 WHERE id = ?3",
                params![json_to_sql(&was), at, &change.entity_id],
            )
            .map_err(db_err)?;
            let mut diff = Map::new();
            diff.insert("sort".to_owned(), json!({ "was": now, "now": was }));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.reorder"),
                diff,
                at,
                device_id,
                out,
            )
        }
        "task.update" => {
            let mut sets: Vec<String> = Vec::new();
            let mut values: Vec<SqlValue> = Vec::new();
            let mut diff = Map::new();
            for (field, entry) in &change.fields {
                if !TASK_PATCH_FIELDS.contains(&field.as_str()) {
                    continue;
                }
                let was = entry["was"].clone();
                let now = entry["now"].clone();
                values.push(json_to_sql(&was));
                sets.push(format!("{field} = ?{}", values.len()));
                diff.insert(field.clone(), json!({ "was": now, "now": was }));
            }
            if sets.is_empty() {
                return Ok(());
            }
            values.push(SqlValue::Text(at.to_owned()));
            let at_idx = values.len();
            values.push(SqlValue::Text(change.entity_id.clone()));
            let sql = format!(
                "UPDATE tasks SET {}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
                sets.join(", "),
                at_idx,
                values.len()
            );
            tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.update"),
                diff,
                at,
                device_id,
                out,
            )
        }
        "task.restore" => {
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("task", &change.entity_id, "task.delete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "execution.finished" => {
            tx.execute(
                "UPDATE executions SET status = 'running', ended_at = NULL, summary = NULL,
                                       hook_event_id = NULL, hook_done_at = NULL,
                                       rev = rev + 1, updated_at = ?1
                 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert(
                "status".to_owned(),
                diff_entry(Some("done"), Some("running")),
            );
            fields.insert("ended_at".to_owned(), diff_entry(Some(at), None));
            fields.insert("hook_event_id".to_owned(), diff_entry(None, None));
            fields.insert("hook_done_at".to_owned(), diff_entry(Some(at), None));
            push_change(
                tx,
                undo_id,
                ck("execution", &change.entity_id, "execution.finished"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "dispatch" => {
            tx.execute(
                "UPDATE dispatches SET deleted_at = ?1, rev = rev + 1, updated_at = ?1
                 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("dispatch", &change.entity_id, "dispatch"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "triage.recorded" => {
            tx.execute(
                "UPDATE triage SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            if let Some(item_id) = change.fields["item_id"]["now"].as_str() {
                tx.execute(
                    "UPDATE items SET status = 'new', rev = rev + 1, updated_at = ?1
                     WHERE id = ?2 AND status = 'triaged'",
                    params![at, item_id],
                )
                .map_err(db_err)?;
            }
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("triage", &change.entity_id, "triage.recorded"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "trigger.create" => {
            tx.execute(
                "UPDATE triggers SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("trigger", &change.entity_id, "trigger.delete"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "trigger.delete" => {
            tx.execute(
                "UPDATE triggers SET deleted_at = NULL, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let was = change
                .fields
                .get("deleted_at")
                .and_then(|v| v["now"].as_str())
                .map(str::to_owned);
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(was.as_deref(), None));
            push_change(
                tx,
                undo_id,
                ck("trigger", &change.entity_id, "trigger.update"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "trigger.update" => invert_patch(
            tx,
            undo_id,
            change,
            "triggers",
            &[
                "name",
                "enabled",
                "dry_run",
                "when_json",
                "then_json",
                "cooldown_s",
                "max_per_batch",
            ],
            "trigger",
            "trigger.update",
            at,
            device_id,
            out,
        ),
        "trigger.fire" => {
            let mut sets: Vec<String> = Vec::new();
            let mut values: Vec<SqlValue> = Vec::new();
            let mut diff = Map::new();
            for field in ["last_fired_at", "fire_count", "ok_count"] {
                let was = change.fields[field]["was"].clone();
                let now = change.fields[field]["now"].clone();
                values.push(json_to_sql(&was));
                sets.push(format!("{field} = ?{}", values.len()));
                diff.insert(field.to_owned(), json!({ "was": now, "now": was }));
            }
            values.push(SqlValue::Text(at.to_owned()));
            let at_idx = values.len();
            values.push(SqlValue::Text(change.entity_id.clone()));
            let sql = format!(
                "UPDATE triggers SET {}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
                sets.join(", "),
                at_idx,
                values.len()
            );
            tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
            push_change(
                tx,
                undo_id,
                ck("trigger", &change.entity_id, "trigger.fire"),
                diff,
                at,
                device_id,
                out,
            )
        }
        "item.created" => {
            tx.execute(
                "UPDATE items SET deleted_at = ?1, rev = rev + 1, updated_at = ?1 WHERE id = ?2",
                params![at, change.entity_id],
            )
            .map_err(db_err)?;
            let mut fields = Map::new();
            fields.insert("deleted_at".to_owned(), diff_entry(None, Some(at)));
            push_change(
                tx,
                undo_id,
                ck("item", &change.entity_id, "item.updated"),
                fields,
                at,
                device_id,
                out,
            )
        }
        "item.updated" => invert_patch(
            tx,
            undo_id,
            change,
            "items",
            &[
                "source_id",
                "external_id",
                "kind",
                "title",
                "body",
                "url",
                "summary",
                "priority",
                "due_at",
                "actor",
                "tags",
                "group_hint",
                "status",
                "unread",
                "read_at",
                "received_at",
            ],
            "item",
            "item.updated",
            at,
            device_id,
            out,
        ),
        _ => Err(QsError::with_details(
            ErrorCode::InternalError,
            format!("cannot invert op: {}", change.op),
            json!({ "op": change.op }),
        )),
    }
}

/// 通用「把 `was` 写回」逆操作（只处理白名单列）。
#[allow(clippy::too_many_arguments)]
fn invert_patch(
    tx: &Transaction<'_>,
    undo_id: &str,
    change: &ChangeRow,
    table: &str,
    columns: &[&str],
    entity: &str,
    op: &str,
    at: &str,
    device_id: &str,
    out: &mut Vec<Value>,
) -> Result<(), QsError> {
    let mut sets: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();
    let mut diff = Map::new();
    for column in columns {
        let Some(entry) = change.fields.get(*column) else {
            continue;
        };
        let was = entry["was"].clone();
        let now = entry["now"].clone();
        values.push(json_to_sql(&was));
        sets.push(format!("{column} = ?{}", values.len()));
        diff.insert((*column).to_owned(), json!({ "was": now, "now": was }));
    }
    if sets.is_empty() {
        return Ok(());
    }
    values.push(SqlValue::Text(at.to_owned()));
    let at_idx = values.len();
    values.push(SqlValue::Text(change.entity_id.clone()));
    let sql = format!(
        "UPDATE {table} SET {}, rev = rev + 1, updated_at = ?{} WHERE id = ?{}",
        sets.join(", "),
        at_idx,
        values.len()
    );
    tx.execute(&sql, params_from_iter(values)).map_err(db_err)?;
    push_change(
        tx,
        undo_id,
        ck(entity, &change.entity_id, op),
        diff,
        at,
        device_id,
        out,
    )
}

fn json_to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map_or(SqlValue::Null, SqlValue::Integer),
        other => SqlValue::Text(other.to_string()),
    }
}

// ---------- 结果/工具 ----------

fn outcome_from_stored(mutation_id: &str, stored_result: &str) -> Result<BatchOutcome, QsError> {
    let value: Value = serde_json::from_str(stored_result)
        .map_err(|_| QsError::new(ErrorCode::InternalError, "corrupt mutation result"))?;
    let changes = value["changes"].as_array().cloned().unwrap_or_default();
    let undo_hint = value.get("undo_hint").cloned().filter(|v| !v.is_null());
    Ok(BatchOutcome {
        mutation_id: Some(mutation_id.to_owned()),
        changes,
        undo_hint,
        replayed: true,
    })
}

fn undo_hint_value(mutation_id: &str, applied_at: &str, is_create: bool) -> Value {
    let days = if is_create { 7 } else { 90 };
    let until = time::parse_ts(applied_at)
        .ok()
        .and_then(|at| at.checked_add(::time::Duration::days(days)))
        .map(time::format_ts)
        .unwrap_or_else(|| applied_at.to_owned());
    json!({ "kind": "undo", "mutation_id": mutation_id, "undoable_until": until })
}

/// 规范化 JSON：对象键排序、紧凑输出，用于幂等比对。
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let body = keys
                .into_iter()
                .map(|key| format!("{key}:{}", canonical_json(&map[key])))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        Value::Array(items) => {
            let body = items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{body}]")
        }
        other => other.to_string(),
    }
}
