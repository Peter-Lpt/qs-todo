//! 真库视图查询：把 `/v1/views` 从内存桩换成 qs.db 查询。
//!
//! 视图注册表在 `qs_core::views`（qs-store 不依赖 qs-api 的转发层）。
//! 本模块只负责「规格 + 参数 → 行集合 + 统计」，渲染与响应包由 qs-api/qs-serve 负责。

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use qs_core::error::{ErrorCode, QsError};
use qs_core::time::{format_ts, parse_ts};
use qs_core::views::{INBOX_HISTORY_DEFAULT_FIELDS, ViewSpec, is_entity_view, project, view};

use crate::{Db, Result, StoreError};

/// 默认每页条数（契约默认 50，上限 200）。
pub const DEFAULT_LIMIT: u32 = 50;
/// 单页上限（超出截断，不报错）。
pub const MAX_LIMIT: u32 = 200;

/// 真实视图查询结果（供响应包/渲染器使用）。
#[derive(Debug, Clone)]
pub struct ViewResult {
    /// 响应里的 `view`（单实体内是 `task/{id}` 字面量）。
    pub view: String,
    /// 快照时间。
    pub as_of: String,
    /// 查询时点最大 changes.seq。
    pub rev: u64,
    /// 选中的字段顺序（与投影/渲染一致）。
    pub fields: Vec<&'static str>,
    /// 投影后的行。
    pub items: Vec<Map<String, Value>>,
    /// 过滤后总数（不受 limit 影响）。
    pub total: u64,
    /// 视图声明的统计（无统计的视图为空对象）。
    pub stats: Value,
}

/// 过滤操作符（`filter.<field>__<op>` 后缀）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterOp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Like,
}

#[derive(Debug, Clone)]
struct Filter {
    field: String,
    op: FilterOp,
    values: Vec<String>,
}

/// 任务列表排序（task-11）：默认沿用各视图的现状排序，避免客户端行为突变。
///
/// - `order=manual`：按 `sort, created_at, id`（GUI 拖拽后的手动顺序）。
/// - `order=updated`：`tasks` 为 `updated_at DESC`；`today` 沿用现状的到期时间排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewOrder {
    Default,
    Manual,
    Updated,
}

/// 解析并执行视图查询。
pub fn run(db: &Db, view_name: &str, params: &HashMap<String, String>) -> Result<ViewResult> {
    // 日报视图是聚合行（一天一行），不经过 tasks 行投影。
    if view_name == "summary-stats" {
        return summary_run(db, params);
    }
    let (spec, entity_id) = resolve_spec(view_name)?;
    let history = parse_history(spec, params)?;
    let fields = select_fields(spec, params, history)?;
    let filters = parse_filters(spec, params)?;
    let order = parse_order(spec, params)?;
    let limit = parse_limit(params);
    let entities = entity_rows(
        db,
        spec,
        &fields,
        &filters,
        entity_id.as_deref(),
        order,
        history,
    )?;
    if let Some(id) = entity_id.as_deref()
        && entities.is_empty()
    {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::NotFound,
            "task not found",
            json!({ "id": id }),
        )));
    }
    let stats = compute_stats(db, spec, &filters, entity_id.as_deref(), history)?;
    let total = count_rows(db, spec, &filters, entity_id.as_deref(), history)?;
    let rev = max_rev(db)?;
    let items: Vec<Map<String, Value>> = entities
        .into_iter()
        .take(limit as usize)
        .map(|row| project(&row, &fields))
        .collect();
    Ok(ViewResult {
        view: view_name.to_owned(),
        as_of: qs_core::now_ts(),
        rev,
        fields,
        items,
        total,
        stats,
    })
}

/// 日报窗口上限（天）。
const SUMMARY_MAX_DAYS: u32 = 90;
/// 日报默认窗口（天）。
const SUMMARY_DEFAULT_DAYS: u32 = 7;

/// `summary-stats`：按日期聚合 task 变更（created/done/reopened/deleted），默认 UTC 日界，
/// 窗口默认最近 7 天；`stats` 额外给当前未完成/逾期数。日报 md 渲染复用本结果。
fn summary_run(db: &Db, params: &HashMap<String, String>) -> Result<ViewResult> {
    let spec = view("summary-stats").expect("summary view registered");
    let fields = select_fields(spec, params, false)?;
    let days = match params.get("days") {
        Some(raw) => raw.parse::<u32>().map_err(|_| {
            StoreError::Core(QsError::with_details(
                ErrorCode::InvalidArgument,
                "days must be an integer",
                json!({ "field": "days" }),
            ))
        })?,
        None => SUMMARY_DEFAULT_DAYS,
    };
    if days == 0 || days > SUMMARY_MAX_DAYS {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("days must be in 1..={SUMMARY_MAX_DAYS}"),
            json!({ "field": "days" }),
        )));
    }

    // 本地日界（ADR-0028）：`tz_offset_minutes` 把分组日期平移到用户时区；
    // 缺省 0 == 旧的 UTC 口径，老客户端行为不变。
    let tz_minutes: i32 = match params.get("tz_offset_minutes") {
        Some(raw) => raw.parse::<i32>().map_err(|_| {
            StoreError::Core(QsError::with_details(
                ErrorCode::InvalidArgument,
                "tz_offset_minutes must be an integer",
                json!({ "field": "tz_offset_minutes" }),
            ))
        })?,
        None => 0,
    };
    if !(-1440..=1440).contains(&tz_minutes) {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            "tz_offset_minutes must be in -1440..=1440",
            json!({ "field": "tz_offset_minutes" }),
        )));
    }
    let offset = time::UtcOffset::from_whole_seconds(tz_minutes * 60).map_err(|_| {
        StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            "tz_offset_minutes is not a valid UTC offset",
            json!({ "field": "tz_offset_minutes" }),
        ))
    })?;

    // date 过滤（gte/lte/eq）在窗口内再裁一次；非法过滤字段仍报 invalid_filter。
    let mut date_from: Option<String> = None;
    let mut date_to: Option<String> = None;
    for (key, value) in params {
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        let (field, op) = match rest.split_once("__") {
            Some((field, "gte")) => (field, "gte"),
            Some((field, "lte")) => (field, "lte"),
            Some((field, "eq")) => (field, "eq"),
            Some((field, _)) => {
                return Err(StoreError::Core(QsError::with_details(
                    ErrorCode::InvalidFilter,
                    format!("unsupported filter operator for date: {field}"),
                    json!({ "field": field }),
                )));
            }
            None => (rest, "eq"),
        };
        if field != "date" {
            return Err(StoreError::Core(QsError::with_details(
                ErrorCode::InvalidFilter,
                format!("filter field not allowed for view summary-stats: {field}"),
                json!({ "field": field, "view": "summary-stats" }),
            )));
        }
        match op {
            "gte" | "eq" => date_from = Some(value.clone()),
            "lte" => date_to = Some(value.clone()),
            _ => unreachable!("operators normalized above"),
        }
    }

    let today = qs_core::now().to_offset(offset).date();
    let start = today
        .checked_sub(time::Duration::days(i64::from(days) - 1))
        .expect("date in range");
    // 窗口按「本地零点」换回 UTC；SQL 用同一偏移把 `at` 平移到本地日再取日期。
    let window_start = format_ts(
        (start - time::Duration::days(1))
            .midnight()
            .assume_offset(offset),
    );
    let window_end = format_ts(
        (today + time::Duration::days(2))
            .midnight()
            .assume_offset(offset),
    );
    let sql_offset = format!("{tz_minutes:+} minutes");

    let mut counts: HashMap<String, (i64, i64, i64, i64)> = HashMap::new();
    let mut stmt = db.conn().prepare(
        "SELECT substr(datetime(at, ?3), 1, 10) AS day,
                COALESCE(SUM(op = 'task.create'), 0),
                COALESCE(SUM(op = 'task.complete'), 0),
                COALESCE(SUM(op = 'task.reopen'), 0),
                COALESCE(SUM(op = 'task.delete'), 0)
         FROM changes
         WHERE entity = 'task' AND at >= ?1 AND at < ?2
         GROUP BY day",
    )?;
    let rows = stmt.query_map([&window_start, &window_end, &sql_offset], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?),
        ))
    })?;
    for row in rows {
        let (day, values) = row?;
        counts.insert(day, values);
    }

    // 补齐窗口内每一天（日报表格逐日可读，不因无变更而缺行），按日期倒序。
    let mut items: Vec<Map<String, Value>> = Vec::new();
    for offset in 0..days {
        let day = today - time::Duration::days(i64::from(offset));
        let key = day.to_string();
        if let Some(from) = date_from.as_ref()
            && key.as_str() < from.as_str()
        {
            continue;
        }
        if let Some(to) = date_to.as_ref()
            && key.as_str() > to.as_str()
        {
            continue;
        }
        let (created, done, reopened, deleted) = counts.get(&key).copied().unwrap_or((0, 0, 0, 0));
        items.push(project(
            &Map::from_iter([
                ("date".to_owned(), Value::String(key)),
                ("created".to_owned(), json!(created)),
                ("done".to_owned(), json!(done)),
                ("reopened".to_owned(), json!(reopened)),
                ("deleted".to_owned(), json!(deleted)),
            ]),
            &fields,
        ));
    }

    let total = items.len() as u64;
    let limit = parse_limit(params);
    items.truncate(limit as usize);

    let totals = |field: &str| -> i64 {
        items
            .iter()
            .filter_map(|row| row.get(field).and_then(Value::as_i64))
            .sum()
    };
    let todo: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM tasks WHERE status != 'done' AND deleted_at IS NULL",
        [],
        |row| row.get(0),
    )?;
    let overdue: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM tasks
         WHERE status != 'done' AND deleted_at IS NULL AND due_at IS NOT NULL AND due_at < ?1",
        [qs_core::now_ts()],
        |row| row.get(0),
    )?;
    let stats = json!({
        "created": totals("created"),
        "done": totals("done"),
        "reopened": totals("reopened"),
        "deleted": totals("deleted"),
        "todo": todo,
        "overdue": overdue,
    });

    Ok(ViewResult {
        view: "summary-stats".to_owned(),
        as_of: qs_core::now_ts(),
        rev: max_rev(db)?,
        fields,
        items,
        total,
        stats,
    })
}

/// 注册表解析：普通视图按名查；`task/{id}` 走单实体规格。
fn resolve_spec(name: &str) -> Result<(&'static ViewSpec, Option<String>)> {
    if is_entity_view(name) {
        let spec = view("task/{id}").expect("entity view registered");
        let id = name.trim_start_matches("task/").to_owned();
        return Ok((spec, Some(id)));
    }
    let spec = view(name).ok_or_else(|| {
        StoreError::Core(QsError::with_details(
            ErrorCode::ViewNotFound,
            format!("unknown view: {name}"),
            json!({ "view": name }),
        ))
    })?;
    Ok((spec, None))
}

/// `history=1`（或 true）开启 inbox 历史模式：返回全部未删除消息（待分诊 + 已分诊）
/// 及每条最新一条未删除分诊记录；缺省 / 空值 / 0 / false 保持默认 inbox（仅待分诊）。
/// 非法取值或用于非 inbox 视图返回 `invalid_argument`。
pub fn parse_history(spec: &ViewSpec, params: &HashMap<String, String>) -> Result<bool> {
    let Some(raw) = params.get("history") else {
        return Ok(false);
    };
    let enabled = match raw.trim() {
        "1" | "true" => true,
        "0" | "false" | "" => false,
        other => {
            return Err(StoreError::Core(QsError::with_details(
                ErrorCode::InvalidArgument,
                "history must be 0 or 1",
                json!({ "field": "history", "value": other }),
            )));
        }
    };
    if enabled && spec.name != "inbox" {
        return Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("history is not supported for view {}", spec.name),
            json!({ "field": "history", "view": spec.name }),
        )));
    }
    Ok(enabled)
}

/// 缺省字段集：inbox 历史模式用扩展集（追加分诊结果/处理时间），其余沿用注册表默认。
fn default_fields(spec: &ViewSpec, history: bool) -> Vec<&'static str> {
    if spec.name == "inbox" && history {
        INBOX_HISTORY_DEFAULT_FIELDS.to_vec()
    } else {
        spec.default_fields.to_vec()
    }
}

/// `fields=` 选择并校验白名单（空/缺省 = 默认字段集；历史模式缺省 = 历史扩展集）。
fn select_fields(
    spec: &ViewSpec,
    params: &HashMap<String, String>,
    history: bool,
) -> Result<Vec<&'static str>> {
    let Some(raw) = params.get("fields") else {
        return Ok(default_fields(spec, history));
    };
    let mut out: Vec<&'static str> = Vec::new();
    for item in raw.split(',') {
        let field = item.trim();
        if field.is_empty() {
            continue;
        }
        match spec.fields.iter().find(|f| **f == field) {
            Some(&known) => out.push(known),
            None => {
                return Err(StoreError::Core(QsError::with_details(
                    ErrorCode::InvalidField,
                    format!("field not in view whitelist: {field}"),
                    json!({ "field": field, "view": spec.name }),
                )));
            }
        }
    }
    if out.is_empty() {
        return Ok(default_fields(spec, history));
    }
    Ok(out)
}

fn parse_limit(params: &HashMap<String, String>) -> u32 {
    params
        .get("limit")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT)
}

/// 解析 `filter.<field>[__op]=<value>`；字段白名单之外一律 `invalid_filter`。
fn parse_filters(spec: &ViewSpec, params: &HashMap<String, String>) -> Result<Vec<Filter>> {
    let mut filters = Vec::new();
    for (key, raw) in params {
        let Some(rest) = key.strip_prefix("filter.") else {
            continue;
        };
        let (field, op) = match rest.split_once("__") {
            Some((field, suffix)) => (field, parse_op(suffix, spec, field)?),
            None => (rest, FilterOp::Eq),
        };
        if !spec.filters.contains(&field) {
            return Err(StoreError::Core(QsError::with_details(
                ErrorCode::InvalidFilter,
                format!("filter field not allowed for view {}: {field}", spec.name),
                json!({ "field": field, "view": spec.name }),
            )));
        }
        // tags 是 JSON 数组：只支持「包含 / 不包含某标签」，其余操作符没有意义。
        if field == "tags" && !matches!(op, FilterOp::Eq | FilterOp::Ne) {
            return Err(StoreError::Core(QsError::with_details(
                ErrorCode::InvalidFilter,
                "tags filter supports only eq/ne",
                json!({ "field": field, "view": spec.name }),
            )));
        }
        let values = raw
            .split(',')
            .map(|v| normalize_filter_value(field, v.trim()))
            .collect::<std::result::Result<Vec<_>, StoreError>>()?;
        filters.push(Filter {
            field: field.to_owned(),
            op,
            values,
        });
    }
    Ok(filters)
}

fn parse_op(suffix: &str, spec: &ViewSpec, field: &str) -> Result<FilterOp> {
    match suffix {
        "eq" => Ok(FilterOp::Eq),
        "ne" => Ok(FilterOp::Ne),
        "gt" => Ok(FilterOp::Gt),
        "gte" => Ok(FilterOp::Gte),
        "lt" => Ok(FilterOp::Lt),
        "lte" => Ok(FilterOp::Lte),
        "like" => Ok(FilterOp::Like),
        other => Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidFilter,
            format!("unknown filter operator on {field}: {other}"),
            json!({ "field": field, "operator": other, "view": spec.name }),
        ))),
    }
}

/// 时间字段的过滤值归一为契约时间串（UTC 毫秒），其余原样。
fn normalize_filter_value(field: &str, raw: &str) -> Result<String> {
    if !is_time_field(field) || raw.is_empty() {
        return Ok(raw.to_owned());
    }
    match parse_ts(raw) {
        Ok(ts) => Ok(format_ts(ts)),
        Err(_) => Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidFilter,
            format!("invalid time filter value: {raw}"),
            json!({ "field": field, "value": raw }),
        ))),
    }
}

/// 布尔列过滤值归一：`true/false` → `1/0`（SQLite 存整型）。
fn normalize_filter_scalar(field: &str, raw: &str) -> String {
    if matches!(
        field,
        "enabled" | "dry_run" | "auto_complete_task" | "unread"
    ) {
        return match raw {
            "true" => "1".to_owned(),
            "false" => "0".to_owned(),
            _ => raw.to_owned(),
        };
    }
    raw.to_owned()
}

fn is_time_field(field: &str) -> bool {
    matches!(
        field,
        "due_at"
            | "received_at"
            | "source_updated_at"
            | "started_at"
            | "ended_at"
            | "updated_at"
            | "at"
            | "last_fired_at"
    )
}

/// inbox 历史模式的 FROM：LEFT JOIN 每条消息最新一条未删除分诊记录（无则 tr.* 为 NULL）。
const INBOX_HISTORY_TABLE: &str = "items i LEFT JOIN triage tr ON tr.id = (\
    SELECT r.id FROM triage r WHERE r.item_id = i.id AND r.deleted_at IS NULL \
    ORDER BY r.created_at DESC, r.id DESC LIMIT 1)";

fn entity_table(spec: &ViewSpec, history: bool) -> &'static str {
    match spec.name {
        "inbox" if history => INBOX_HISTORY_TABLE,
        "inbox" => "items i",
        "executions" => "executions e",
        "sources" => "sources s",
        "triggers" => "triggers g",
        "logs" => "logs l",
        "dispatches" => "dispatches d",
        "triage" => "triage r",
        _ => "tasks t",
    }
}

fn entity_alias(spec: &ViewSpec) -> &'static str {
    match spec.name {
        "inbox" => "i",
        "executions" => "e",
        "sources" => "s",
        "triggers" => "g",
        "logs" => "l",
        "dispatches" => "d",
        "triage" => "r",
        _ => "t",
    }
}

fn entity_column(spec: &ViewSpec) -> &'static str {
    match spec.name {
        "inbox" => "i.id",
        "executions" => "e.id",
        "sources" => "s.id",
        "triggers" => "g.id",
        "logs" => "l.id",
        "dispatches" => "d.id",
        "triage" => "r.id",
        _ => "t.id",
    }
}

/// 执行行查询（含软删过滤、today 作用域、排序）。
fn entity_rows(
    db: &Db,
    spec: &ViewSpec,
    fields: &[&'static str],
    filters: &[Filter],
    entity_id: Option<&str>,
    order: ViewOrder,
    history: bool,
) -> Result<Vec<Map<String, Value>>> {
    let (where_sql, params) = build_where(spec, filters, entity_id, history);
    let select = fields
        .iter()
        .map(|f| column_expr(spec, f, history))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {select} FROM {} WHERE {where_sql} ORDER BY {}",
        entity_table(spec, history),
        order_by(spec, order, history)
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(row_to_map(row, spec, fields)?);
    }
    Ok(out)
}

fn count_rows(
    db: &Db,
    spec: &ViewSpec,
    filters: &[Filter],
    entity_id: Option<&str>,
    history: bool,
) -> Result<u64> {
    let (where_sql, params) = build_where(spec, filters, entity_id, history);
    let sql = format!(
        "SELECT COUNT(*) FROM {} WHERE {where_sql}",
        entity_table(spec, history)
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let total: i64 = stmt.query_row(rusqlite::params_from_iter(params), |row| row.get(0))?;
    Ok(total.max(0) as u64)
}

fn max_rev(db: &Db) -> Result<u64> {
    let rev: i64 = db
        .conn()
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |row| {
            row.get(0)
        })?;
    Ok(rev.max(0) as u64)
}

fn parse_order(spec: &ViewSpec, params: &HashMap<String, String>) -> Result<ViewOrder> {
    let Some(raw) = params.get("order") else {
        return Ok(ViewOrder::Default);
    };
    let value = raw.trim();
    let task_list = matches!(spec.name, "today" | "tasks");
    match value {
        "manual" if task_list => Ok(ViewOrder::Manual),
        "updated" if task_list => Ok(ViewOrder::Updated),
        "manual" | "updated" => Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            format!("order is not supported for view {}", spec.name),
            json!({ "field": "order", "view": spec.name, "value": value }),
        ))),
        other => Err(StoreError::Core(QsError::with_details(
            ErrorCode::InvalidArgument,
            "order must be manual or updated",
            json!({ "field": "order", "value": other }),
        ))),
    }
}

fn order_by(spec: &ViewSpec, order: ViewOrder, history: bool) -> &'static str {
    if order == ViewOrder::Manual {
        // 手动顺序：拖拽命令把 sort 写成 0,1,2…；created_at/id 兜底保证稳定。
        return "t.sort, t.created_at, t.id";
    }
    match spec.name {
        "today" => "t.due_at IS NULL, t.due_at, t.updated_at, t.id",
        "tasks" => "t.updated_at DESC, t.id",
        "task/{id}" => "t.id",
        // 历史模式：已分诊按处理时间、未分诊按收到时间统一倒序；id 兜底保证稳定。
        "inbox" if history => "COALESCE(tr.created_at, i.received_at) DESC, i.id",
        "inbox" => "i.received_at DESC, i.id",
        "executions" => "e.started_at DESC, e.id",
        "triggers" => "g.updated_at DESC, g.id",
        "logs" => "l.created_at DESC, l.id",
        "dispatches" => "d.created_at DESC, d.id",
        "triage" => "r.created_at DESC, r.id",
        "trash" => "t.deleted_at DESC, t.id",
        _ => "s.updated_at DESC, s.id",
    }
}

/// SELECT 列表映射：字段 → SQL 表达式（`executing` 由执行中派生）。
fn column_expr(spec: &ViewSpec, field: &str, history: bool) -> String {
    if field == "executing" {
        return "(SELECT 1 FROM executions ex WHERE ex.task_id = t.id AND ex.status = 'running' \
                AND ex.deleted_at IS NULL LIMIT 1)"
            .to_owned();
    }
    let alias = entity_alias(spec);
    match (spec.name, field) {
        // `when`/`then` 是 SQL 关键字，库里存为 `_json` 后缀；`at` 统一落在 created_at。
        ("triggers", "when") => format!("{alias}.when_json"),
        ("triggers", "then") => format!("{alias}.then_json"),
        ("logs" | "triage", "at") => format!("{alias}.created_at"),
        // inbox 的 source 是注册表 id（列名 source_id），展示层仍叫 source。
        ("inbox", "source") => format!("{alias}.source_id"),
        // 历史模式：`triaged` 由是否有最新未删除分诊行派生；其余取 JOIN 的 triage 列。
        ("inbox", "triaged") => {
            if history {
                "CASE WHEN tr.id IS NULL THEN 0 ELSE 1 END".to_owned()
            } else {
                "0".to_owned()
            }
        }
        ("inbox", "triage_id") => inbox_triage_expr("tr.id", history),
        ("inbox", "triage_state") => inbox_triage_expr("tr.state", history),
        ("inbox", "triage_task_id") => inbox_triage_expr("tr.task_id", history),
        ("inbox", "triage_dispatch_id") => inbox_triage_expr("tr.dispatch_id", history),
        ("inbox", "triage_reason") => inbox_triage_expr("tr.reason", history),
        ("inbox", "triage_note") => inbox_triage_expr("tr.note", history),
        ("inbox", "triage_actor") => inbox_triage_expr("tr.actor", history),
        ("inbox", "triage_at") => inbox_triage_expr("tr.created_at", history),
        _ => format!("{alias}.{field}"),
    }
}

/// 分诊列只在历史模式有 JOIN；默认 inbox 请求这些字段时返回 NULL（容错，不报错）。
fn inbox_triage_expr(expr: &str, history: bool) -> String {
    if history {
        expr.to_owned()
    } else {
        "NULL".to_owned()
    }
}

fn row_to_map(
    row: &rusqlite::Row<'_>,
    spec: &ViewSpec,
    fields: &[&'static str],
) -> Result<Map<String, Value>> {
    let mut map = Map::new();
    for (idx, field) in fields.iter().enumerate() {
        let value: SqlValue = row.get(idx)?;
        let json = match (*field, value) {
            ("executing", SqlValue::Integer(v)) => json!(v != 0),
            ("enabled" | "dry_run" | "auto_complete_task" | "triaged", SqlValue::Integer(v)) => {
                json!(v != 0)
            }
            ("executing", SqlValue::Null) => json!(false),
            // tags 契约里始终是数组（tasks.tags NOT NULL；items.tags 可空，这里补 []）。
            ("tags", SqlValue::Null) => json!([]),
            (_, SqlValue::Null) => Value::Null,
            (_, SqlValue::Integer(v)) => json!(v),
            (_, SqlValue::Real(v)) => json!(v),
            (_, SqlValue::Text(s)) => match (*field, spec.name) {
                ("detail", "logs") => serde_json::from_str(&s).unwrap_or(json!(s)),
                ("when" | "then", "triggers") => serde_json::from_str(&s).unwrap_or(json!(s)),
                // tags 落库是 JSON 数组文本；空/非法容错为 []（契约里 tags 始终是数组）。
                ("tags", _) => serde_json::from_str(&s)
                    .ok()
                    .filter(Value::is_array)
                    .unwrap_or_else(|| json!([])),
                // ext 落库是 JSON 对象文本（列 NOT NULL）；空/非法/非对象容错为 {}。
                ("ext", _) => serde_json::from_str(&s)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({})),
                _ => json!(s),
            },
            (_, SqlValue::Blob(_)) => Value::Null,
        };
        map.insert((*field).to_owned(), json);
    }
    Ok(map)
}

/// 视图声明的统计：todo/done/overdue（任务）与 running/lost（执行）。
fn compute_stats(
    db: &Db,
    spec: &ViewSpec,
    filters: &[Filter],
    entity_id: Option<&str>,
    history: bool,
) -> Result<Value> {
    if spec.stats.is_empty() {
        return Ok(json!({}));
    }
    // inbox 的计数只在历史模式提供；默认 inbox 保持原 `{}`（待分诊数看 page.total）。
    if spec.name == "inbox" && !history {
        return Ok(json!({}));
    }
    let (where_sql, params) = build_where(spec, filters, entity_id, history);
    let mut out = Map::new();
    let alias = entity_alias(spec);
    for stat in spec.stats {
        // 绑定顺序 = 占位符在 SQL 文本里的顺序：SELECT 表达式在前，WHERE 在后。
        let mut bound: Vec<SqlValue> = Vec::new();
        let expr = match *stat {
            "todo" => format!("SUM(CASE WHEN {alias}.status = 'todo' THEN 1 ELSE 0 END)"),
            "done" => format!("SUM(CASE WHEN {alias}.status = 'done' THEN 1 ELSE 0 END)"),
            "overdue" => {
                bound.push(SqlValue::Text(qs_core::now_ts()));
                format!(
                    "SUM(CASE WHEN {alias}.status = 'todo' AND {alias}.due_at IS NOT NULL \
                     AND {alias}.due_at < ? THEN 1 ELSE 0 END)"
                )
            }
            "running" => format!("SUM(CASE WHEN {alias}.status = 'running' THEN 1 ELSE 0 END)"),
            "lost" => format!("SUM(CASE WHEN {alias}.status = 'lost' THEN 1 ELSE 0 END)"),
            "triaged" if spec.name == "inbox" => {
                "SUM(CASE WHEN tr.id IS NOT NULL THEN 1 ELSE 0 END)".to_owned()
            }
            "untriaged" if spec.name == "inbox" => {
                "SUM(CASE WHEN tr.id IS NULL THEN 1 ELSE 0 END)".to_owned()
            }
            _ => "0".to_owned(),
        };
        let sql = format!(
            "SELECT COALESCE({expr}, 0) FROM {} WHERE {where_sql}",
            entity_table(spec, history)
        );
        bound.extend(params.iter().cloned());
        let mut stmt = db.conn().prepare(&sql)?;
        let count: i64 = stmt.query_row(rusqlite::params_from_iter(bound), |row| row.get(0))?;
        out.insert((*stat).to_owned(), json!(count.max(0)));
    }
    Ok(Value::Object(out))
}

/// WHERE 子句 + 绑定参数（顺序严格对应占位符）。
fn build_where(
    spec: &ViewSpec,
    filters: &[Filter],
    entity_id: Option<&str>,
    history: bool,
) -> (String, Vec<SqlValue>) {
    let mut clauses = vec![match spec.name {
        // 历史模式：全部未删除消息（待分诊 + 已分诊），分诊结果由 LEFT JOIN 带出。
        "inbox" if history => "i.deleted_at IS NULL".to_owned(),
        // 待分诊 = 未分诊：用 triage 行判断而不是 items.status（后者被适配器写成 open/opened/active）。
        "inbox" => "i.deleted_at IS NULL AND NOT EXISTS (SELECT 1 FROM triage r WHERE r.item_id = i.id AND r.deleted_at IS NULL)".to_owned(),
        "executions" => "e.deleted_at IS NULL".to_owned(),
        "sources" => "1 = 1".to_owned(),
        "triggers" => "g.deleted_at IS NULL".to_owned(),
        "logs" => "l.deleted_at IS NULL".to_owned(),
        "dispatches" => "d.deleted_at IS NULL".to_owned(),
        "triage" => "r.deleted_at IS NULL".to_owned(),
        // 回收站：反过来只看软删掉的行（保留 30 天，见 ADR-0018）。
        "trash" => "t.deleted_at IS NOT NULL".to_owned(),
        _ => "t.deleted_at IS NULL".to_owned(),
    }];
    let mut params = Vec::new();
    if let Some(id) = entity_id {
        clauses.push(format!("{} = ?", entity_column(spec)));
        params.push(SqlValue::Text(id.to_owned()));
    }
    for filter in filters {
        let col = column_expr(spec, &filter.field, history);
        // tags 是 JSON 数组文本：EQ 语义为「数组包含该标签」（多值 = 任一命中），NE 取反。
        if filter.field == "tags" {
            let contains = format!(
                "EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid({col}) THEN {col} \
                 ELSE '[]' END) je WHERE je.value = ?)"
            );
            match filter.op {
                FilterOp::Eq => {
                    let parts = vec![contains; filter.values.len()].join(" OR ");
                    clauses.push(format!("({parts})"));
                    params.extend(filter.values.iter().map(|v| SqlValue::Text(v.clone())));
                }
                FilterOp::Ne => {
                    clauses.push(format!("NOT ({contains})"));
                    if let Some(first) = filter.values.first() {
                        params.push(SqlValue::Text(first.clone()));
                    }
                }
                _ => unreachable!("tags filter operators validated in parse_filters"),
            }
            continue;
        }
        if filter.op == FilterOp::Eq && filter.values.len() > 1 {
            let placeholders = vec!["?"; filter.values.len()].join(", ");
            clauses.push(format!("{col} IN ({placeholders})"));
            params.extend(
                filter
                    .values
                    .iter()
                    .map(|v| SqlValue::Text(normalize_filter_scalar(&filter.field, v))),
            );
            continue;
        }
        let sql_op = match filter.op {
            FilterOp::Eq => "=",
            FilterOp::Ne => "<>",
            FilterOp::Gt => ">",
            FilterOp::Gte => ">=",
            FilterOp::Lt => "<",
            FilterOp::Lte => "<=",
            FilterOp::Like => "LIKE",
        };
        clauses.push(format!("{col} {sql_op} ?"));
        if let Some(first) = filter.values.first() {
            params.push(SqlValue::Text(normalize_filter_scalar(
                &filter.field,
                first,
            )));
        }
    }
    if spec.name == "today" {
        clauses.push(
            "(EXISTS (SELECT 1 FROM executions ex WHERE ex.task_id = t.id \
              AND ex.status = 'running' AND ex.deleted_at IS NULL) \
              OR substr(t.due_at, 1, 10) = ? \
              OR (t.due_at IS NOT NULL AND t.due_at <= ?))"
                .to_owned(),
        );
        params.push(SqlValue::Text(today_date_string()));
        params.push(SqlValue::Text(qs_core::now_ts()));
    }
    (clauses.join(" AND "), params)
}

fn today_date_string() -> String {
    let now = qs_core::now();
    format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_defaults_and_caps() {
        let params = HashMap::new();
        assert_eq!(parse_limit(&params), DEFAULT_LIMIT);
        let mut params = HashMap::new();
        params.insert("limit".to_owned(), "999".to_owned());
        assert_eq!(parse_limit(&params), MAX_LIMIT);
        params.insert("limit".to_owned(), "abc".to_owned());
        assert_eq!(parse_limit(&params), DEFAULT_LIMIT);
    }

    #[test]
    fn select_fields_uses_defaults_and_whitelist() {
        let spec = view("tasks").expect("tasks view");
        let mut params = HashMap::new();
        assert_eq!(
            select_fields(spec, &params, false).unwrap(),
            spec.default_fields.to_vec()
        );
        params.insert("fields".to_owned(), " id , title ".to_owned());
        assert_eq!(
            select_fields(spec, &params, false).unwrap(),
            vec!["id", "title"]
        );
        params.insert("fields".to_owned(), "secret".to_owned());
        let err = select_fields(spec, &params, false).expect_err("must reject");
        let StoreError::Core(e) = err else {
            panic!("expected core error");
        };
        assert_eq!(e.code, ErrorCode::InvalidField);
    }

    #[test]
    fn history_param_is_inbox_only_and_strict() {
        let inbox = view("inbox").expect("inbox view");
        let tasks = view("tasks").expect("tasks view");
        let params = |raw: &str| HashMap::from([("history".to_owned(), raw.to_owned())]);

        assert!(!parse_history(inbox, &HashMap::new()).unwrap(), "缺省关闭");
        assert!(parse_history(inbox, &params("1")).unwrap());
        assert!(parse_history(inbox, &params("true")).unwrap());
        assert!(!parse_history(inbox, &params("0")).unwrap());
        assert!(!parse_history(inbox, &params("false")).unwrap());
        assert!(!parse_history(inbox, &params("")).unwrap(), "空值视为缺省");
        assert!(
            !parse_history(tasks, &params("0")).unwrap(),
            "非 inbox 关闭无影响"
        );

        for raw in ["2", "yes"] {
            let err = parse_history(inbox, &params(raw)).expect_err("must reject");
            let StoreError::Core(e) = err else {
                panic!("expected core error");
            };
            assert_eq!(e.code, ErrorCode::InvalidArgument);
        }
        let err = parse_history(tasks, &params("1")).expect_err("must reject");
        let StoreError::Core(e) = err else {
            panic!("expected core error");
        };
        assert_eq!(e.code, ErrorCode::InvalidArgument);
    }
}
