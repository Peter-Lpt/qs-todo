//! v1 API 装配：六组 API 全部返回 `contracts/v1/*.json` 的形状。
//!
//! 这是 **桩**：内存状态 + 确定性规则，只为让契约测试（`tests/contract.rs`）跑通；
//! 桩实现逐个替换为 `qs-store` 真实现，接口形状不变（桩与真实现不漂移由契约测试守）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use qs_api::render;
use qs_api::response::{self, ErrorResponse};
use qs_api::views::{self, ViewSpec};
use qs_api::{COMMAND_NAMES, VIEWS, command_registry, limits};
use qs_core::error::{ErrorCode, QsError};
use qs_core::{events as event_registry, ops as op_registry, time, version};
use qs_integrations::Catalog;

use crate::integrations as ints;
use qs_store::StoreError;
use qs_store::{
    chain as store_chain, events as store_events, ingest as store_ingest, mutation::Mutations,
    settings as store_settings, sources as store_sources, subscriptions as store_subscriptions,
};
use serde_json::{Map, Value, json};

use crate::poller;

/// 契约样例任务 ID（与 `contracts/v1/*.json` 对齐）。
const TASK_1: &str = "01930f00-0000-7000-8000-000000000001";
const TASK_2: &str = "01930f00-0000-7000-8000-000000000003";
/// 契约样例批次 ID。
const MUT_A1: &str = "01930f00-0000-7000-8000-0000000000a1";
const MUT_A2: &str = "01930f00-0000-7000-8000-0000000000a2";
const MUT_D1: &str = "01930f00-0000-6000-8000-0000000000d1";
const MUT_C2: &str = "01930f00-0000-7000-8000-0000000000c2";
/// 桩只认这一个已注册源（ADR-0011 / ADR-0012）。
const SOURCE_CRON: &str = "script:cron";

/// 触发链契约样例（ADR-0015）：固定 id 让 fixture 可精确断言。
const CHAIN_ITEM_1: &str = "01930f00-0000-7000-8000-0000000000b1";
const CHAIN_TASK_H: &str = "01930f00-0000-7000-8000-0000000000b2";
const CHAIN_TRIGGER_1: &str = "01930f00-0000-7000-8000-0000000000e1";
const CHAIN_TRIGGER_2: &str = "01930f00-0000-7000-8000-0000000000e2";
const CHAIN_SEED_MUT: &str = "01930f00-0000-7000-8000-0000000000f0";

/// 内置集成模板目录响应版本（qs-core::version 未收录，按 `qs.source_poll.v1` 先例）。
const INTEGRATIONS_VERSION: &str = "qs.integrations.v1";

/// 共享桩状态。
pub type Shared = Arc<Mutex<StubState>>;

/// 桩内存状态（`db = Some` 时视图走真库，其余接口仍为桩）。
#[derive(Default)]
pub struct StubState {
    /// 期望的 Bearer token；`None` = 不校验（本地开发）。
    pub token: Option<String>,
    /// 任务表：id → 行。
    pub tasks: HashMap<String, Value>,
    /// item 表：`(source, external_id)` → `source_updated_at`。
    pub items: HashMap<(String, String), String>,
    /// 批次表：mutation_id → 存下的结果（幂等重放）。
    pub batches: HashMap<String, StoredBatch>,
    /// 全局 changes 序号。
    pub seq: u64,
    /// 真库（`router_with_db` 注入；契约测试保持 `None` 走桩）。
    pub db: Option<qs_store::Db>,
    /// 契约模式的内存 qs.db（只承载触发链：triggers/logs/triage/dispatches）。
    pub chain_db: Option<qs_store::Db>,
    /// 设备库（sources/cursors；ingest 与事件流用）。
    pub local_db: Option<qs_store::Db>,
    /// 数据目录（凭据文件落 `<data_dir>/creds/`；`None` 时按 QS_DATA_DIR/HOME 推导）。
    pub data_dir: Option<PathBuf>,
    /// 项目配置文件路径（ADR-0020）；`None` = 未启用项目配置，改动后不回写文件。
    pub config_path: Option<PathBuf>,
    /// 回写项目配置用的服务端参数（启动时实际生效的 addr/token/data_dir）。
    pub project_server: qs_core::config::ServerConfig,
}

/// 已落下的一批变更（幂等/undo 判定用）。
#[derive(Debug, Clone)]
pub struct StoredBatch {
    /// 规范化后的请求 ops 摘要（同 id 不同摘要 → 幂等冲突）。
    pub digest: String,
    /// 返回给客户端的批次结果原样。
    pub result: Value,
    /// 撤销本批次的新批次 ID（每个批次只可撤一次）。
    pub undone_by: Option<String>,
    /// 批次里涉及的任务（undo 用）。
    pub entity_ids: Vec<String>,
    /// 落地时间。
    pub applied_at: String,
    /// undo 窗口类别：`create` 或 `other`。
    pub window: UndoWindow,
    /// 本批次改过的字段：`(entity_id, field)`（undo 冲突检测用）。
    pub touched: Vec<(String, String)>,
}

/// undo 窗口类别（ADR-0010）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoWindow {
    Create,
    Other,
}

/// 契约测试用路由：固定 token + 样例数据。
pub fn contract_router(token: &str) -> Router {
    let mut state = StubState::seeded();
    state.token = Some(token.to_owned());
    state.chain_db = Some(chain_seed_db());
    // 集成契约（ADR-0012/0016）需要设备库：poll 正例用 push-only 源，不联网。
    state.local_db = Some(source_seed_db());
    router(Arc::new(Mutex::new(state)))
}

/// 契约模式设备库种子：内置 push 源 + 一个 push-only 集成（poll 正例用，不联网）。
fn source_seed_db() -> qs_store::Db {
    let local = qs_store::Db::open_in_memory().expect("source db");
    qs_store::migrate::migrate_local(&local).expect("source migrate");
    store_ingest::ensure_source(&local, SOURCE_CRON, "push", "cron/push adapter")
        .expect("seed cron source");
    local
}

/// 契约模式触发链种子库：item/task/两条 trigger，并真实 fire 一次（1 条 dispatch + 1 条日志）。
fn chain_seed_db() -> qs_store::Db {
    let db = qs_store::Db::open_in_memory().expect("chain db");
    qs_store::migrate::migrate_qs(&db).expect("chain migrate");
    let service = Mutations::new(&db, DEVICE_ID);
    let batch = |id: &str, ops: Vec<Value>| {
        service
            .apply(id, &ops, false)
            .unwrap_or_else(|error| panic!("seed {id} failed: {error}"));
    };
    batch(
        &format!("{CHAIN_SEED_MUT}-1"),
        vec![json!({
            "op": "item.upsert",
            "id": CHAIN_ITEM_1,
            "source_id": "zentao",
            "external_id": "zt-1",
            "kind": "bug",
            "title": "禅道 P0 缺陷：登录失败",
            "priority": "P0",
            "received_at": "2026-12-08T07:00:00.000Z"
        })],
    );
    batch(
        &format!("{CHAIN_SEED_MUT}-2"),
        vec![json!({
            "op": "task.create",
            "id": CHAIN_TASK_H,
            "title": "处理禅道 P0 缺陷"
        })],
    );
    batch(
        &format!("{CHAIN_SEED_MUT}-3"),
        vec![trigger_seed_op(
            CHAIN_TRIGGER_1,
            "禅道 P0 自动派发",
            false,
            json!({
                "source": "zentao",
                "conditions": [{ "field": "priority", "op": "eq", "value": "P0" }]
            }),
            json!({
                "action": "dispatch",
                "plan_template": {
                    "task_id": CHAIN_TASK_H,
                    "runner": "dsh",
                    "repo": "qs-todo",
                    "brief": "处理 {{item.title}}",
                    "auto_complete_task": true
                }
            }),
        )],
    );
    batch(
        &format!("{CHAIN_SEED_MUT}-4"),
        vec![trigger_seed_op(
            CHAIN_TRIGGER_2,
            "WPS 周报观察期",
            true,
            json!({
                "source": "wps",
                "conditions": [{ "field": "title", "op": "contains", "value": "周报" }]
            }),
            json!({
                "action": "create_todo",
                "plan_template": { "title": "{{item.title}}", "priority": "P2" }
            }),
        )],
    );
    batch(
        &format!("{CHAIN_SEED_MUT}-5"),
        vec![json!({
            "op": "trigger.fire",
            "trigger_id": CHAIN_TRIGGER_1,
            "items": [{
                "id": CHAIN_ITEM_1,
                "source_id": "zentao",
                "title": "禅道 P0 缺陷：登录失败",
                "priority": "P0"
            }]
        })],
    );
    db
}

fn trigger_seed_op(id: &str, name: &str, dry_run: bool, when: Value, then: Value) -> Value {
    json!({
        "op": "trigger.create",
        "id": id,
        "name": name,
        "enabled": true,
        "dry_run": dry_run,
        "when": when,
        "then": then,
        "cooldown_s": 600,
        "max_per_batch": 5
    })
}

/// 真库路由（`/v1/views` 读 qs.db，其余接口仍走桩）。
///
/// `token = None` 表示不校验（本地开发）。
pub fn router_with_db(token: Option<String>, db: qs_store::Db, local_db: qs_store::Db) -> Router {
    router_with_db_at(token, db, local_db, None)
}

/// 同 `router_with_db`，另指定数据目录（集成凭据文件落在其下 `creds/`）。
pub fn router_with_db_at(
    token: Option<String>,
    db: qs_store::Db,
    local_db: qs_store::Db,
    data_dir: Option<PathBuf>,
) -> Router {
    router_with_db_at_config(token, db, local_db, data_dir, None, Default::default())
}

/// 同 `router_with_db_at`，另接项目配置（ADR-0020）：改动后回写 `config/qs.config.json`。
pub fn router_with_db_at_config(
    token: Option<String>,
    db: qs_store::Db,
    local_db: qs_store::Db,
    data_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    project_server: qs_core::config::ServerConfig,
) -> Router {
    let mut state = StubState::seeded();
    state.token = token;
    state.db = Some(db);
    state.local_db = Some(local_db);
    state.data_dir = data_dir;
    state.config_path = config_path;
    state.project_server = project_server;
    router(Arc::new(Mutex::new(state)))
}

/// 构造路由（`serve` 与契约测试共用）。
pub fn router(state: Shared) -> Router {
    let auth_state = state.clone();
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/integrations", get(integrations_list))
        .route("/v1/commands", get(commands_index))
        .route("/v1/commands/{name}", post(command_exec))
        .route("/v1/views/task/{id}", get(view_task))
        .route("/v1/views/{view}", get(view_named))
        .route("/v1/events", get(events))
        .route("/v1/subscriptions", post(subscribe))
        .route("/v1/mutations", post(mutate))
        .route("/v1/mutations/{id}/undo", post(undo))
        .route("/v1/ingest", post(ingest))
        .route("/v1/settings", get(settings_get).patch(settings_update))
        .route("/v1/sources", get(sources_list).post(sources_create))
        .route(
            "/v1/sources/{id}",
            patch(sources_update).delete(sources_delete),
        )
        .route("/v1/sources/{id}/enable", post(source_enable))
        .route("/v1/sources/{id}/disable", post(source_disable))
        .route("/v1/sources/{id}/test", post(source_test))
        .route("/v1/sources/{id}/poll", post(source_poll))
        // 机器层（本机凭据/解释器路径，ADR-0023）：按源实例读写，不进项目配置。
        .route("/v1/machine/{id}", get(machine_get).patch(machine_update))
        // 触发链 v1（ADR-0015）：列表走 qs.view.v1，写入走 qs.batch.v1。
        .route("/v1/triggers", get(triggers_list).post(trigger_create))
        .route(
            "/v1/triggers/{id}",
            patch(trigger_update).delete(trigger_delete),
        )
        .route("/v1/triggers/{id}/enable", post(trigger_enable))
        .route("/v1/triggers/{id}/disable", post(trigger_disable))
        .route("/v1/triggers/{id}/dry-run", post(trigger_dry_run))
        .route("/v1/triage", get(triage_list).post(triage_record))
        .route("/v1/logs", get(logs_list))
        .route("/v1/dispatches", get(dispatches_list).post(dispatch_create))
        .route("/v1/hook/finish", post(hook_finish))
        .layer(middleware::from_fn_with_state(auth_state, auth))
        .with_state(state)
}

impl StubState {
    /// 契约样例数据（与 fixture 叙述一致：两个任务、批次 a1/a2/c2/d1、item n-1）。
    pub fn seeded() -> Self {
        let mut tasks = HashMap::new();
        tasks.insert(
            TASK_1.to_owned(),
            task_row(
                TASK_1,
                3,
                "写周报",
                "P2",
                Some("2026-12-08T14:00:00.000Z"),
                "2026-12-08T09:00:00.000Z",
                1,
            ),
        );
        tasks.insert(
            TASK_2.to_owned(),
            task_row(
                TASK_2,
                2,
                "改标题",
                "P3",
                None,
                "2026-12-08T09:01:00.000Z",
                0,
            ),
        );

        let mut items = HashMap::new();
        items.insert(
            (SOURCE_CRON.to_owned(), "n-1".to_owned()),
            "2026-12-08T07:00:00.000Z".to_owned(),
        );

        let mut batches = HashMap::new();
        let a1_ops = json!([
            {"op": "task.create", "title": "写周报", "group_id": "g_work", "due_at": "2026-12-09T10:00:00+08:00"}
        ]);
        batches.insert(
            MUT_A1.to_owned(),
            StoredBatch {
                digest: digest_ops(&a1_ops),
                result: json!({
                    "version": version::BATCH,
                    "mutation_id": MUT_A1,
                    "changes": [{
                        "seq": 41,
                        "entity": "task",
                        "entity_id": TASK_1,
                        "op": "task.create",
                        "fields": {
                            "title": {"was": null, "now": "写周报"},
                            "status": {"was": null, "now": "todo"},
                            "group_id": {"was": null, "now": "g_work"},
                            "due_at": {"was": null, "now": "2026-12-08T14:00:00.000Z"},
                            "created_at": {"was": null, "now": "2026-12-08T08:00:00.000Z"}
                        }
                    }],
                    "undo_hint": {"mutation_id": MUT_A1, "kind": "undo", "undoable_until": "2026-12-15T08:00:00.000Z"}
                }),
                undone_by: None,
                entity_ids: vec![TASK_1.to_owned()],
                applied_at: "2026-12-08T08:00:00.000Z".to_owned(),
                window: UndoWindow::Create,
                touched: vec![
                    (TASK_1.to_owned(), "title".to_owned()),
                    (TASK_1.to_owned(), "status".to_owned()),
                    (TASK_1.to_owned(), "group_id".to_owned()),
                    (TASK_1.to_owned(), "due_at".to_owned()),
                ],
            },
        );
        let a2_ops = json!([
            {"op": "task.complete", "id": TASK_1, "done_source": "user"},
            {"op": "task.update", "id": TASK_2, "title": "改标题"}
        ]);
        batches.insert(
            MUT_A2.to_owned(),
            StoredBatch {
                digest: digest_ops(&a2_ops),
                result: json!({
                    "version": version::BATCH,
                    "mutation_id": MUT_A2,
                    "changes": [
                        {
                            "seq": 42,
                            "entity": "task",
                            "entity_id": TASK_1,
                            "op": "task.complete",
                            "fields": {
                                "status": {"was": "todo", "now": "done"},
                                "completed_at": {"was": null, "now": "2026-12-08T08:30:00.000Z"},
                                "done_source": {"was": null, "now": "user"}
                            }
                        },
                        {
                            "seq": 43,
                            "entity": "task",
                            "entity_id": TASK_2,
                            "op": "task.update",
                            "fields": {"title": {"was": "旧标题", "now": "改标题"}}
                        }
                    ],
                    "undo_hint": {"mutation_id": MUT_A2, "kind": "undo", "undoable_until": "2027-03-08T08:30:00.000Z"}
                }),
                undone_by: None,
                entity_ids: vec![TASK_1.to_owned(), TASK_2.to_owned()],
                applied_at: "2026-12-08T08:30:00.000Z".to_owned(),
                window: UndoWindow::Other,
                touched: vec![
                    (TASK_1.to_owned(), "status".to_owned()),
                    (TASK_2.to_owned(), "title".to_owned()),
                ],
            },
        );
        // 超窗批次：applied_at 早于 7 天窗口。
        batches.insert(
            MUT_D1.to_owned(),
            StoredBatch {
                digest: digest_ops(&json!([{"op": "task.update", "id": TASK_1, "title": "旧"}])),
                result: json!({"version": version::BATCH, "mutation_id": MUT_D1, "changes": [], "undo_hint": null}),
                undone_by: None,
                entity_ids: vec![TASK_1.to_owned()],
                applied_at: "2026-08-01T00:00:00.000Z".to_owned(),
                window: UndoWindow::Other,
                touched: vec![(TASK_1.to_owned(), "title".to_owned())],
            },
        );
        // 后续批次 c2：改过 TASK_2.title → undo a2 时冲突。
        batches.insert(
            MUT_C2.to_owned(),
            StoredBatch {
                digest: digest_ops(&json!([{"op": "task.update", "id": TASK_2, "title": "冲突改标题"}])),
                result: json!({"version": version::BATCH, "mutation_id": MUT_C2, "changes": [], "undo_hint": null}),
                undone_by: None,
                entity_ids: vec![TASK_2.to_owned()],
                applied_at: "2026-12-08T10:00:00.000Z".to_owned(),
                window: UndoWindow::Other,
                touched: vec![(TASK_2.to_owned(), "title".to_owned())],
            },
        );

        Self {
            token: None,
            tasks,
            items,
            batches,
            seq: 43,
            db: None,
            chain_db: None,
            local_db: None,
            data_dir: None,
            config_path: None,
            project_server: qs_core::config::ServerConfig::default(),
        }
    }
}

fn task_row(
    id: &str,
    rev: u64,
    title: &str,
    priority: &str,
    due_at: Option<&str>,
    updated_at: &str,
    sort: i64,
) -> Value {
    json!({
        "id": id,
        "rev": rev,
        "title": title,
        "status": "todo",
        "priority": priority,
        "due_at": due_at,
        "group_id": "g_work",
        "updated_at": updated_at,
        "created_at": updated_at,
        "sort": sort,
        "executing": false
    })
}

/// 规范化 ops 摘要（幂等冲突判定用）。
fn digest_ops(ops: &Value) -> String {
    serde_json::to_string(ops).unwrap_or_default()
}

// ---------- 通用响应与状态访问 ----------

fn lock_state(state: &Shared) -> Result<std::sync::MutexGuard<'_, StubState>, Response> {
    state.lock().map_err(|_| {
        err_response(QsError::new(
            ErrorCode::InternalError,
            "stub state poisoned",
        ))
    })
}

fn json_body(status: StatusCode, value: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn json_ok(value: Value) -> Response {
    json_body(StatusCode::OK, value)
}

fn err_response(err: QsError) -> Response {
    let status =
        StatusCode::from_u16(response::http_status(err.code)).unwrap_or(StatusCode::BAD_REQUEST);
    match serde_json::to_value(ErrorResponse::from(err)) {
        Ok(value) => json_body(status, value),
        Err(_) => json_body(StatusCode::INTERNAL_SERVER_ERROR, Value::Null),
    }
}

fn plain_text(body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
        .into_response()
}

fn sse_response(frame: String) -> Response {
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(frame))
    {
        Ok(resp) => resp,
        Err(_) => err_response(QsError::new(ErrorCode::InternalError, "build sse response")),
    }
}

// ---------- 鉴权（ADR-0006） ----------

async fn auth(State(state): State<Shared>, req: Request, next: Next) -> Response {
    let expected = match lock_state(&state) {
        Ok(guard) => guard.token.clone(),
        Err(resp) => return resp,
    };
    let Some(expected) = expected else {
        return next.run(req).await;
    };
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    match presented {
        Some(value) if value == format!("Bearer {expected}") => next.run(req).await,
        Some(_) => err_response(QsError::new(
            ErrorCode::Unauthorized,
            "invalid bearer token",
        )),
        None => err_response(QsError::new(
            ErrorCode::Unauthorized,
            "missing bearer token",
        )),
    }
}

// ---------- 自描述 ----------

async fn health(State(state): State<Shared>) -> Response {
    match lock_state(&state) {
        Ok(guard) => json_ok(json!({
            "version": version::HEALTH,
            "ok": true,
            "head": guard.seq,
        })),
        Err(resp) => resp,
    }
}

async fn capabilities() -> Response {
    let views: Vec<&str> = VIEWS.iter().map(|v| v.name).collect();
    let error_codes: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    json_ok(json!({
        "version": version::CAPABILITIES,
        "api_version": "v1",
        "views": views,
        "commands": COMMAND_NAMES,
        "events": event_registry::EVENTS,
        "ops": op_registry::OPS,
        "formats": ["json", "md", "text"],
        "limits": limits::limits_json(),
        "error_codes": error_codes,
    }))
}

/// 新建集成页的插件目录：读插件注册表（内置 + `<data_dir>/plugins`），真实/契约模式同一响应。
async fn integrations_list(State(state): State<Shared>) -> Response {
    let data_dir = {
        let guard = match lock_state(&state) {
            Ok(guard) => guard,
            Err(resp) => return resp,
        };
        data_dir_of(&guard)
    };
    let catalog = ints::catalog(&data_dir);
    let (common_schema, common_defaults) = common_props(&catalog);
    json_ok(json!({
        "version": INTEGRATIONS_VERSION,
        "items": ints::templates(&catalog),
        // 集成通用配置（ADR-0020）：GUI 的「通用配置」区用这份 schema 渲染。
        "common_schema": common_schema,
        "common_defaults": common_defaults,
    }))
}

/// 所有插件 schema 里 `x-common` 字段的并集（GUI 通用配置区）。
fn common_props(catalog: &Catalog) -> (Value, Value) {
    let mut schema = json!({ "type": "object", "properties": {} });
    let mut defaults = serde_json::Map::new();
    for plugin in catalog.plugins() {
        let plugin_schema = plugin.schema();
        let Some(properties) = plugin_schema["properties"].as_object() else {
            continue;
        };
        for (key, property) in properties {
            if !property["x-common"].as_bool().unwrap_or(false) {
                continue;
            }
            schema["properties"][key] = property.clone();
            if let Some(default) = property.get("default") {
                defaults.insert(key.clone(), default.clone());
            }
        }
    }
    (schema, Value::Object(defaults))
}

// ---------- ③ 查 + ④ 渲 ----------

async fn view_named(
    State(state): State<Shared>,
    Path(view): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let is_chain = matches!(view.as_str(), "triggers" | "logs" | "dispatches" | "triage");
    let db = if is_chain {
        guard.db.as_ref().or(guard.chain_db.as_ref())
    } else {
        guard.db.as_ref()
    };
    if let Some(db) = db {
        if view == "executions" {
            // 惰性判定：读取执行视图前把心跳超时的 running 标成 lost。
            if let Err(err) =
                qs_store::executions::mark_lost(db, qs_store::executions::HEARTBEAT_STALE_SECONDS)
            {
                return err_response(err);
            }
        }
        if matches!(
            view.as_str(),
            "today"
                | "tasks"
                | "trash"
                | "inbox"
                | "executions"
                | "summary-stats"
                | "triggers"
                | "logs"
                | "dispatches"
                | "triage"
        ) {
            return real_view(db, view.as_str(), &query);
        }
    }
    match view.as_str() {
        "today" | "tasks" => build_tasks_view(&guard, &view, &query),
        // 桩模式没有真库：回收站返回空列表（真库路径在上面）。
        "trash" => {
            let spec = views::view("trash").expect("view registry is static");
            let fields = match parse_fields(&query, spec) {
                Ok(Some(fields)) => fields,
                Ok(None) => spec.default_fields.to_vec(),
                Err(err) => return err_response(err),
            };
            let format = match parse_format(&query) {
                Ok(format) => format,
                Err(err) => return err_response(err),
            };
            empty_view("trash", &fields, format, json!({}))
        }
        "inbox" | "executions" | "sources" | "summary-stats" => {
            let spec = views::view(&view).expect("view registry is static");
            // 桩没有真数据：仍按真库口径校验 history 参数与历史默认字段，便于契约对拍。
            let history = match qs_store::query::parse_history(spec, &query) {
                Ok(history) => history,
                Err(StoreError::Core(err)) => return err_response(err),
                Err(other) => {
                    return err_response(QsError::new(
                        ErrorCode::InternalError,
                        format!("view query failed: {other}"),
                    ));
                }
            };
            let fields = match parse_fields(&query, spec) {
                Ok(Some(fields)) => fields,
                Ok(None) if view == "inbox" && history => {
                    views::INBOX_HISTORY_DEFAULT_FIELDS.to_vec()
                }
                Ok(None) => spec.default_fields.to_vec(),
                Err(err) => return err_response(err),
            };
            let format = match parse_format(&query) {
                Ok(format) => format,
                Err(err) => return err_response(err),
            };
            let stats = if view == "inbox" && history {
                json!({ "triaged": 0, "untriaged": 0 })
            } else {
                json!({})
            };
            empty_view(&view, &fields, format, stats)
        }
        other => err_response(QsError::with_details(
            ErrorCode::ViewNotFound,
            format!("unknown view: {other}"),
            json!({ "view": other }),
        )),
    }
}

/// 真库视图：同一响应包 + 同一渲染器，字段集合与 json 一致。
fn real_view(db: &qs_store::Db, view: &str, query: &HashMap<String, String>) -> Response {
    let format = match parse_format(query) {
        Ok(format) => format,
        Err(err) => return err_response(err),
    };
    let result = match qs_store::query::run(db, view, query) {
        Ok(result) => result,
        Err(qs_store::StoreError::Core(err)) => return err_response(err),
        Err(other) => {
            return err_response(QsError::new(
                ErrorCode::InternalError,
                format!("view query failed: {other}"),
            ));
        }
    };
    match format {
        qs_api::Format::Json => json_ok(view_json(&result)),
        qs_api::Format::Md => plain_text(render::render_md(&result.fields, &result.items)),
        qs_api::Format::Text => plain_text(render::render_text(&result.fields, &result.items)),
    }
}

/// `ViewResult` → `qs.view.v1` 响应体（视图端点与 task.list/task.show 共用）。
fn view_json(result: &qs_store::query::ViewResult) -> Value {
    json!({
        "version": version::VIEW,
        "view": result.view,
        "as_of": result.as_of,
        "rev": result.rev,
        "items": result.items,
        "page": {"next_cursor": null, "total": result.total},
        "stats": result.stats,
    })
}

// ---------- 真库写入 / 命令 ----------

/// 单进程唯一设备 id（暂固定为 `server`）。
const DEVICE_ID: &str = "server";

fn batch_json(outcome: &qs_store::mutation::BatchOutcome) -> Value {
    json!({
        "version": version::BATCH,
        "mutation_id": outcome.mutation_id,
        "changes": outcome.changes,
        "undo_hint": outcome.undo_hint,
    })
}

/// `POST /v1/mutations` 真实现。
fn mutate_real(db: &qs_store::Db, body: &Value) -> Response {
    let Some(mutation_id) = body["id"].as_str().or_else(|| body["mutation_id"].as_str()) else {
        return err_response(QsError::new(
            ErrorCode::InvalidArgument,
            "missing field: id",
        ));
    };
    let ops = body["ops"].as_array().cloned().unwrap_or_default();
    let dry_run = body["dry_run"].as_bool().unwrap_or(false);
    let service = qs_store::mutation::Mutations::new(db, DEVICE_ID);
    match service.apply(mutation_id, &ops, dry_run) {
        Ok(outcome) => json_ok(batch_json(&outcome)),
        Err(err) => err_response(err),
    }
}

/// `POST /v1/mutations/{id}/undo` 真实现。
fn undo_real(db: &qs_store::Db, mutation_id: &str) -> Response {
    match qs_store::mutation::Mutations::new(db, DEVICE_ID).undo(mutation_id) {
        Ok(outcome) => json_ok(json!({
            "version": version::BATCH,
            "mutation_id": outcome.mutation_id,
            "undoed": outcome.undoed,
            "skipped": outcome.skipped,
        })),
        Err(err) => err_response(err),
    }
}

/// 参数缺失错误（命令层，带 `command/field` details）。
fn missing_arg(command: &str, field: &str) -> QsError {
    QsError::with_details(
        ErrorCode::InvalidArgument,
        format!("missing required arg: {field}"),
        json!({ "command": command, "field": field }),
    )
}

/// 可选字符串参数：是字符串才转发（缺省/null 不写，保持 patch 语义）。
fn copy_optional_strs(op: &mut Map<String, Value>, args: &Value, fields: &[&str]) {
    for field in fields {
        if let Some(value) = args[*field].as_str() {
            op.insert((*field).to_owned(), json!(value));
        }
    }
}

/// `tags` 参数：必须是字符串数组（空数组合法 = 清空标签）；缺省/null → 不传。
fn optional_tags(command: &str, args: &Value) -> std::result::Result<Option<Value>, QsError> {
    match args.get("tags") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
            Ok(Some(Value::Array(items.clone())))
        }
        Some(_) => Err(QsError::with_details(
            ErrorCode::InvalidArgument,
            "tags must be an array of strings",
            json!({ "command": command, "field": "tags" }),
        )),
    }
}

/// 命令 → 单个 Op（写入命令）；未实现命令返回 `NotImplemented`。
fn command_ops(command: &str, args: &Value) -> std::result::Result<Vec<Value>, QsError> {
    let required = |field: &str| -> std::result::Result<String, QsError> {
        args[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| missing_arg(command, field))
    };
    let mut op = Map::new();
    match command {
        "task.add" => {
            op.insert("op".to_owned(), json!("task.create"));
            op.insert("title".to_owned(), json!(required("title")?));
            copy_optional_strs(
                &mut op,
                args,
                &[
                    "group_id",
                    "due_at",
                    "priority",
                    "source_id",
                    "external_id",
                    "url",
                    "description",
                ],
            );
            if let Some(tags) = optional_tags(command, args)? {
                op.insert("tags".to_owned(), tags);
            }
            // 来源扩展位（ADR-0008）：只透传 JSON 对象；非对象交给 store 校验，这里不猜。
            if let Some(ext) = args.get("ext").filter(|value| value.is_object()) {
                op.insert("ext".to_owned(), ext.clone());
            }
        }
        "task.update" => {
            op.insert("op".to_owned(), json!("task.update"));
            op.insert("id".to_owned(), json!(required("id")?));
            for field in [
                "title",
                "group_id",
                "due_at",
                "priority",
                "url",
                "description",
            ] {
                if let Some(value) = args[field].as_str() {
                    op.insert(field.to_owned(), json!(value));
                }
            }
            if let Some(tags) = optional_tags(command, args)? {
                op.insert("tags".to_owned(), tags);
            }
        }
        "task.reorder" => {
            let Some(items) = args["ids"].as_array() else {
                return Err(missing_arg(command, "ids"));
            };
            if items.is_empty() {
                return Err(QsError::with_details(
                    ErrorCode::InvalidArgument,
                    "ids must be a non-empty array of task ids",
                    json!({ "command": command, "field": "ids" }),
                ));
            }
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let id = item.as_str().ok_or_else(|| {
                    QsError::with_details(
                        ErrorCode::InvalidArgument,
                        "ids must be an array of task id strings",
                        json!({ "command": command, "field": "ids" }),
                    )
                })?;
                ids.push(json!(id));
            }
            op.insert("op".to_owned(), json!("task.reorder"));
            op.insert("ids".to_owned(), Value::Array(ids));
            return Ok(vec![Value::Object(op)]);
        }
        "task.done" => {
            op.insert("op".to_owned(), json!("task.complete"));
            op.insert("id".to_owned(), json!(required("id")?));
            // 只接受 user/agent，其余落回 user。
            let done_source = args["done_source"].as_str().unwrap_or("user");
            op.insert("done_source".to_owned(), json!(done_source));
        }
        "task.unbundle" => {
            op.insert("op".to_owned(), json!("task.unbundle"));
            op.insert("id".to_owned(), json!(required("id")?));
        }
        "task.bundle" => {
            let Some(items) = args["ids"].as_array() else {
                return Err(missing_arg(command, "ids"));
            };
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let id = item.as_str().ok_or_else(|| {
                    QsError::with_details(
                        ErrorCode::InvalidArgument,
                        "ids must be an array of task id strings",
                        json!({ "command": command, "field": "ids" }),
                    )
                })?;
                ids.push(json!(id));
            }
            op.insert("op".to_owned(), json!("task.bundle"));
            op.insert("ids".to_owned(), Value::Array(ids));
            copy_optional_strs(&mut op, args, &["title", "id"]);
        }
        "task.reopen" | "task.delete" | "task.restore" | "task.purge" => {
            let name = command.trim_start_matches("task.");
            op.insert("op".to_owned(), json!(format!("task.{name}")));
            op.insert("id".to_owned(), json!(required("id")?));
        }
        "task.note" => {
            op.insert("op".to_owned(), json!("task.note"));
            op.insert("id".to_owned(), json!(required("id")?));
            op.insert("text".to_owned(), json!(required("text")?));
        }
        "task.claim" => {
            op.insert("op".to_owned(), json!("execution.attach"));
            op.insert("task_id".to_owned(), json!(required("id")?));
            let session_id = args["session_id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| qs_core::new_id().to_string());
            op.insert("session_id".to_owned(), json!(session_id));
            op.insert(
                "runner".to_owned(),
                json!(args["runner"].as_str().unwrap_or("agent")),
            );
        }
        "session.attach" => {
            op.insert("op".to_owned(), json!("execution.attach"));
            op.insert("task_id".to_owned(), json!(required("task_id")?));
            op.insert("session_id".to_owned(), json!(required("session_id")?));
            op.insert("runner".to_owned(), json!(required("runner")?));
        }
        "session.detach" => {
            op.insert("op".to_owned(), json!("execution.finish"));
            op.insert(
                "execution_id".to_owned(),
                json!(
                    args["execution_id"]
                        .as_str()
                        .or_else(|| args["id"].as_str())
                        .ok_or_else(|| missing_arg(command, "execution_id"))?
                ),
            );
            if let Some(summary) = args["summary"].as_str() {
                op.insert("summary".to_owned(), json!(summary));
            }
        }
        other => {
            return Err(QsError::with_details(
                ErrorCode::NotImplemented,
                format!("command not implemented: {other}"),
                json!({ "command": other }),
            ));
        }
    }
    Ok(vec![Value::Object(op)])
}

/// `POST /v1/commands/{name}` 真实现：写命令走 Mutations，读命令走视图/事件。
fn command_real(state: &StubState, name: &str, args: &Value) -> Response {
    let Some(db) = state.db.as_ref() else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "database unavailable",
        ));
    };
    match name {
        "task.list" => command_view(db, "tasks", args),
        "summary.stats" => command_view(db, "summary-stats", args),
        "task.show" => match args["id"].as_str() {
            Some(id) => command_view(db, &format!("task/{id}"), &json!({})),
            None => err_response(missing_arg(name, "id")),
        },
        "events.tail" => {
            let since = args["since"].as_u64().unwrap_or(0);
            let limit = args["limit"].as_u64().unwrap_or(50) as u32;
            match (
                store_events::after(db, since, limit),
                store_events::head(db),
            ) {
                (Ok(events), Ok(head)) => json_ok(json!({
                    "version": version::EVENTS,
                    "head": head,
                    "events": events.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
                })),
                (Err(StoreError::Core(err)), _) | (_, Err(StoreError::Core(err))) => {
                    err_response(err)
                }
                _ => err_response(QsError::new(ErrorCode::InternalError, "read events failed")),
            }
        }
        "task.beat" => {
            let Some(id) = args["id"].as_str() else {
                return err_response(missing_arg(name, "id"));
            };
            match qs_store::executions::running_for_task(db, id) {
                Ok(Some(execution_id)) => {
                    let op = json!({"op": "execution.heartbeat", "execution_id": execution_id});
                    let mutation_id = qs_core::new_id().to_string();
                    match qs_store::mutation::Mutations::new(db, DEVICE_ID).apply(
                        &mutation_id,
                        &[op],
                        false,
                    ) {
                        Ok(outcome) => json_ok(batch_json(&outcome)),
                        Err(err) => err_response(err),
                    }
                }
                Ok(None) => err_response(QsError::with_details(
                    ErrorCode::NotFound,
                    format!("no running execution for task: {id}"),
                    json!({ "task": id }),
                )),
                Err(err) => err_response(err),
            }
        }
        "source.test" => {
            let Some(id) = args["id"].as_str() else {
                return err_response(missing_arg(name, "id"));
            };
            let Some(local) = state.local_db.as_ref() else {
                return err_response(QsError::new(
                    ErrorCode::InternalError,
                    "local database unavailable",
                ));
            };
            match store_ingest::test_source(local, id) {
                Ok(Some(_)) => json_ok(json!({
                    "version": version::SOURCE_TEST,
                    "ok": true,
                    "latency_ms": 0,
                    "error": null,
                })),
                Ok(None) => err_response(QsError::with_details(
                    ErrorCode::NotFound,
                    format!("source not found: {id}"),
                    json!({ "source": id }),
                )),
                Err(StoreError::Core(err)) => err_response(err),
                Err(other) => err_response(QsError::new(
                    ErrorCode::InternalError,
                    format!("source test failed: {other}"),
                )),
            }
        }
        _ => {
            let ops = match command_ops(name, args) {
                Ok(ops) => ops,
                Err(err) => return err_response(err),
            };
            let mutation_id = qs_core::new_id().to_string();
            match qs_store::mutation::Mutations::new(db, DEVICE_ID).apply(&mutation_id, &ops, false)
            {
                Ok(outcome) => json_ok(batch_json(&outcome)),
                Err(err) => err_response(err),
            }
        }
    }
}

/// 读命令 → 视图查询（args 直接作为 query 参数：`filter.status`/`limit`）。
fn command_view(db: &qs_store::Db, view: &str, args: &Value) -> Response {
    let mut params = HashMap::new();
    if let Some(map) = args.as_object() {
        for (key, value) in map {
            match value {
                Value::String(text) => {
                    params.insert(key.clone(), text.clone());
                }
                Value::Number(number) => {
                    params.insert(key.clone(), number.to_string());
                }
                _ => {}
            }
        }
    }
    match qs_store::query::run(db, view, &params) {
        Ok(result) => json_ok(view_json(&result)),
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => err_response(QsError::new(
            ErrorCode::InternalError,
            format!("view query failed: {other}"),
        )),
    }
}

fn empty_view(view: &str, fields: &[&str], format: qs_api::Format, stats: Value) -> Response {
    let projected: Vec<Map<String, Value>> = Vec::new();
    match format {
        qs_api::Format::Json => json_ok(json!({
            "version": version::VIEW,
            "view": view,
            "as_of": time::now_ts(),
            "rev": 42,
            "items": projected,
            "page": {"next_cursor": null, "total": 0},
            "stats": stats,
        })),
        qs_api::Format::Md => plain_text(render::render_md(fields, &projected)),
        qs_api::Format::Text => plain_text(render::render_text(fields, &projected)),
    }
}

async fn view_task(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if let Some(db) = guard.db.as_ref() {
        return real_view(db, &format!("task/{id}"), &query);
    }
    let Some(row) = guard.tasks.get(&id) else {
        return err_response(QsError::with_details(
            ErrorCode::NotFound,
            "task not found",
            json!({ "id": id }),
        ));
    };
    let spec = views::view("task/{id}").expect("view registry is static");
    let Some(map) = row.as_object() else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "task row is not object",
        ));
    };
    let projected = views::project(map, spec.default_fields);
    json_ok(json!({
        "version": version::VIEW,
        "view": format!("task/{id}"),
        "as_of": time::now_ts(),
        "rev": 42,
        "items": [projected],
        "page": {"next_cursor": null, "total": 1},
        "stats": {},
    }))
}

/// 解析 `fields`（白名单校验），`None` = 未提供。
fn parse_fields(
    query: &HashMap<String, String>,
    spec: &ViewSpec,
) -> Result<Option<Vec<&'static str>>, QsError> {
    let Some(raw) = query.get("fields") else {
        return Ok(None);
    };
    let mut fields = Vec::new();
    for name in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some(field) = spec.fields.iter().find(|f| **f == name) else {
            return Err(QsError::with_details(
                ErrorCode::InvalidField,
                format!("field not in view whitelist: {name}"),
                json!({ "field": name, "view": spec.name }),
            ));
        };
        fields.push(*field);
    }
    Ok(Some(fields))
}

fn parse_format(query: &HashMap<String, String>) -> Result<qs_api::Format, QsError> {
    match query.get("format") {
        Some(raw) => raw.parse(),
        None => Ok(qs_api::Format::Json),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterOp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

fn filter_value(query: &HashMap<String, String>, field: &str) -> Option<(String, FilterOp)> {
    for (key, value) in query {
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        let (name, op) = match rest.split_once("__") {
            Some((name, "lte")) => (name, FilterOp::Le),
            Some((name, "lt")) => (name, FilterOp::Lt),
            Some((name, "gte")) => (name, FilterOp::Ge),
            Some((name, "gt")) => (name, FilterOp::Gt),
            Some(_) => continue,
            None => (rest, FilterOp::Eq),
        };
        if name == field {
            return Some((value.clone(), op));
        }
    }
    None
}

fn build_tasks_view(state: &StubState, name: &str, query: &HashMap<String, String>) -> Response {
    let spec = views::view(name).expect("view registry is static");
    // 与真库口径一致：history 仅 inbox 支持（tasks/today 传 history=1 → invalid_argument）。
    if let Err(err) = qs_store::query::parse_history(spec, query) {
        return match err {
            StoreError::Core(err) => err_response(err),
            other => err_response(QsError::new(
                ErrorCode::InternalError,
                format!("view query failed: {other}"),
            )),
        };
    }
    let fields = match parse_fields(query, spec) {
        Ok(Some(fields)) => fields,
        Ok(None) => spec.default_fields.to_vec(),
        Err(err) => return err_response(err),
    };
    let format = match parse_format(query) {
        Ok(format) => format,
        Err(err) => return err_response(err),
    };
    // 过滤字段白名单（只接受 spec.filters）。
    for key in query.keys().filter(|k| k.starts_with("filter.")) {
        let rest = key.trim_start_matches("filter.");
        let field = rest.split("__").next().unwrap_or(rest);
        if !spec.filters.contains(&field) {
            return err_response(QsError::with_details(
                ErrorCode::InvalidFilter,
                format!("filter field not allowed for view {}: {field}", spec.name),
                json!({ "field": field, "view": spec.name }),
            ));
        }
    }

    if let Some(order) = query.get("order")
        && !matches!(order.trim(), "manual" | "updated")
    {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "order must be manual or updated",
            json!({ "field": "order", "value": order }),
        ));
    }
    let mut rows: Vec<&Value> = state.tasks.values().collect();
    if query.get("order").map(String::as_str) == Some("manual") {
        rows.sort_by(|a, b| {
            let key = |row: &Value| {
                (
                    row["sort"].as_i64().unwrap_or(0),
                    row["created_at"].as_str().unwrap_or_default().to_owned(),
                    row["id"].as_str().unwrap_or_default().to_owned(),
                )
            };
            key(a).cmp(&key(b))
        });
    } else {
        rows.sort_by_key(|row| row["updated_at"].as_str().unwrap_or_default().to_owned());
    }
    rows.retain(|row| matches_filters(row, query));
    if name == "today" {
        rows.retain(|row| in_today_scope(row));
    }
    let total = rows.len() as u64;

    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(limits::DEFAULT_PAGE_LIMIT as usize);
    let rows: Vec<&Value> = rows.into_iter().take(limit).collect();
    let projected: Vec<Map<String, Value>> = rows
        .iter()
        .filter_map(|row| row.as_object())
        .map(|row| views::project(row, &fields))
        .collect();

    let stats = view_stats(name, &rows);
    match format {
        qs_api::Format::Json => json_ok(json!({
            "version": version::VIEW,
            "view": name,
            "as_of": time::now_ts(),
            "rev": 42,
            "items": projected,
            "page": {"next_cursor": null, "total": total},
            "stats": stats,
        })),
        qs_api::Format::Md => plain_text(render::render_md(&fields, &projected)),
        qs_api::Format::Text => plain_text(render::render_text(&fields, &projected)),
    }
}

fn matches_filters(row: &Value, query: &HashMap<String, String>) -> bool {
    for field in ["status", "priority", "group_id", "done_source"] {
        if let Some((value, op)) = filter_value(query, field) {
            let actual = row[field].as_str().unwrap_or_default();
            let hit = op == FilterOp::Eq && value.split(',').any(|v| v == actual);
            if !hit {
                return false;
            }
        }
    }
    if let Some((value, op)) = filter_value(query, "due_at") {
        let Some(actual) = row["due_at"].as_str() else {
            return false;
        };
        let (Ok(actual), Ok(want)) = (time::parse_ts(actual), time::parse_ts(&value)) else {
            return false;
        };
        let hit = match op {
            FilterOp::Eq => actual == want,
            FilterOp::Lt => actual < want,
            FilterOp::Le => actual <= want,
            FilterOp::Gt => actual > want,
            FilterOp::Ge => actual >= want,
        };
        if !hit {
            return false;
        }
    }
    true
}

/// `today` 作用域：执行中，或 due_at 落在今天（UTC 口径）或已逾期。
fn in_today_scope(task: &Value) -> bool {
    if task["executing"].as_bool().unwrap_or(false) {
        return true;
    }
    let Some(due) = task["due_at"].as_str() else {
        return false;
    };
    let Ok(due) = time::parse_ts(due) else {
        return false;
    };
    let now = time::now();
    due.date() == now.date() || due <= now
}

/// stats 只统计视图作用域内的行（与 items 同集合，便于客户端自检）。
fn view_stats(name: &str, rows: &[&Value]) -> Value {
    let now = time::now();
    let (mut todo, mut done, mut overdue) = (0_u64, 0_u64, 0_u64);
    for row in rows {
        match row["status"].as_str() {
            Some("todo") => {
                todo += 1;
                if row["due_at"]
                    .as_str()
                    .and_then(|s| time::parse_ts(s).ok())
                    .is_some_and(|due| due <= now)
                {
                    overdue += 1;
                }
            }
            Some("done") => done += 1,
            _ => {}
        }
    }
    match name {
        "today" => json!({ "todo": todo, "done": done, "overdue": overdue }),
        "tasks" => json!({ "todo": todo, "done": done }),
        _ => json!({}),
    }
}

// ---------- ⑤ 事 ----------

// ---------- 真库实现 ----------

/// 事件流真实现：`since` 或非 SSE → JSON 历史；`Accept: text/event-stream` → SSE 回放。
fn events_real(
    state: &StubState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Response {
    let (Some(db), Some(local)) = (state.db.as_ref(), state.local_db.as_ref()) else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "database unavailable",
        ));
    };
    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false)
        || headers.contains_key("last-event-id");
    if !wants_sse {
        let since = query
            .get("since")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let limit = query
            .get("limit")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(50);
        let events = match store_events::after(db, since, limit) {
            Ok(events) => events,
            Err(StoreError::Core(err)) => return err_response(err),
            Err(other) => {
                return err_response(QsError::new(
                    ErrorCode::InternalError,
                    format!("read events failed: {other}"),
                ));
            }
        };
        let head = store_events::head(db).unwrap_or_default();
        return json_ok(json!({
            "version": version::EVENTS,
            "head": head,
            "events": events.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
        }));
    }
    // SSE：Last-Event-ID 优先，其次 local.db 的 events cursor，最后从 0 回放。
    let cursor = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            store_ingest::read_cursor(local, "events")
                .ok()
                .flatten()
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let events = match store_events::after(db, cursor, 50) {
        Ok(events) => events,
        Err(StoreError::Core(err)) => return err_response(err),
        Err(other) => {
            return err_response(QsError::new(
                ErrorCode::InternalError,
                format!("read events failed: {other}"),
            ));
        }
    };
    let mut frames = String::new();
    for event in &events {
        frames.push_str(&event.sse_frame());
    }
    if let Some(last) = events.last() {
        let _ = store_ingest::write_cursor(local, "events", &last.seq.to_string());
    }
    sse_response(frames)
}

/// ingest 真实现：信封错误整批失败，单条错误只进 dropped。
fn ingest_real(db: &qs_store::Db, local: &qs_store::Db, body: &Value) -> Response {
    let Some(mutation_id) = body["mutation_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return err_response(QsError::with_details(
            ErrorCode::MissingMutationId,
            "ingest requires client mutation_id for idempotent retry",
            Value::Null,
        ));
    };
    let Some(source) = body["source"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "missing field: source",
            json!({ "field": "source" }),
        ));
    };
    let request = store_ingest::IngestRequest {
        mutation_id,
        source,
        cursor: body["cursor"].as_str().map(str::to_owned),
        items: body["items"].as_array().cloned().unwrap_or_default(),
        client_dropped: body["dropped"].as_array().cloned().unwrap_or_default(),
    };
    match store_ingest::apply(db, local, &request) {
        Ok(outcome) => json_ok(outcome.to_json()),
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => err_response(QsError::new(
            ErrorCode::InternalError,
            format!("ingest failed: {other}"),
        )),
    }
}

async fn events(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if guard.db.is_some() {
        return events_real(&guard, &headers, &query);
    }
    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false);
    if !wants_sse {
        return json_ok(json!({
            "version": version::EVENTS,
            "head": 42,
            "events": [completed_event(), updated_event()],
        }));
    }
    match headers.get("last-event-id").and_then(|v| v.to_str().ok()) {
        Some("40") => sse_response(format!(
            "id: 41\nevent: task.completed\ndata: {}\n\n",
            serde_json::to_string(&completed_event()).unwrap_or_default()
        )),
        Some("1") => sse_response("event: reset\ndata: {\"head\":128}\n\n".to_owned()),
        _ => sse_response(String::new()),
    }
}

fn completed_event() -> Value {
    json!({
        "version": version::EVENT,
        "name": "task.completed",
        "at": "2026-12-08T09:00:00.000Z",
        "entity": "task",
        "entity_id": TASK_1,
        "payload": {
            "seq": 41,
            "mutation_id": "01930f00-0000-7000-8000-0000000000a2",
            "op": "task.complete",
            "fields": {"status": {"was": "todo", "now": "done"}, "completed_at": {"was": null, "now": "2026-12-08T09:00:00.000Z"}}
        }
    })
}

fn updated_event() -> Value {
    json!({
        "version": version::EVENT,
        "name": "task.updated",
        "at": "2026-12-08T09:01:00.000Z",
        "entity": "task",
        "entity_id": TASK_2,
        "payload": {
            "seq": 42,
            "mutation_id": "01930f00-0000-7000-8000-0000000000a3",
            "op": "task.update",
            "fields": {"title": {"was": "旧标题", "now": "改标题"}}
        }
    })
}

async fn subscribe(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(url) = body["url"].as_str() else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "missing required arg: url",
            json!({ "field": "url" }),
        ));
    };
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "subscription url must be http(s)",
            json!({ "field": "url" }),
        ));
    }
    let events: Vec<&str> = body["events"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    for name in &events {
        if !event_registry::is_known_event(name) {
            return err_response(QsError::with_details(
                ErrorCode::InvalidEvent,
                format!("unknown event name: {name}"),
                json!({ "event": name }),
            ));
        }
    }
    if let Some(db) = guard.db.as_ref() {
        let secret_ref = body["secret"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|_| "local");
        let names: Vec<String> = events.iter().map(|n| (*n).to_owned()).collect();
        return match store_subscriptions::create(db, url, &names, secret_ref) {
            Ok(subscription) => json_ok(subscription),
            Err(StoreError::Core(err)) => err_response(err),
            Err(other) => err_response(QsError::new(
                ErrorCode::InternalError,
                format!("create subscription failed: {other}"),
            )),
        };
    }
    json_ok(json!({
        "version": version::SUBSCRIPTIONS,
        "id": qs_core::new_id(),
        "url": url,
        "events": events,
        "secret_set": body["secret"].as_str().map(|s| !s.is_empty()).unwrap_or(false),
        "created_at": time::now_ts(),
    }))
}

// ---------- ① 写 ----------

async fn mutate(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if let Some(db) = guard.db.as_ref() {
        return mutate_real(db, &body);
    }
    let Some(mutation_id) = body["id"].as_str().map(str::to_owned) else {
        return err_response(QsError::new(
            ErrorCode::InvalidArgument,
            "missing field: id",
        ));
    };
    let ops = body["ops"].as_array().cloned().unwrap_or_default();
    let dry_run = body["dry_run"].as_bool().unwrap_or(false);
    if let Some(err) = validate_ops(&ops) {
        return err_response(err);
    }
    let digest = digest_ops(&Value::Array(ops.clone()));
    // 幂等：同 id 同体重放 / 同 id 不同体冲突（ADR-0010）。
    if let Some(stored) = guard.batches.get(&mutation_id) {
        if stored.digest != digest {
            return err_response(QsError::with_details(
                ErrorCode::IdempotencyConflict,
                "mutation id reused with different body",
                json!({ "mutation_id": mutation_id }),
            ));
        }
        return json_ok(stored.result.clone());
    }
    match apply_ops(&mut guard, &mutation_id, &ops, dry_run) {
        Ok(result) => json_ok(result),
        Err(err) => err_response(err),
    }
}

fn validate_ops(ops: &[Value]) -> Option<QsError> {
    if ops.len() > limits::MAX_OPS_PER_BATCH {
        return Some(QsError::with_details(
            ErrorCode::TooManyOps,
            format!("batch exceeds {} ops", limits::MAX_OPS_PER_BATCH),
            json!({ "limit": limits::MAX_OPS_PER_BATCH }),
        ));
    }
    let mut seen: HashMap<String, ()> = HashMap::new();
    for (index, op) in ops.iter().enumerate() {
        let Some(name) = op["op"].as_str() else {
            return Some(QsError::with_details(
                ErrorCode::InvalidArgument,
                "missing field: op",
                json!({ "index": index }),
            ));
        };
        if !op_registry::is_known_op(name) {
            return Some(QsError::with_details(
                ErrorCode::UnknownOp,
                format!("unknown op: {name}"),
                json!({ "op": name, "index": index }),
            ));
        }
        if name == "task.create" && op["title"].as_str().is_none() {
            return Some(QsError::with_details(
                ErrorCode::InvalidArgument,
                "missing field: title",
                json!({ "op": name, "field": "title" }),
            ));
        }
        if let Some(id) = op["id"].as_str()
            && seen.insert(id.to_owned(), ()).is_some()
        {
            return Some(QsError::with_details(
                ErrorCode::DuplicateEntityOp,
                "same entity appears twice in one batch",
                json!({ "entity": "task", "entity_id": id }),
            ));
        }
    }
    None
}

fn apply_ops(
    state: &mut StubState,
    mutation_id: &str,
    ops: &[Value],
    dry_run: bool,
) -> Result<Value, QsError> {
    let mut changes = Vec::new();
    let mut entity_ids: Vec<String> = Vec::new();
    let mut touched: Vec<(String, String)> = Vec::new();
    let mut window = UndoWindow::Other;
    for op in ops {
        let name = op["op"].as_str().unwrap_or_default();
        let seq_base = state.seq;
        let seq = if dry_run {
            None
        } else {
            Some(seq_base + changes.len() as u64 + 1)
        };
        match name {
            "task.create" => {
                let id = qs_core::new_id().to_string();
                let mut fields = Map::new();
                fields.insert("title".into(), diff(None, op["title"].clone()));
                fields.insert("status".into(), diff(None, json!("todo")));
                for key in ["group_id", "priority"] {
                    if !op[key].is_null() {
                        fields.insert(key.into(), diff(None, op[key].clone()));
                        touched.push((id.clone(), key.to_owned()));
                    }
                }
                if let Some(due) = op["due_at"].as_str() {
                    let due = time::parse_ts(due)
                        .map(time::format_ts)
                        .unwrap_or_else(|_| due.to_owned());
                    fields.insert("due_at".into(), diff(None, json!(due)));
                    touched.push((id.clone(), "due_at".to_owned()));
                }
                fields.insert("created_at".into(), diff(None, json!(time::now_ts())));
                changes.push(change(seq, "task", &id, name, fields));
                entity_ids.push(id);
                window = UndoWindow::Create;
            }
            "task.complete" => {
                let Some(id) = op["id"].as_str() else {
                    return Err(QsError::new(
                        ErrorCode::InvalidArgument,
                        "missing field: id",
                    ));
                };
                let mut fields = Map::new();
                fields.insert("status".into(), diff(Some(json!("todo")), json!("done")));
                fields.insert("completed_at".into(), diff(None, json!(time::now_ts())));
                let source = op["done_source"].as_str().unwrap_or("user");
                fields.insert("done_source".into(), diff(None, json!(source)));
                changes.push(change(seq, "task", id, name, fields));
                entity_ids.push(id.to_owned());
                touched.push((id.to_owned(), "status".to_owned()));
            }
            "task.update" => {
                let Some(id) = op["id"].as_str() else {
                    return Err(QsError::new(
                        ErrorCode::InvalidArgument,
                        "missing field: id",
                    ));
                };
                let mut fields = Map::new();
                for key in ["title", "group_id", "due_at", "priority"] {
                    if let Some(now) = op[key].as_str() {
                        let was = state
                            .tasks
                            .get(id)
                            .and_then(|row| row[key].as_str())
                            .map(|s| json!(s));
                        fields.insert(key.into(), diff(was, json!(now)));
                        touched.push((id.to_owned(), key.to_owned()));
                    }
                }
                changes.push(change(seq, "task", id, name, fields));
                entity_ids.push(id.to_owned());
            }
            other => {
                return Err(QsError::with_details(
                    ErrorCode::NotImplemented,
                    format!("op not implemented: {other}"),
                    json!({ "op": other }),
                ));
            }
        }
    }
    if dry_run {
        return Ok(json!({
            "version": version::BATCH,
            "mutation_id": null,
            "changes": changes,
            "undo_hint": null,
        }));
    }
    let applied_at = time::now_ts();
    let result = json!({
        "version": version::BATCH,
        "mutation_id": mutation_id,
        "changes": changes,
        "undo_hint": {
            "mutation_id": mutation_id,
            "kind": "undo",
            "undoable_until": applied_at,
        },
    });
    state.seq += entity_ids.len() as u64;
    state.batches.insert(
        mutation_id.to_owned(),
        StoredBatch {
            digest: digest_ops(&Value::Array(ops.to_vec())),
            result: result.clone(),
            undone_by: None,
            entity_ids,
            applied_at,
            window,
            touched,
        },
    );
    Ok(result)
}

fn change(
    seq: Option<u64>,
    entity: &str,
    entity_id: &str,
    op: &str,
    fields: Map<String, Value>,
) -> Value {
    json!({
        "seq": seq,
        "entity": entity,
        "entity_id": entity_id,
        "op": op,
        "fields": fields,
    })
}

fn diff(was: Option<Value>, now: Value) -> Value {
    json!({ "was": was.unwrap_or(Value::Null), "now": now })
}

async fn undo(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let mut guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if let Some(db) = guard.db.as_ref() {
        return undo_real(db, &id);
    }
    let Some(batch) = guard.batches.get(&id).cloned() else {
        return err_response(QsError::with_details(
            ErrorCode::NotFound,
            "mutation not found",
            json!({ "mutation_id": id }),
        ));
    };
    if let Some(undone_by) = &batch.undone_by {
        return err_response(QsError::with_details(
            ErrorCode::AlreadyUndone,
            "batch already undone",
            json!({ "undone_by": undone_by }),
        ));
    }
    // 超窗判定（ADR-0010：create 7 天、其余 90 天）。
    let applied_at = match time::parse_ts(&batch.applied_at) {
        Ok(at) => at,
        Err(_) => return err_response(QsError::new(ErrorCode::InternalError, "bad applied_at")),
    };
    let window_days = match batch.window {
        UndoWindow::Create => limits::UNDO_WINDOW_CREATE_DAYS,
        UndoWindow::Other => limits::UNDO_WINDOW_OTHER_DAYS,
    };
    if (time::now() - applied_at).whole_days().unsigned_abs() > window_days {
        return err_response(QsError::with_details(
            ErrorCode::UndoExpired,
            "undo window expired",
            json!({
                "kind": "user",
                "applied_at": batch.applied_at,
                "window_days": window_days,
            }),
        ));
    }
    // 冲突：批次落库之后，别的批次改过同样字段 → 整批拒绝。
    let mut conflicts = Vec::new();
    for (entity_id, field) in &batch.touched {
        for (other_id, other) in &guard.batches {
            if other_id == &id || other.applied_at <= batch.applied_at {
                continue;
            }
            if other
                .touched
                .iter()
                .any(|(e, f)| e == entity_id && f == field)
            {
                conflicts.push(json!({
                    "entity": "task",
                    "entity_id": entity_id,
                    "field": field,
                    "conflicting_mutation_id": other_id,
                    "at": other.applied_at,
                }));
            }
        }
    }
    if !conflicts.is_empty() {
        return err_response(QsError::with_details(
            ErrorCode::UndoConflict,
            "field changed by a later batch; batch rejected",
            Value::Array(conflicts),
        ));
    }
    let compensation = qs_core::new_id().to_string();
    if let Some(stored) = guard.batches.get_mut(&id) {
        stored.undone_by = Some(compensation.clone());
    }
    let undoed: Vec<Value> = batch
        .entity_ids
        .iter()
        .map(|entity_id| json!({"entity": "task", "entity_id": entity_id}))
        .collect();
    json_ok(json!({
        "version": version::BATCH,
        "mutation_id": compensation,
        "undoed": undoed,
        "skipped": [],
    }))
}

// ---------- ② 入 ----------

async fn ingest(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if let (Some(db), Some(local)) = (guard.db.as_ref(), guard.local_db.as_ref()) {
        return ingest_real(db, local, &body);
    }
    let Some(mutation_id) = body["mutation_id"].as_str().map(str::to_owned) else {
        return err_response(QsError::with_details(
            ErrorCode::MissingMutationId,
            "ingest requires client mutation_id for idempotent retry",
            Value::Null,
        ));
    };
    let source = body["source"].as_str().unwrap_or_default().to_owned();
    if source != SOURCE_CRON {
        return err_response(QsError::with_details(
            ErrorCode::SourceNotConfigured,
            format!("source not registered: {source}"),
            json!({ "source": source }),
        ));
    }
    let items = body["items"].as_array().cloned().unwrap_or_default();
    if items.len() > limits::INGEST_MAX_ITEMS {
        return err_response(QsError::with_details(
            ErrorCode::BatchTooLarge,
            "ingest batch exceeds 500 items or 2MiB",
            json!({ "max_items": limits::INGEST_MAX_ITEMS, "max_bytes": limits::INGEST_MAX_BYTES }),
        ));
    }
    let mut created = 0;
    let mut updated = 0;
    let mut skipped = 0;
    let mut dropped = Vec::new();
    for item in &items {
        let external_id = item["external_id"].as_str().unwrap_or_default().to_owned();
        if item["title"].as_str().is_none() {
            dropped.push(json!({"external_id": external_id, "reason": "schema:title"}));
            continue;
        }
        let Some(incoming) = item["source_updated_at"].as_str() else {
            dropped
                .push(json!({"external_id": external_id, "reason": "missing_source_updated_at"}));
            continue;
        };
        let key = (source.clone(), external_id.clone());
        match guard.items.get(&key) {
            Some(stored) if incoming < stored.as_str() => {
                dropped.push(json!({"external_id": external_id, "reason": "stale"}));
            }
            Some(stored) if incoming == stored.as_str() => {
                skipped += 1;
            }
            Some(_) => updated += 1,
            None => created += 1,
        }
        guard.items.insert(key, incoming.to_owned());
    }
    let cursor_saved = body["cursor"].as_str().is_some() && !items.is_empty();
    json_ok(json!({
        "version": version::BATCH,
        "mutation_id": mutation_id,
        "applied": {"created": created, "updated": updated, "skipped": skipped},
        "dropped": dropped,
        "cursor_saved": cursor_saved,
    }))
}

/// `has_credential` 以运行时口径为准：凭据文件或机器层 x-secret 任一有值即算已保存。
fn effective_has_credential(source: &mut Value, machine: &Value) {
    let id = source["id"].as_str().unwrap_or_default().to_owned();
    let values = crate::integrations::machine_values(machine, &id);
    if crate::integrations::machine_has_secret(&source["config_schema"], &values) {
        source["has_credential"] = json!(true);
    }
}

async fn sources_list(State(state): State<Shared>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    if let Some(local) = guard.local_db.as_ref() {
        return match store_sources::list(local) {
            Ok(mut items) => {
                let data_dir = data_dir_of(&guard);
                let machine = crate::integrations::load_machine(&data_dir);
                for item in &mut items {
                    effective_has_credential(item, &machine);
                }
                json_ok(json!({ "version": version::SOURCES, "items": items }))
            }
            Err(StoreError::Core(err)) => err_response(err),
            Err(other) => store_error(other),
        };
    }
    json_ok(json!({
        "version": version::SOURCES,
        "items": [{
            "id": SOURCE_CRON, "kind": "push", "name": "cron/push adapter",
            "enabled": true, "config_schema": {}, "config": {},
            "has_credential": false, "status": {},
        }],
    }))
}

async fn sources_create(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(local) = guard.local_db.as_ref() else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "integration registry requires a real database",
        ));
    };
    let data_dir = data_dir_of(&guard);
    let mut body = body;
    if let Err(error) = normalize_source_body(&guard, None, &mut body) {
        return err_response(error);
    }
    match store_sources::create(local, &body, &data_dir) {
        Ok(mut source) => {
            let machine = crate::integrations::load_machine(&data_dir);
            effective_has_credential(&mut source, &machine);
            mirror_project_config(&guard);
            json_ok(json!({ "version": version::SOURCES, "item": source }))
        }
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => store_error(other),
    }
}

async fn sources_update(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(local) = guard.local_db.as_ref() else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "integration registry requires a real database",
        ));
    };
    let data_dir = data_dir_of(&guard);
    let mut body = body;
    if let Err(error) = normalize_source_body(&guard, Some(&id), &mut body) {
        return err_response(error);
    }
    match store_sources::update(local, &id, &body, &data_dir) {
        Ok(mut source) => {
            let machine = crate::integrations::load_machine(&data_dir);
            effective_has_credential(&mut source, &machine);
            mirror_project_config(&guard);
            json_ok(json!({ "version": version::SOURCES, "item": source }))
        }
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => store_error(other),
    }
}

/// `DELETE /v1/sources/{id}`：删集成（注册表 + 游标 + 凭据文件），未知源 404。
async fn sources_delete(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(local) = guard.local_db.as_ref() else {
        return source_not_found(&id);
    };
    let data_dir = data_dir_of(&guard);
    match store_sources::delete(local, &id, &data_dir) {
        Ok(true) => {
            // 领域库里该源的映射软解绑：源删除后外部对象不再指向旧任务（孤儿/复活）。
            if let Some(db) = guard.db.as_ref()
                && let Err(error) = qs_store::reconcile::unlink_source(db, &id, &qs_core::now_ts())
            {
                eprintln!("qs-serve: unlink source {id}: {error}");
            }
            if let Err(error) = crate::integrations::remove_machine_source(&data_dir, &id) {
                eprintln!("qs-serve: clean machine source {id}: {error}");
            }
            mirror_project_config(&guard);
            json_ok(json!({ "version": version::SOURCES, "deleted": true, "id": id }))
        }
        Ok(false) => source_not_found(&id),
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => store_error(other),
    }
}

/// 未知源统一 404 形状（poll / delete 共用文案，契约 fixture 按这个断言）。
fn source_not_found(id: &str) -> Response {
    err_response(QsError::with_details(
        ErrorCode::NotFound,
        format!("source not found: {id}"),
        json!({ "source": id }),
    ))
}

async fn source_enable(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    source_toggle(state, id, true).await
}

async fn source_disable(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    source_toggle(state, id, false).await
}

async fn source_toggle(state: Shared, id: String, enabled: bool) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(local) = guard.local_db.as_ref() else {
        return err_response(QsError::with_details(
            ErrorCode::NotFound,
            format!("source not found: {id}"),
            json!({ "source": id }),
        ));
    };
    match store_sources::set_enabled(local, &id, enabled) {
        Ok(source) => {
            mirror_project_config(&guard);
            json_ok(json!({ "version": version::SOURCES, "item": source }))
        }
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => store_error(other),
    }
}

/// `GET /v1/settings`：serve 侧行为设置（当前只有自动拉取间隔，0 = 关闭）。
async fn settings_get(State(state): State<Shared>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    match guard.local_db.as_ref() {
        Some(local) => match store_settings::get(local) {
            Ok(settings) => json_ok(settings.to_json()),
            Err(StoreError::Core(err)) => err_response(err),
            Err(other) => store_error(other),
        },
        // 契约桩模式没有设备库：读接口返回默认值，写接口再显式拒绝。
        None => json_ok(store_settings::ServeSettings::default().to_json()),
    }
}

/// `PATCH /v1/settings`：部分更新；`poll_interval_seconds` 校验 0..=86400。
async fn settings_update(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(local) = guard.local_db.as_ref() else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "settings require a real database",
        ));
    };
    match store_settings::update(local, &body) {
        Ok(settings) => {
            mirror_project_config(&guard);
            json_ok(settings.to_json())
        }
        Err(StoreError::Core(err)) => err_response(err),
        Err(other) => store_error(other),
    }
}

/// 源/设置改动后把设备库现状回写项目配置（ADR-0020）；没启用项目配置时是 no-op。
///
/// 回写失败只记日志：配置文件是镜像，不能因此让界面上的改动失败。
fn mirror_project_config(state: &StubState) {
    let Some(local) = state.local_db.as_ref() else {
        return;
    };
    let data_dir = data_dir_of(state);
    if let Err(error) = crate::project_config::persist(
        local,
        &data_dir,
        state.config_path.as_deref(),
        &state.project_server,
    ) {
        eprintln!("qs-serve: 回写项目配置失败：{error}");
    }
}

pub(crate) fn data_dir_of(state: &StubState) -> PathBuf {
    if let Some(dir) = state.data_dir.as_ref() {
        return dir.clone();
    }
    crate::default_data_dir()
}

fn store_error(error: StoreError) -> Response {
    err_response(QsError::new(
        ErrorCode::InternalError,
        format!("storage error: {error}"),
    ))
}

/// 建/改源前归一（ADR-0023）：插件 id、schema、项目值/机器值拆分、按插件 schema 校验。
///
/// 局部更新（GUI 编辑表单只带 `name/config/credentials`，不带 `plugin_id`）从库里补插件与 schema；
/// 凭据按字段「留空不改」：校验用「已存文件 + 机器层 x-secret + 本次提交」合并后的有效值。
/// 新凭据写文件后由 `mirror_project_config` 回写机器层，运行时「文件打底 + 机器层覆盖」自然拿到新值。
fn normalize_source_body(
    state: &StubState,
    id: Option<&str>,
    body: &mut Value,
) -> Result<(), QsError> {
    let has_values = body.get("config").is_some()
        || body.get("credentials").is_some()
        || body.get("plugin_id").is_some()
        || body.get("kind").is_some();
    if !has_values {
        return Ok(());
    }
    let data_dir = data_dir_of(state);
    let catalog = ints::catalog(&data_dir);
    let Some(object) = body.as_object_mut() else {
        return Err(QsError::new(
            ErrorCode::InvalidArgument,
            "source body must be an object",
        ));
    };
    let source_id = id
        .map(str::to_owned)
        .or_else(|| object.get("id").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let current = if source_id.is_empty() {
        None
    } else {
        state
            .local_db
            .as_ref()
            .and_then(|local| store_sources::get(local, &source_id).ok().flatten())
    };
    let raw = object
        .get("plugin_id")
        .and_then(Value::as_str)
        .or_else(|| object.get("kind").and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            current.as_ref().and_then(|source| {
                source["plugin_id"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .or_else(|| source["kind"].as_str())
                    .map(str::to_owned)
            })
        })
        .unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(());
    }
    let Some(plugin) = catalog.get(&raw) else {
        // 纯接收源（push/cron）没有插件：保留配置快照，poll 时报「未安装」。
        object.insert("plugin_id".to_owned(), json!(raw));
        object.insert("kind".to_owned(), json!(raw));
        if object.get("config_schema").is_none_or(Value::is_null) {
            object.insert(
                "config_schema".to_owned(),
                json!({"type": "object", "properties": {}}),
            );
        }
        return Ok(());
    };
    let plugin_id = plugin.id().to_owned();
    let config = object
        .get("config")
        .cloned()
        .or_else(|| current.as_ref().map(|source| source["config"].clone()))
        .unwrap_or_else(|| json!({}));
    let provided = object.get("credentials").cloned();
    let (project, machine, provided_secret) = ints::split_config(
        Some(plugin.schema()),
        &config,
        provided.as_ref(),
        &plugin_id,
    );
    let provided_secret = provided_secret.unwrap_or_else(|| json!({}));
    let machine_before = ints::load_machine(&data_dir);
    let machine_values_before = ints::machine_values(&machine_before, &source_id);
    // 有效凭据 = 已存凭据文件 + 机器层 x-secret + 本次提交（新值覆盖旧值）。
    let mut effective = serde_json::Map::new();
    if !source_id.is_empty()
        && let Ok(Some(existing)) = store_sources::read_credential(&data_dir, &source_id)
        && let Some(existing) = existing.as_object()
    {
        effective.extend(existing.clone());
    }
    if let Some(properties) = plugin.schema()["properties"].as_object() {
        for (key, property) in properties {
            if property["x-secret"].as_bool().unwrap_or(false)
                && let Some(value) = machine_values_before.get(key).and_then(Value::as_str)
            {
                effective.insert(key.clone(), Value::String(value.to_owned()));
            }
        }
    }
    if let Some(secrets) = provided_secret.as_object() {
        effective.extend(secrets.clone());
    }
    let effective_credential = (!effective.is_empty()).then_some(Value::Object(effective));
    ints::validate_source(plugin, &project, effective_credential.as_ref())?;
    if !source_id.is_empty() && machine.as_object().is_some_and(|values| !values.is_empty()) {
        ints::update_machine_values(&data_dir, &source_id, &machine)?;
    }
    object.insert("plugin_id".to_owned(), json!(plugin_id));
    object.insert("kind".to_owned(), json!(plugin_id));
    object.insert("config_schema".to_owned(), plugin.schema().clone());
    object.insert("config".to_owned(), project);
    if provided_secret
        .as_object()
        .is_some_and(|values| !values.is_empty())
    {
        object.insert("credentials".to_owned(), provided_secret);
    } else {
        object.remove("credentials");
    }
    Ok(())
}

/// `GET /v1/machine/{id}`：本机层值（secret 打码但标记已保存），字段级别来自插件 schema。
async fn machine_get(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let (data_dir, source) = {
        let guard = match lock_state(&state) {
            Ok(guard) => guard,
            Err(resp) => return resp,
        };
        let source = guard
            .local_db
            .as_ref()
            .and_then(|local| store_sources::get(local, &id).ok().flatten());
        (data_dir_of(&guard), source)
    };
    let catalog = ints::catalog(&data_dir);
    let plugin = source
        .as_ref()
        .and_then(|source| ints::plugin_for(&catalog, source));
    let values = ints::machine_values(&ints::load_machine(&data_dir), &id);
    values_response(&id, &values, plugin.map(|plugin| plugin.schema()))
}

fn values_response(id: &str, values: &Value, schema: Option<&Value>) -> Response {
    let mut fields = Vec::new();
    if let Some(properties) = schema.and_then(|schema| schema["properties"].as_object()) {
        for (key, property) in properties {
            let level = if property["x-locator"].as_bool().unwrap_or(false) {
                "locator"
            } else if property["x-secret"].as_bool().unwrap_or(false) {
                "secret"
            } else {
                continue;
            };
            let saved = values.get(key).and_then(Value::as_str).is_some();
            fields.push(json!({
                "key": key,
                "level": level,
                "saved": saved,
                "value": if level == "secret" { Value::Null } else { values.get(key).cloned().unwrap_or(Value::Null) },
            }));
        }
    }
    json_ok(json!({
        "version": ints::MACHINE_VERSION,
        "source_id": id,
        "fields": fields,
        "values": values,
    }))
}

/// `PATCH /v1/machine/{id}`：合并本机值（`null` 删除），写前备份 `machine.json.bak`。
async fn machine_update(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let data_dir = {
        let guard = match lock_state(&state) {
            Ok(guard) => guard,
            Err(resp) => return resp,
        };
        data_dir_of(&guard)
    };
    let patch = body.get("values").cloned().unwrap_or(body);
    match ints::update_machine_values(&data_dir, &id, &patch) {
        Ok(values) => {
            // 机器层改动后刷新项目文件（若有）里的对应字段拆分，保持快照一致。
            let state_guard = match lock_state(&state) {
                Ok(guard) => guard,
                Err(resp) => return resp,
            };
            mirror_project_config(&state_guard);
            json_ok(json!({ "version": ints::MACHINE_VERSION, "source_id": id, "values": values }))
        }
        Err(error) => err_response(error),
    }
}

/// 测连：真库模式走插件（`qs.source_test.v1` 结构化结果）；桩模式保留 v1 形状。
async fn source_test(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let has_db = {
        let guard = match lock_state(&state) {
            Ok(guard) => guard,
            Err(resp) => return resp,
        };
        guard.db.is_some() && guard.local_db.is_some()
    };
    if !has_db {
        return stub_source_test(&id);
    }
    // 插件用 reqwest::blocking（自带 tokio runtime），必须在阻塞线程里跑。
    let blocking_state = state.clone();
    let blocking_id = id.clone();
    let joined =
        tokio::task::spawn_blocking(move || poller::test_source(&blocking_state, &blocking_id))
            .await;
    match joined {
        Ok(Ok(outcome)) => json_ok(outcome),
        Ok(Err(error)) => err_response(error.into_qs_error()),
        Err(err) => err_response(QsError::with_details(
            ErrorCode::InternalError,
            format!("test task failed: {err}"),
            json!({ "source": id }),
        )),
    }
}

/// 桩模式测连（契约 fixture 形状：`script:cron` 固定 ok/latency 3）。
fn stub_source_test(id: &str) -> Response {
    if id != SOURCE_CRON {
        return source_not_found(id);
    }
    json_ok(json!({
        "version": version::SOURCE_TEST,
        "ok": true,
        "latency_ms": 3,
        "error": null,
    }))
}

/// 手动轮询一个源：adapter 拉一页 → ingest 落库 → `qs.source_poll.v1` summary。
async fn source_poll(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let has_local = {
        let guard = match lock_state(&state) {
            Ok(guard) => guard,
            Err(resp) => return resp,
        };
        guard.local_db.is_some()
    };
    if !has_local {
        return err_response(QsError::with_details(
            ErrorCode::NotImplemented,
            "poll requires a real database",
            json!({ "source": id }),
        ));
    }
    // 同 test：阻塞传输层放到 spawn_blocking（不占 async worker，也不触发 runtime 析构 panic）。
    let blocking_state = state.clone();
    let blocking_id = id.clone();
    let joined =
        tokio::task::spawn_blocking(move || poller::poll_source(&blocking_state, &blocking_id))
            .await;
    match joined {
        Ok(Ok(summary)) => json_ok(summary),
        Ok(Err(error)) => err_response(error.into_qs_error()),
        Err(err) => err_response(QsError::with_details(
            ErrorCode::InternalError,
            format!("poll task failed: {err}"),
            json!({ "source": id }),
        )),
    }
}

// ---------- ⑥ 命令 ----------

// ---------- 触发链 v1（ADR-0015） ----------

/// 链式接口的数据源：真库优先，契约模式用种子链库。
fn chain_db(state: &StubState) -> Option<&qs_store::Db> {
    state.db.as_ref().or(state.chain_db.as_ref())
}

/// 查询参数 → 视图过滤参数（`filter.<field>` 形态，与 qs-store 查询层对齐）。
fn chain_query(view: &str, raw: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (key, value) in raw {
        let mapped = match (view, key.as_str()) {
            (_, "fields" | "format" | "limit") => Some(key.clone()),
            ("logs", "since") => Some("filter.at__gte".to_owned()),
            ("logs", "until") => Some("filter.at__lte".to_owned()),
            ("logs", "q") => Some("filter.message__like".to_owned()),
            ("logs", "level" | "category" | "trace_id" | "trigger_id" | "execution_id") => {
                Some(format!("filter.{key}"))
            }
            ("triggers", "enabled" | "dry_run" | "name") => Some(format!("filter.{key}")),
            ("dispatches", "task_id" | "trigger_id" | "status") => Some(format!("filter.{key}")),
            ("triage", "state" | "item_id" | "actor" | "reason") => Some(format!("filter.{key}")),
            _ => None,
        };
        if let Some(mapped) = mapped {
            let value = if key == "q" {
                format!("%{}%", value.trim_matches('%'))
            } else {
                value.clone()
            };
            out.insert(mapped, value);
        }
    }
    out
}

fn chain_list(guard: &StubState, view: &str, query: &HashMap<String, String>) -> Response {
    let Some(db) = chain_db(guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    real_view(db, view, &chain_query(view, query))
}

fn chain_apply(db: &qs_store::Db, body: &Value, ops: Vec<Value>) -> Response {
    // 链式写接口的 `body.id` 是实体 id，批次 id 只用显式 `mutation_id`（缺省生成）。
    let mutation_id = body["mutation_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| qs_core::new_id().to_string());
    let dry_run = body["dry_run"].as_bool().unwrap_or(false);
    match Mutations::new(db, DEVICE_ID).apply(&mutation_id, &ops, dry_run) {
        Ok(outcome) => json_ok(batch_json(&outcome)),
        Err(err) => err_response(err),
    }
}

fn copy_fields(target: &mut Map<String, Value>, body: &Value, keys: &[&str]) {
    for key in keys {
        if let Some(value) = body.get(*key) {
            target.insert((*key).to_owned(), value.clone());
        }
    }
}

async fn triggers_list(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match lock_state(&state) {
        Ok(guard) => chain_list(&guard, "triggers", &query),
        Err(resp) => resp,
    }
}

async fn trigger_create(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut op = Map::new();
    op.insert("op".to_owned(), json!("trigger.create"));
    copy_fields(
        &mut op,
        &body,
        &[
            "id",
            "name",
            "enabled",
            "dry_run",
            "when",
            "then",
            "cooldown_s",
            "max_per_batch",
        ],
    );
    chain_apply(db, &body, vec![Value::Object(op)])
}

async fn trigger_update(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut op = Map::new();
    op.insert("op".to_owned(), json!("trigger.update"));
    op.insert("id".to_owned(), json!(id));
    copy_fields(
        &mut op,
        &body,
        &[
            "name",
            "enabled",
            "dry_run",
            "when",
            "then",
            "cooldown_s",
            "max_per_batch",
        ],
    );
    chain_apply(db, &body, vec![Value::Object(op)])
}

async fn trigger_delete(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let body = json!({});
    chain_apply(db, &body, vec![json!({ "op": "trigger.delete", "id": id })])
}

async fn trigger_enable(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    trigger_toggle(state, id, true)
}

async fn trigger_disable(State(state): State<Shared>, Path(id): Path<String>) -> Response {
    trigger_toggle(state, id, false)
}

fn trigger_toggle(state: Shared, id: String, enabled: bool) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    chain_apply(
        db,
        &json!({}),
        vec![json!({ "op": "trigger.update", "id": id, "enabled": enabled })],
    )
}

async fn trigger_dry_run(
    State(state): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut candidates: Vec<Value> = body["items"].as_array().cloned().unwrap_or_default();
    if candidates.is_empty() {
        let ids: Vec<String> = body["item_ids"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        match store_chain::load_items(db, &ids) {
            Ok(items) => candidates = items,
            Err(err) => return err_response(err),
        }
    }
    match store_chain::dry_run(db, &id, &candidates, &time::now_ts()) {
        Ok(plan) => json_ok(plan),
        Err(err) => err_response(err),
    }
}

async fn triage_list(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match lock_state(&state) {
        Ok(guard) => chain_list(&guard, "triage", &query),
        Err(resp) => resp,
    }
}

async fn triage_record(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut op = Map::new();
    op.insert("op".to_owned(), json!("triage"));
    copy_fields(
        &mut op,
        &body,
        &[
            "id",
            "item_id",
            "state",
            "reason",
            "note",
            "actor",
            "task_id",
            "dispatch_id",
        ],
    );
    chain_apply(db, &body, vec![Value::Object(op)])
}

async fn logs_list(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match lock_state(&state) {
        Ok(guard) => chain_list(&guard, "logs", &query),
        Err(resp) => resp,
    }
}

async fn dispatches_list(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    match lock_state(&state) {
        Ok(guard) => chain_list(&guard, "dispatches", &query),
        Err(resp) => resp,
    }
}

async fn dispatch_create(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut op = Map::new();
    op.insert("op".to_owned(), json!("dispatch"));
    copy_fields(
        &mut op,
        &body,
        &[
            "id",
            "task_id",
            "trigger_id",
            "group_id",
            "runner",
            "repo",
            "brief",
            "auto_complete_task",
        ],
    );
    chain_apply(db, &body, vec![Value::Object(op)])
}

async fn hook_finish(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let guard = match lock_state(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let Some(db) = chain_db(&guard) else {
        return err_response(QsError::new(
            ErrorCode::NotImplemented,
            "chain store is not configured",
        ));
    };
    let mut op = Map::new();
    op.insert("op".to_owned(), json!("hook.finish"));
    copy_fields(
        &mut op,
        &body,
        &[
            "hook_event_id",
            "execution_id",
            "task_id",
            "status",
            "summary",
        ],
    );
    chain_apply(db, &body, vec![Value::Object(op)])
}

async fn commands_index() -> Response {
    json_ok(json!({
        "version": version::COMMANDS,
        "commands": command_registry(),
    }))
}

async fn command_exec(
    State(state): State<Shared>,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if !COMMAND_NAMES.contains(&name.as_str()) {
        return err_response(QsError::with_details(
            ErrorCode::CommandNotFound,
            format!("unknown command: {name}"),
            json!({ "command": name }),
        ));
    }
    let args = body["args"].clone();
    if let Ok(guard) = lock_state(&state)
        && guard.db.is_some()
    {
        return command_real(&guard, &name, &args);
    }
    match name.as_str() {
        "task.add" => command_task_add(&state, &args),
        "task.reorder" => command_task_reorder(&state, &args),
        "task.done" => command_task_done(&state, &args),
        "task.list" => command_task_list(&state, &args),
        other => err_response(QsError::with_details(
            ErrorCode::NotImplemented,
            format!("command not implemented: {other}"),
            json!({ "command": other }),
        )),
    }
}

fn command_task_add(state: &Shared, args: &Value) -> Response {
    let Some(title) = args["title"].as_str() else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "missing required arg: title",
            json!({ "command": "task.add", "field": "title" }),
        ));
    };
    let Ok(guard) = lock_state(state) else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "stub state poisoned",
        ));
    };
    let mut fields = Map::new();
    fields.insert("title".into(), diff(None, json!(title)));
    fields.insert("status".into(), diff(None, json!("todo")));
    for key in [
        "group_id",
        "priority",
        "source_id",
        "external_id",
        "url",
        "description",
    ] {
        if let Some(value) = args[key].as_str() {
            fields.insert(key.into(), diff(None, json!(value)));
        }
    }
    if let Ok(Some(tags)) = optional_tags("task.add", args) {
        fields.insert("tags".into(), diff(None, tags));
    }
    let id = qs_core::new_id();
    let mutation_id = qs_core::new_id();
    json_ok(json!({
        "version": version::BATCH,
        "mutation_id": mutation_id,
        "changes": [change(Some(guard.seq + 1), "task", &id.to_string(), "task.create", fields)],
        "undo_hint": {"mutation_id": mutation_id, "kind": "undo", "undoable_until": time::now_ts()},
    }))
}

fn command_task_reorder(state: &Shared, args: &Value) -> Response {
    let Some(items) = args["ids"].as_array() else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "missing required arg: ids",
            json!({ "command": "task.reorder", "field": "ids" }),
        ));
    };
    if items.is_empty() {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "ids must be a non-empty array of task ids",
            json!({ "command": "task.reorder", "field": "ids" }),
        ));
    }
    let Some(ids) = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "ids must be an array of task id strings",
            json!({ "command": "task.reorder", "field": "ids" }),
        ));
    };
    let Ok(guard) = lock_state(state) else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "stub state poisoned",
        ));
    };
    // 全量校验：任一 id 不存在都整批失败。
    for id in &ids {
        if !guard.tasks.contains_key(id) {
            return err_response(QsError::with_details(
                ErrorCode::NotFound,
                "task not found",
                json!({ "entity": "task", "entity_id": id, "op": "task.reorder" }),
            ));
        }
    }
    let mutation_id = qs_core::new_id();
    let mut changes = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let was = guard
            .tasks
            .get(id)
            .map(|row| row["sort"].as_i64())
            .unwrap_or(None);
        let mut fields = Map::new();
        fields.insert(
            "sort".to_owned(),
            json!({ "was": was, "now": index as i64 }),
        );
        changes.push(change(
            Some(guard.seq + index as u64 + 1),
            "task",
            id,
            "task.reorder",
            fields,
        ));
    }
    json_ok(json!({
        "version": version::BATCH,
        "mutation_id": mutation_id,
        "changes": changes,
        "undo_hint": {"mutation_id": mutation_id, "kind": "undo", "undoable_until": time::now_ts()},
    }))
}

fn command_task_done(state: &Shared, args: &Value) -> Response {
    let Some(id) = args["id"].as_str() else {
        return err_response(QsError::with_details(
            ErrorCode::InvalidArgument,
            "missing required arg: id",
            json!({ "command": "task.done", "field": "id" }),
        ));
    };
    let Ok(guard) = lock_state(state) else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "stub state poisoned",
        ));
    };
    let Some(row) = guard.tasks.get(id) else {
        return err_response(QsError::with_details(
            ErrorCode::NotFound,
            "task not found",
            json!({ "id": id }),
        ));
    };
    let was = row["status"].clone();
    let mutation_id = qs_core::new_id();
    let mut fields = Map::new();
    fields.insert("status".into(), diff(Some(was), json!("done")));
    fields.insert("completed_at".into(), diff(None, json!(time::now_ts())));
    let source = args["done_source"].as_str().unwrap_or("user");
    fields.insert("done_source".into(), diff(None, json!(source)));
    json_ok(json!({
        "version": version::BATCH,
        "mutation_id": mutation_id,
        "changes": [change(Some(guard.seq + 1), "task", id, "task.complete", fields)],
        "undo_hint": {"mutation_id": mutation_id, "kind": "undo", "undoable_until": time::now_ts()},
    }))
}

fn command_task_list(state: &Shared, args: &Value) -> Response {
    let Ok(guard) = lock_state(state) else {
        return err_response(QsError::new(
            ErrorCode::InternalError,
            "stub state poisoned",
        ));
    };
    let mut query = HashMap::new();
    if let Some(obj) = args.as_object() {
        for (key, value) in obj {
            if let Some(value) = value.as_str() {
                query.insert(key.clone(), value.to_owned());
            }
        }
    }
    if let Some(limit) = args["limit"].as_u64() {
        query.insert("limit".to_owned(), limit.to_string());
    }
    build_tasks_view(&guard, "tasks", &query)
}
