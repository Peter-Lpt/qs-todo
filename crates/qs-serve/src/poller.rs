//! 插件层 ↔ 内核接线（ADR-0021/0022）：`/v1/sources/{id}/test` 与手动/定时 poll 的共享实现。
//!
//! poll 复用 `/v1/ingest` 的落库路径，不复制去重/幂等/cursor 逻辑；网络调用不持 `Shared` 锁。
//! 配置按 defaults < common < 源配置 < 机器值 合成（见 `integrations::effective_config`）；
//! 凭据 = 凭据文件（v1 兼容）+ 机器层 x-secret。

use std::io::ErrorKind;
use std::path::Path;

use qs_core::{ErrorCode, QsError};
use qs_integrations::{
    AdapterError, Config, Credentials, FailureKind, Plugin, PollBatch, TestOutcome,
};
use qs_store::ingest as store_ingest;
use qs_store::reconcile;
use qs_store::settings as store_settings;
use qs_store::sources as store_sources;
use qs_store::{Db, StoreError};
use serde_json::{Value, json};

use crate::api::{Shared, StubState, data_dir_of};
use crate::integrations as ints;

/// `test` / `poll` 的失败（API 层统一转 `QsError`；不 panic）。
#[derive(Debug)]
pub enum PollError {
    /// 源不存在（404）。
    NotFound(String),
    /// 源没有对应插件（404）。
    NoAdapter(String),
    /// 插件失败（映射 ADR-0011 错误码，并已写回 status）。
    Adapter(AdapterError),
    /// 存储层失败。
    Store(StoreError),
    /// 运行环境不完整（如契约桩模式没有真库）。
    Internal(String),
    /// 插件返回的配置/凭据不合法。
    Config(QsError),
}

impl From<QsError> for PollError {
    fn from(error: QsError) -> Self {
        Self::Config(error)
    }
}

impl PollError {
    /// 转成 HTTP 错误响应用的 `QsError`。
    pub fn into_qs_error(self) -> QsError {
        match self {
            Self::NotFound(id) => QsError::with_details(
                ErrorCode::NotFound,
                format!("source not found: {id}"),
                json!({ "source": id }),
            ),
            Self::NoAdapter(kind) => QsError::with_details(
                ErrorCode::NotFound,
                format!("adapter for kind {kind} not installed"),
                json!({ "kind": kind }),
            ),
            Self::Adapter(error) => adapter_error_to_qs(error),
            Self::Store(StoreError::Core(error)) => error,
            Self::Store(other) => {
                QsError::new(ErrorCode::InternalError, format!("storage error: {other}"))
            }
            Self::Internal(message) => QsError::new(ErrorCode::InternalError, message),
            Self::Config(error) => error,
        }
    }
}

struct Snapshot {
    source: Value,
    cursor: Option<String>,
    common: Value,
    data_dir: std::path::PathBuf,
}

/// 手动 poll 一个源：合成配置/凭据 → 插件拉一页 → ingest 落库 → 外部终态回写。
pub fn poll_source(shared: &Shared, id: &str) -> Result<Value, PollError> {
    let snapshot = {
        let state = lock(shared)?;
        snapshot(&state, id)?
    };
    let data_dir = snapshot.data_dir.clone();
    let catalog = ints::catalog(&data_dir);
    let Some(plugin) = ints::plugin_for(&catalog, &snapshot.source) else {
        return Err(PollError::NoAdapter(
            snapshot.source["kind"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ));
    };
    let machine = ints::machine_values(&ints::load_machine(&data_dir), id);
    let config = ints::effective_config(plugin, &snapshot.source, &snapshot.common, &machine);
    let credential_file = credential_for(&data_dir, id)?;
    let credentials = ints::credentials(plugin, credential_file.as_ref(), &machine)?;
    let mut batch = match plugin.poll(&config, credentials.as_ref(), snapshot.cursor.as_deref()) {
        Ok(batch) => batch,
        Err(error) => {
            let state = lock(shared)?;
            record_failure(local_db(&state)?, id, &error)?;
            return Err(PollError::Adapter(error));
        }
    };
    // 列表只返回「当前待办」时，外部一关闭条目就从列表消失，`poll` 永远看不到。
    // 已建链但本轮没出现的未完成任务按 id 回查一次（网络调用不持锁）。
    let missing = {
        let state = lock(shared)?;
        match state.db.as_ref() {
            Some(db) => open_linked_ids(db, id).map_err(PollError::Store)?,
            None => Vec::new(),
        }
    };
    let mut refresh_error = None;
    let missing = missing_ids(missing, &batch);
    if !missing.is_empty() {
        match plugin.refresh(&config, credentials.as_ref(), &missing) {
            Ok(items) => batch.items.extend(items),
            Err(error) => refresh_error = Some(error.to_string()),
        }
    }
    // canonical 外部状态由 manifest.status_map 统一映射（适配器只吐原始 status）。
    // 可执行插件在 command_plugin 里已映射；内置 REST 适配器在这里补齐，避免两套口径。
    map_states(plugin, &mut batch);
    let state = lock(shared)?;
    let policy = reconcile::Policy::from_config(&config);
    let mut result = land(
        state.db.as_ref(),
        local_db(&state)?,
        id,
        batch,
        &policy,
        &config,
    )?;
    if let Some(error) = refresh_error {
        result["refresh_error"] = json!(error);
    }
    Ok(result)
}

/// 测连一个源：配置错误也按 `qs.source_test.v1` 结构化返回。
pub fn test_source(shared: &Shared, id: &str) -> Result<Value, PollError> {
    let snapshot = {
        let state = lock(shared)?;
        snapshot(&state, id)?
    };
    let data_dir = snapshot.data_dir.clone();
    let catalog = ints::catalog(&data_dir);
    let Some(plugin) = ints::plugin_for(&catalog, &snapshot.source) else {
        // 无插件的源沿用旧 v1 语义：push 校验配置/凭据，其余报 not_implemented。
        let kind = snapshot.source["kind"].as_str().unwrap_or_default();
        if kind != "push" {
            if matches!(kind, "poll" | "cron") {
                return Ok(TestOutcome::failed(
                    0,
                    AdapterError {
                        kind: FailureKind::NotImplemented,
                        message: format!("kind {kind} 没有轮询实现"),
                    },
                )
                .to_json());
            }
            return Err(PollError::NoAdapter(kind.to_owned()));
        }
        let schema = snapshot.source["config_schema"].clone();
        if let Err(error) =
            qs_integrations::schema::validate_config(&schema, &snapshot.source["config"])
        {
            return Ok(TestOutcome::failed(0, error).to_json());
        }
        let credential = credential_for(&data_dir, id)?.unwrap_or_else(|| json!({}));
        let missing = required_secrets(&schema)
            .into_iter()
            .find(|name| credential.get(name).is_none_or(Value::is_null));
        if let Some(name) = missing {
            return Ok(TestOutcome::failed(
                0,
                AdapterError::needs_auth(format!("缺少凭据：{name}")),
            )
            .to_json());
        }
        let _ = &snapshot;
        return Ok(TestOutcome::ok(0, "接收型数据源，无需主动拉取").to_json());
    };
    let machine = ints::machine_values(&ints::load_machine(&data_dir), id);
    let config = ints::effective_config(plugin, &snapshot.source, &snapshot.common, &machine);
    let outcome = match credential_for(&data_dir, id).and_then(|credential| {
        ints::credentials(plugin, credential.as_ref(), &machine).map_err(PollError::Config)
    }) {
        Ok(credentials) => plugin.test_connection(&config, credentials.as_ref()),
        Err(error) => TestOutcome::failed(0, AdapterError::config(format!("{error:?}"))),
    };
    let state = lock(shared)?;
    store_sources::set_status(
        local_db(&state)?,
        id,
        &test_status(&outcome, &snapshot.source["status"]),
    )
    .map_err(PollError::Store)?;
    Ok(outcome.to_json())
}

/// schema 里声明的必填 x-secret 键（无插件源测连用：缺了报 needs_auth）。
fn required_secrets(schema: &Value) -> Vec<String> {
    let Some(properties) = schema["properties"].as_object() else {
        return Vec::new();
    };
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .filter(|(name, property)| {
            property["x-secret"].as_bool().unwrap_or(false) && required.contains(&name.as_str())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// 后台轮询用：不依赖 `Shared`，由调用方持有自己的连接。
pub fn poll_once(db: &Db, local: &Db, data_dir: &Path, id: &str) -> Result<Value, PollError> {
    let Some((source, cursor)) = fetch(local, id)? else {
        return Err(PollError::NotFound(id.to_owned()));
    };
    let common = common_config(local)?;
    let catalog = ints::catalog(data_dir);
    let Some(plugin) = ints::plugin_for(&catalog, &source) else {
        return Err(PollError::NoAdapter(
            source["kind"].as_str().unwrap_or_default().to_owned(),
        ));
    };
    let machine = ints::machine_values(&ints::load_machine(data_dir), id);
    let config = ints::effective_config(plugin, &source, &common, &machine);
    let credential_file = credential_for(data_dir, id)?;
    let credentials = ints::credentials(plugin, credential_file.as_ref(), &machine)?;
    let batch = match plugin.poll(&config, credentials.as_ref(), cursor.as_deref()) {
        Ok(batch) => batch,
        Err(error) => {
            record_failure(local, id, &error)?;
            return Err(PollError::Adapter(error));
        }
    };
    let mut batch = batch;
    // 后台轮询与手动 poll 同口径：列表没返回的已建链任务要按 id 回查，
    // 否则外部关闭后本地待办永远等不到写回（此前的漏网场景）。
    let mut refresh_error = None;
    let missing = missing_ids(open_linked_ids(db, id).map_err(PollError::Store)?, &batch);
    if !missing.is_empty() {
        match plugin.refresh(&config, credentials.as_ref(), &missing) {
            Ok(items) => batch.items.extend(items),
            Err(error) => refresh_error = Some(error.to_string()),
        }
    }
    map_states(plugin, &mut batch);
    let policy = reconcile::Policy::from_config(&config);
    let mut result = land(Some(db), local, id, batch, &policy, &config)?;
    if let Some(error) = refresh_error {
        result["refresh_error"] = json!(error);
    }
    Ok(result)
}

/// 后台轮询一轮：enabled、有插件、且已有 cursor 的源（ADR-0016 可选能力）。
pub fn poll_enabled_once(
    db: &Db,
    local: &Db,
    data_dir: &Path,
) -> Vec<(String, Result<Value, PollError>)> {
    let Ok(sources) = store_sources::list(local) else {
        return Vec::new();
    };
    let catalog = ints::catalog(data_dir);
    let ids: Vec<String> = sources
        .iter()
        .filter(|source| source["enabled"].as_bool().unwrap_or(false))
        .filter(|source| ints::plugin_for(&catalog, source).is_some())
        .filter_map(|source| source["id"].as_str().map(str::to_owned))
        .filter(|id| matches!(store_ingest::read_cursor(local, id), Ok(Some(_))))
        .collect();
    ids.into_iter()
        .map(|id| {
            let result = poll_once(db, local, data_dir, &id);
            (id, result)
        })
        .collect()
}

// ---------- 内部步骤 ----------

fn snapshot(state: &StubState, id: &str) -> Result<Snapshot, PollError> {
    let local = local_db(state)?;
    let Some((source, cursor)) = fetch(local, id)? else {
        return Err(PollError::NotFound(id.to_owned()));
    };
    Ok(Snapshot {
        source,
        cursor,
        common: common_config(local)?,
        data_dir: data_dir_of(state),
    })
}

/// 集成通用配置（ADR-0020）：`x-common` 声明的键在合成时上提，这里只读库。
fn common_config(local: &Db) -> Result<Value, PollError> {
    Ok(store_settings::get(local)
        .map_err(PollError::Store)?
        .integration_common)
}

fn fetch(local: &Db, id: &str) -> Result<Option<(Value, Option<String>)>, PollError> {
    let Some(source) = store_sources::get(local, id).map_err(PollError::Store)? else {
        return Ok(None);
    };
    let cursor = store_ingest::read_cursor(local, id).map_err(PollError::Store)?;
    Ok(Some((source, cursor)))
}

/// 读凭据 JSON（v1 文件；机器层由 [`ints::credentials`] 合并）。
fn credential_for(data_dir: &Path, id: &str) -> Result<Option<Value>, PollError> {
    match store_sources::read_credential(data_dir, id) {
        Ok(credential) => Ok(credential),
        Err(StoreError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PollError::Store(error)),
    }
}

/// 把一页写入：ingest 落库 → 外部终态按规则回写；空批次（push-only）只记状态。
fn land(
    db: Option<&Db>,
    local: &Db,
    id: &str,
    batch: PollBatch,
    policy: &reconcile::Policy,
    config: &Config,
) -> Result<Value, PollError> {
    let has_items = !batch.items.is_empty() || !batch.dropped.is_empty();
    let outcome = if has_items {
        let Some(db) = db else {
            return Err(PollError::Internal(
                "poll requires a real database".to_owned(),
            ));
        };
        let request = store_ingest::IngestRequest {
            mutation_id: qs_core::new_id().to_string(),
            source: id.to_owned(),
            cursor: batch.next_cursor.clone(),
            items: batch.items.iter().map(|item| item.to_json()).collect(),
            client_dropped: batch.dropped.iter().map(|item| item.to_json()).collect(),
        };
        Some(store_ingest::apply(db, local, &request).map_err(PollError::Store)?)
    } else {
        None
    };

    // 外部终态 → 本地任务（幂等；规则在 reconcile 里，按源配置决定 suggest/complete/ignore）。
    // 对账写的是 qs.db（tasks/external_links/reconciliations），必须传领域库；单条失败只记录，
    // 不让整个 poll 失败（ingest 已提交、cursor 已写，失败重试反而会重复拉取）。
    let mut reconciled = Vec::new();
    let mut reconcile_errors = Vec::new();
    if let Some(db) = db {
        for item in &batch.items {
            let state = item.state.as_deref().unwrap_or_default();
            if state != "closed" && state != "cancelled" {
                continue;
            }
            match reconcile::apply(
                db,
                "server",
                id,
                &item.external_id,
                state,
                item.status.as_deref(),
                item.source_updated_at.as_deref(),
                policy,
            ) {
                Ok(value) => reconciled.push(value),
                Err(error) => reconcile_errors
                    .push(json!({ "external_id": item.external_id, "error": error.to_string() })),
            }
        }
    }

    let now = qs_core::now_ts();
    let status = json!({
        "state": "ok",
        "last_error": Value::Null,
        "last_checked_at": now,
        "last_success_at": now,
        "last_polled_at": now,
    });
    store_sources::set_status(local, id, &status).map_err(PollError::Store)?;

    let (polled, ingested, dropped, next_cursor, cursor_saved) = match outcome {
        Some(outcome) => (
            batch.items.len() + batch.dropped.len(),
            outcome.created + outcome.updated,
            outcome.dropped.len(),
            batch.next_cursor.clone(),
            outcome.cursor_saved,
        ),
        None => {
            let saved = match batch.next_cursor.as_deref() {
                Some(cursor) => {
                    store_ingest::write_cursor(local, id, cursor).map_err(PollError::Store)?
                }
                None => false,
            };
            (0, 0, batch.dropped.len(), batch.next_cursor.clone(), saved)
        }
    };
    let reconcile_mode = config["reconcile_mode"].as_str().unwrap_or("suggest");
    Ok(json!({
        "version": "qs.source_poll.v1",
        "source_id": id,
        "polled": polled,
        "ingested": ingested,
        "dropped": dropped,
        "next_cursor": next_cursor,
        "cursor_saved": cursor_saved,
        "reconciled": reconciled,
        "reconcile_errors": reconcile_errors,
        "reconcile_mode": reconcile_mode,
        "note": batch.note,
    }))
}

/// 已建链、本地还没完成的 external_id（这些条目可能已从源的列表里消失）。
fn open_linked_ids(db: &Db, source_id: &str) -> Result<Vec<String>, StoreError> {
    let mut statement = db.conn().prepare(
        "SELECT l.external_id FROM external_links l
           JOIN tasks t ON t.id = l.task_id
          WHERE l.source_id = ?1 AND l.deleted_at IS NULL AND l.unlinked_at IS NULL
            AND t.deleted_at IS NULL AND t.status <> 'done'",
    )?;
    let rows = statement.query_map([source_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// 本轮列表没返回的 id（保持原顺序、去重）。
fn missing_ids(open: Vec<String>, batch: &PollBatch) -> Vec<String> {
    let mut missing = Vec::new();
    for external_id in open {
        if !batch
            .items
            .iter()
            .any(|item| item.external_id == external_id)
            && !missing.contains(&external_id)
        {
            missing.push(external_id);
        }
    }
    missing
}

/// 插件只吐原始 status，canonical 外部状态统一在这里按 `manifest.status_map` 映射。
fn map_states(plugin: &Plugin, batch: &mut PollBatch) {
    for item in &mut batch.items {
        if item.state.is_none() {
            item.state = Some(
                plugin
                    .manifest
                    .external_state(item.status.as_deref())
                    .to_owned(),
            );
        }
    }
}

/// 失败状态：`state` 用 ADR-0012 口径，`error.code` 用 ADR-0011 更细的错误码。
fn failure_status(error: &AdapterError, previous: &Value) -> Value {
    let now = qs_core::now_ts();
    json!({
        "state": error.kind.as_str(),
        "last_error": {
            "code": error.kind.error_code(),
            "message": error.message,
        },
        "last_checked_at": now,
        "last_success_at": previous["last_success_at"].clone(),
        "last_polled_at": now,
    })
}

fn test_status(outcome: &TestOutcome, previous: &Value) -> Value {
    let now = qs_core::now_ts();
    let (state, error) = match outcome.kind {
        None => ("ok", Value::Null),
        Some(kind) => (
            kind.as_str(),
            json!({ "code": kind.error_code(), "message": outcome.detail }),
        ),
    };
    json!({
        "state": state,
        "last_error": error,
        "last_checked_at": now,
        "last_success_at": if state == "ok" { json!(now) } else { previous["last_success_at"].clone() },
        "last_polled_at": previous["last_polled_at"].clone(),
        "last_test_at": now,
    })
}

fn record_failure(local: &Db, id: &str, error: &AdapterError) -> Result<(), PollError> {
    let previous = store_sources::get(local, id)
        .map_err(PollError::Store)?
        .map(|source| source["status"].clone())
        .unwrap_or_else(|| json!({}));
    store_sources::set_status(local, id, &failure_status(error, &previous))
        .map_err(PollError::Store)
}

fn lock(shared: &Shared) -> Result<std::sync::MutexGuard<'_, StubState>, PollError> {
    shared
        .lock()
        .map_err(|_| PollError::Internal("state lock poisoned".to_owned()))
}

fn local_db(state: &StubState) -> Result<&Db, PollError> {
    state.local_db.as_ref().ok_or_else(|| {
        PollError::Internal("integration registry requires a real database".to_owned())
    })
}

fn adapter_error_to_qs(error: AdapterError) -> QsError {
    let code = match error.kind {
        FailureKind::Config => ErrorCode::InvalidConfig,
        FailureKind::NeedsAuth => ErrorCode::Unauthorized,
        FailureKind::Retryable => ErrorCode::InternalError,
        FailureKind::NotImplemented => ErrorCode::NotImplemented,
    };
    QsError::with_details(code, error.message, json!({ "state": error.kind.as_str() }))
}

#[allow(dead_code)]
fn unused(_: &Credentials) {}

#[cfg(test)]
mod tests {
    use super::*;
    use qs_integrations::CanonicalItem;
    use qs_store::migrate::migrate_qs;
    use qs_store::mutation::Mutations;

    fn item(external_id: &str) -> CanonicalItem {
        CanonicalItem::new(external_id, "bug", "标题")
    }

    #[test]
    fn missing_ids_returns_only_links_absent_from_batch() {
        let batch = PollBatch {
            items: vec![item("73398")],
            ..Default::default()
        };
        assert_eq!(
            missing_ids(
                vec!["73398".to_owned(), "73462".to_owned(), "73462".to_owned()],
                &batch
            ),
            vec!["73462".to_owned()],
            "在批次里的不重复回查；重复 id 只回查一次"
        );
    }

    #[test]
    fn open_linked_ids_skips_completed_tasks() {
        let db = Db::open_in_memory().expect("db");
        migrate_qs(&db).expect("migrate");
        let mutations = Mutations::new(&db, "test");
        for (id, external) in [("t1", "e1"), ("t2", "e2")] {
            mutations
                .apply(
                    &format!("m-create-{id}"),
                    &[json!({
                        "op": "task.create",
                        "id": id,
                        "title": "外部 Bug",
                        "source_id": "zentao_bugs:mine",
                        "external_id": external,
                    })],
                    false,
                )
                .expect("create");
        }
        mutations
            .apply(
                "m-done",
                &[json!({"op": "task.complete", "id": "t2"})],
                false,
            )
            .expect("complete");

        assert_eq!(
            open_linked_ids(&db, "zentao_bugs:mine").expect("ids"),
            vec!["e1".to_owned()],
            "已完成的任务不再按 id 回查"
        );
    }
}
