//! 适配层 ↔ 内核接线（ADR-0016）：`/v1/sources/{id}/test` 与手动/定时 poll 的共享实现。
//!
//! poll 复用 `/v1/ingest` 的落库路径（`qs.batch.v1` 信封 → `store::ingest::apply`），
//! 不复制去重/幂等/cursor 逻辑；网络调用不持 `Shared` 锁（锁只覆盖设备库读写）。
//!
//! 失败语义对齐 ADR-0011/0012：adapter 错误按 `FailureKind` 映射错误码并写回 source status；
//! 未知 kind（没有 adapter）→ 404；push-only（pif/wps）空批次 + note，不写 cursor。

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use qs_core::{ErrorCode, QsError};
use qs_integrations::{AdapterError, FailureKind, PollBatch, SourceSession, TestOutcome};
use qs_store::ingest as store_ingest;
use qs_store::settings as store_settings;
use qs_store::sources as store_sources;
use qs_store::{Db, StoreError};
use serde_json::{Value, json};

use crate::api::{Shared, StubState, data_dir_of};

/// `test` / `poll` 的失败（API 层统一转 `QsError`；不 panic）。
#[derive(Debug)]
pub enum PollError {
    /// 源不存在（404）。
    NotFound(String),
    /// kind 没有已安装的 adapter（404：不是可轮询的集成）。
    NoAdapter(String),
    /// adapter 失败（映射 ADR-0011 错误码，并已写回 status）。
    Adapter(AdapterError),
    /// 存储层失败。
    Store(StoreError),
    /// 运行环境不完整（如契约桩模式没有真库）。
    Internal(String),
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
        }
    }
}

/// 手动 poll 一个源：读配置/凭据/游标 → adapter 拉一页 → 走 ingest 落库 → 写回状态。
pub fn poll_source(shared: &Shared, id: &str) -> Result<Value, PollError> {
    // ① 短锁：只读设备库快照（源、游标、数据目录），不持锁跑网络。
    let (source, cursor, data_dir) = {
        let state = lock(shared)?;
        let local = local_db(&state)?;
        let Some((source, cursor)) = fetch(local, id)? else {
            return Err(PollError::NotFound(id.to_owned()));
        };
        let merged = merge_common(local, &source)?;
        (
            source_with_config(source, merged),
            cursor,
            data_dir_of(&state),
        )
    };

    // ② 无锁：读凭据文件 + 网络请求。
    let credential = credential_for(&data_dir, id)?;
    let batch = match run_adapter(&source, credential, cursor.as_deref()) {
        Ok(batch) => batch,
        Err(PollError::Adapter(error)) => {
            let state = lock(shared)?;
            record_failure(local_db(&state)?, id, &error)?;
            return Err(PollError::Adapter(error));
        }
        Err(other) => return Err(other),
    };

    // ③ 短锁：复用 ingest 落库并写回成功状态。
    let state = lock(shared)?;
    land(state.db.as_ref(), local_db(&state)?, id, batch)
}

/// 测连一个源（adapter 存在时）；配置错误也按 `qs.source_test.v1` 结构化返回。
pub fn test_source(shared: &Shared, id: &str) -> Result<Value, PollError> {
    let (source, data_dir) = {
        let state = lock(shared)?;
        let local = local_db(&state)?;
        let Some(source) = store_sources::get(local, id).map_err(PollError::Store)? else {
            return Err(PollError::NotFound(id.to_owned()));
        };
        (source, data_dir_of(&state))
    };
    let kind = source["kind"].as_str().unwrap_or_default();
    if qs_integrations::adapter_for(kind).is_none() {
        return Err(PollError::NoAdapter(kind.to_owned()));
    }

    let credential = credential_for(&data_dir, id)?;
    let config = {
        let state = lock(shared)?;
        merge_common(local_db(&state)?, &source)?
    };
    let outcome = match SourceSession::new(kind, config, credential) {
        Ok(session) => session.test_connection(),
        // 配置本身不合法：仍返回结构化测连结果（ok=false），而不是 HTTP 错误。
        Err(error) => TestOutcome::failed(0, error),
    };

    let state = lock(shared)?;
    store_sources::set_status(
        local_db(&state)?,
        id,
        &test_status(&outcome, &source["status"]),
    )
    .map_err(PollError::Store)?;
    Ok(outcome.to_json())
}

/// 后台轮询用：不依赖 `Shared`，由调用方持有自己的 `qs.db` / `local.db` 连接。
pub fn poll_once(db: &Db, local: &Db, data_dir: &Path, id: &str) -> Result<Value, PollError> {
    let Some((source, cursor)) = fetch(local, id)? else {
        return Err(PollError::NotFound(id.to_owned()));
    };
    let credential = credential_for(data_dir, id)?;
    let merged = merge_common(local, &source)?;
    let source = source_with_config(source, merged);
    let batch = match run_adapter(&source, credential, cursor.as_deref()) {
        Ok(batch) => batch,
        Err(PollError::Adapter(error)) => {
            record_failure(local, id, &error)?;
            return Err(PollError::Adapter(error));
        }
        Err(other) => return Err(other),
    };
    land(Some(db), local, id, batch)
}

/// 后台轮询一轮：所有 `enabled`、kind 有 adapter、且已有 cursor 的源（ADR-0016 可选能力）。
///
/// 只续跑「用户已首轮拉过」的源，避免后台线程擅自发起首次全量拉取。
pub fn poll_enabled_once(
    db: &Db,
    local: &Db,
    data_dir: &Path,
) -> Vec<(String, Result<Value, PollError>)> {
    let Ok(sources) = store_sources::list(local) else {
        return Vec::new();
    };
    let ids: Vec<String> = sources
        .iter()
        .filter(|source| source["enabled"].as_bool().unwrap_or(false))
        .filter(|source| {
            source["kind"]
                .as_str()
                .is_some_and(|kind| qs_integrations::adapter_for(kind).is_some())
        })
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

/// 集成通用配置（ADR-0020）：fetch 前并进源配置——adapter 仍只看一份完整配置。
///
/// 源的显式值优先；通用段没配的键回落到 adapter 自己的默认值。
fn merge_common(local: &Db, source: &Value) -> Result<Value, PollError> {
    let common = store_settings::get(local)
        .map_err(PollError::Store)?
        .integration_common;
    let kind = source["kind"].as_str().unwrap_or_default();
    Ok(qs_integrations::config::merge_common(
        kind,
        &source["config"],
        &common,
    ))
}

/// 用合并后的配置替换源快照里的 `config`（其余字段不动）。
fn source_with_config(mut source: Value, config: Value) -> Value {
    if let Some(object) = source.as_object_mut() {
        object.insert("config".to_owned(), config);
    }
    source
}

/// 读源 + 游标（`None` = 源不存在）。
fn fetch(local: &Db, id: &str) -> Result<Option<(Value, Option<String>)>, PollError> {
    let Some(source) = store_sources::get(local, id).map_err(PollError::Store)? else {
        return Ok(None);
    };
    let cursor = store_ingest::read_cursor(local, id).map_err(PollError::Store)?;
    Ok(Some((source, cursor)))
}

/// 读凭据 JSON：`sources::create/update` 把凭据写在 `<data_dir>/creds/<id>.json`（0600）。
fn credential_for(data_dir: &Path, id: &str) -> Result<Option<Value>, PollError> {
    let path = store_sources::creds_dir(data_dir).join(format!("{id}.json"));
    match fs::read_to_string(&path) {
        Ok(body) => serde_json::from_str(&body).map(Some).map_err(|_| {
            PollError::Internal(format!(
                "credential file is not valid JSON: {}",
                path.display()
            ))
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PollError::Store(StoreError::Io(error))),
    }
}

/// 绑定 adapter 并拉一页（无锁段；网络调用都在这里）。
fn run_adapter(
    source: &Value,
    credential: Option<Value>,
    cursor: Option<&str>,
) -> Result<PollBatch, PollError> {
    let kind = source["kind"].as_str().unwrap_or_default();
    if qs_integrations::adapter_for(kind).is_none() {
        return Err(PollError::NoAdapter(kind.to_owned()));
    }
    let session = SourceSession::new(kind, source["config"].clone(), credential)
        .map_err(PollError::Adapter)?;
    session.poll(cursor).map_err(PollError::Adapter)
}

/// 把一页写入：空批次（push-only）只记状态；否则组装 ingest 请求走统一落库。
///
/// `db = None` 只允许 push-only（没有 items/dropped）：契约桩模式没有 qs.db，但要让
/// 「push-only poll」正例可断言。
fn land(db: Option<&Db>, local: &Db, id: &str, batch: PollBatch) -> Result<Value, PollError> {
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
        // 空批次：可能是 push-only（无 cursor，原因在 note），也可能是 pull adapter
        // 本轮确实没有新条目（有 cursor）。后者也要落 cursor，否则后台轮询
        // （`poll_enabled_once` 只续跑已有 cursor 的源）永远不会接上。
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
    Ok(json!({
        "version": "qs.source_poll.v1",
        "source_id": id,
        "polled": polled,
        "ingested": ingested,
        "dropped": dropped,
        "next_cursor": next_cursor,
        "cursor_saved": cursor_saved,
        "note": batch.note,
    }))
}

/// 失败状态：`state` 用 ADR-0012 口径，`error.code` 用 ADR-0011 更细的错误码。
///
/// `last_polled_at` 记「最近一次尝试」（失败也算），GUI 的「上次拉取」才能反映失败轮次。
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

/// 测连状态：成功刷新 `last_success_at`；失败保留上次成功时间。
fn test_status(outcome: &TestOutcome, previous: &Value) -> Value {
    let now = qs_core::now_ts();
    match outcome.kind {
        None => json!({
            "state": "ok",
            "last_error": Value::Null,
            "last_checked_at": now,
            "last_success_at": now,
        }),
        Some(kind) => json!({
            "state": kind.as_str(),
            "last_error": {
                "code": kind.error_code(),
                "message": outcome.detail,
            },
            "last_checked_at": now,
            "last_success_at": previous["last_success_at"].clone(),
        }),
    }
}

fn record_failure(local: &Db, id: &str, error: &AdapterError) -> Result<(), PollError> {
    let previous = store_sources::get(local, id)
        .map_err(PollError::Store)?
        .unwrap_or(Value::Null);
    store_sources::set_status(local, id, &failure_status(error, &previous))
        .map_err(PollError::Store)
}

fn adapter_error_to_qs(error: AdapterError) -> QsError {
    let code = match error.kind {
        FailureKind::Retryable => ErrorCode::InternalError,
        FailureKind::Config => ErrorCode::InvalidConfig,
        FailureKind::NeedsAuth => ErrorCode::Unauthorized,
        FailureKind::NotImplemented => ErrorCode::NotImplemented,
    };
    QsError::with_details(
        code,
        error.message,
        json!({ "state": error.kind.as_str(), "code": error.kind.error_code() }),
    )
}

fn lock(shared: &Shared) -> Result<std::sync::MutexGuard<'_, StubState>, PollError> {
    shared
        .lock()
        .map_err(|_| PollError::Internal("stub state poisoned".to_owned()))
}

fn local_db(state: &StubState) -> Result<&Db, PollError> {
    state
        .local_db
        .as_ref()
        .ok_or_else(|| PollError::Internal("poll requires a real local database".to_owned()))
}
