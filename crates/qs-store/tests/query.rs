//! 真库视图查询集成测试：today / tasks / task/{id} 的选择、过滤、投影、统计、rev。

use std::collections::HashMap;

use serde_json::{Value, json};

use qs_core::error::ErrorCode;
use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;
use qs_store::query::{ViewResult, run};

fn db() -> Db {
    let db = Db::open_in_memory().expect("open memory db");
    migrate_qs(&db).expect("migrate");
    db
}

fn create_task(db: &Db, device: &str, mutation: &str, op: Value) -> String {
    let mutations = Mutations::new(db, device);
    let outcome = mutations
        .apply(mutation, &[op], false)
        .expect("apply create");
    outcome.changes[0]["entity_id"]
        .as_str()
        .expect("entity id")
        .to_owned()
}

fn query(
    db: &Db,
    view: &str,
    params: &[(&str, &str)],
) -> std::result::Result<ViewResult, qs_store::StoreError> {
    let map: HashMap<String, String> = params
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    run(db, view, &map)
}

fn core_code(err: &qs_store::StoreError) -> ErrorCode {
    match err {
        qs_store::StoreError::Core(e) => e.code,
        other => panic!("expected core error, got {other:?}"),
    }
}

#[test]
fn today_scope_includes_overdue_and_today_but_not_future() {
    let db = db();
    let now = qs_core::now();
    let overdue = qs_core::format_ts(now - time::Duration::hours(2));
    let future = qs_core::format_ts(now + time::Duration::hours(48));
    let overdue_task = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000a1",
        json!({ "op": "task.create", "title": "过期任务", "due_at": overdue, "priority": "P1" }),
    );
    let _future = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000a2",
        json!({ "op": "task.create", "title": "后天任务", "due_at": future }),
    );
    let end_of_today = {
        let now = qs_core::now();
        qs_core::format_ts(
            ::time::Date::from_calendar_date(now.year(), now.month(), now.day())
                .unwrap()
                .with_hms_milli(23, 59, 59, 999)
                .unwrap()
                .assume_utc(),
        )
    };
    let today_task = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000a3",
        json!({ "op": "task.create", "title": "今天任务", "due_at": end_of_today, "group_id": "g_work" }),
    );

    let res = query(&db, "today", &[("limit", "50")]).expect("today view");
    assert_eq!(res.view, "today");
    assert_eq!(res.total, 2, "过期 + 今天都在作用域内");
    assert_eq!(
        res.fields,
        qs_core::views::view("today").unwrap().default_fields
    );
    let ids: Vec<&str> = res
        .items
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![overdue_task.as_str(), today_task.as_str()]);
    assert!(res.items.iter().all(|row| row["executing"] == json!(false)));
    assert_eq!(res.stats["todo"], json!(2));
    assert_eq!(res.stats["done"], json!(0));
    assert_eq!(res.stats["overdue"], json!(1));
    assert!(res.rev >= 3);
    qs_core::time::parse_ts(res.as_of.as_str()).expect("as_of is a timestamp");
}

#[test]
fn tasks_filters_projection_limit_and_stats() {
    let db = db();
    let t1 = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b1",
        json!({ "op": "task.create", "title": "写周报", "priority": "P2", "group_id": "g_work" }),
    );
    let t2 = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b2",
        json!({ "op": "task.create", "title": "改标题", "priority": "P3", "group_id": "g_life" }),
    );
    let t3 = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b3",
        json!({ "op": "task.create", "title": "已完成", "priority": "P1" }),
    );
    let mutations = Mutations::new(&db, "dev-a");
    mutations
        .apply(
            "01930f00-0000-7000-8000-0000000000b4",
            &[json!({ "op": "task.complete", "id": t3 })],
            false,
        )
        .expect("complete");

    let res = query(
        &db,
        "tasks",
        &[
            ("filter.status", "todo"),
            ("fields", "id,title"),
            ("limit", "1"),
        ],
    )
    .expect("tasks view");
    assert_eq!(res.fields, vec!["id", "title"]);
    assert_eq!(res.items.len(), 1, "limit 生效");
    assert_eq!(res.total, 2, "total 不受 limit 影响");
    assert_eq!(res.stats["todo"], json!(2));
    assert_eq!(res.stats["done"], json!(0), "统计跟随过滤作用域");

    let unfiltered = query(&db, "tasks", &[]).expect("tasks all");
    assert_eq!(unfiltered.stats["done"], json!(1));

    let all = query(&db, "tasks", &[("filter.group_id", "g_work")]).expect("group filter");
    assert_eq!(all.total, 1);
    assert_eq!(all.items[0]["id"], json!(t1));

    let _ = t2;
}

#[test]
fn time_filter_is_normalized_and_compares() {
    let db = db();
    let now = qs_core::now();
    let due = qs_core::format_ts(now + time::Duration::hours(1));
    let _task = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c1",
        json!({ "op": "task.create", "title": "一小时后", "due_at": due.clone() }),
    );
    let far = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c2",
        json!({ "op": "task.create", "title": "下周", "due_at": qs_core::format_ts(now + time::Duration::hours(168)) }),
    );
    let cutoff = qs_core::format_ts(now + time::Duration::hours(2));
    let res = query(&db, "tasks", &[("filter.due_at__lte", &cutoff)]).expect("time filter");
    assert_eq!(res.total, 1);
    assert_ne!(res.items[0]["id"], json!(far));
}

#[test]
fn single_task_view_and_not_found() {
    let db = db();
    let id = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000d1",
        json!({ "op": "task.create", "title": "单实体", "priority": "P2" }),
    );
    let res = query(&db, &format!("task/{id}"), &[]).expect("single view");
    assert_eq!(res.view, format!("task/{id}"));
    assert_eq!(res.items.len(), 1);
    assert_eq!(res.items[0]["id"], json!(id));
    assert_eq!(res.stats, json!({}));

    let missing = query(&db, "task/01930f00-0000-7000-8000-0000000000ff", &[]);
    let err = missing.expect_err("must 404");
    assert_eq!(core_code(&err), ErrorCode::NotFound);
    match err {
        qs_store::StoreError::Core(e) => assert_eq!(e.message, "task not found"),
        _ => unreachable!(),
    }
}

#[test]
fn invalid_view_filter_and_fields_are_rejected() {
    let db = db();
    let err = query(&db, "nope", &[]).expect_err("unknown view");
    assert_eq!(core_code(&err), ErrorCode::ViewNotFound);
    let err = query(&db, "tasks", &[("filter.nope", "x")]).expect_err("invalid filter");
    assert_eq!(core_code(&err), ErrorCode::InvalidFilter);
    let err = query(&db, "tasks", &[("fields", "id,secret")]).expect_err("invalid field");
    assert_eq!(core_code(&err), ErrorCode::InvalidField);
}

#[test]
fn rev_tracks_changes_and_soft_deleted_rows_are_excluded() {
    let db = db();
    let id = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000e1",
        json!({ "op": "task.create", "title": "会被删" }),
    );
    let before = query(&db, "tasks", &[]).expect("before").rev;
    assert!(before >= 1);
    let mutations = Mutations::new(&db, "dev-a");
    mutations
        .apply(
            "01930f00-0000-7000-8000-0000000000e2",
            &[json!({ "op": "task.delete", "id": id })],
            false,
        )
        .expect("delete");
    let after = query(&db, "tasks", &[]).expect("after");
    assert!(after.rev > before, "rev 跟随 changes.seq");
    assert_eq!(after.total, 0, "软删任务不再出现在视图里");
    let single = query(&db, &format!("task/{id}"), &[]).expect_err("soft-deleted = 404");
    assert_eq!(core_code(&single), ErrorCode::NotFound);
}

#[test]
fn executing_flag_comes_from_running_execution() {
    let db = db();
    let id = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000f1",
        json!({ "op": "task.create", "title": "执行中", "due_at": qs_core::now_ts() }),
    );
    db.conn()
        .execute(
            "INSERT INTO executions (id, rev, task_id, session_id, runner, status, started_at, created_at, updated_at) \
             VALUES (?1, 1, ?2, 'sess-1', 'codex', 'running', ?3, ?3, ?3)",
            rusqlite::params![
                "01930f00-0000-7000-8000-00000000f1f1",
                id,
                qs_core::now_ts()
            ],
        )
        .expect("insert execution");
    let res = query(&db, "today", &[]).expect("today view");
    assert_eq!(res.items.len(), 1);
    assert_eq!(res.items[0]["executing"], json!(true));
    assert_eq!(res.stats["todo"], json!(1));
}

#[test]
fn summary_stats_groups_by_local_day_with_tz_offset() {
    let db = db();
    let mutations = Mutations::new(&db, "dev-a");
    let task = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c1",
        json!({ "op": "task.create", "title": "时区任务" }),
    );
    mutations
        .apply(
            "01930f00-0000-7000-8000-0000000000c2",
            &[json!({ "op": "task.complete", "id": task })],
            false,
        )
        .expect("complete");
    // 完成事件挪到 UTC 昨天 20:30；东八区（+480）对应本地今天 04:30。
    let yesterday = qs_core::now().date() - time::Duration::days(1);
    let at = format!("{yesterday}T20:30:00.000Z");
    db.conn()
        .execute(
            "UPDATE changes SET at = ?1 WHERE op = 'task.complete'",
            [&at],
        )
        .expect("backdate change");

    let utc = query(&db, "summary-stats", &[("days", "7")]).expect("utc summary");
    let utc_day = utc
        .items
        .iter()
        .find(|row| row["date"] == json!(yesterday.to_string()))
        .expect("utc day");
    assert_eq!(utc_day["done"], json!(1));

    let local = query(
        &db,
        "summary-stats",
        &[("days", "7"), ("tz_offset_minutes", "480")],
    )
    .expect("local summary");
    let local_day = local
        .items
        .iter()
        .find(|row| row["date"] == json!(qs_core::now().date().to_string()))
        .expect("local day");
    assert_eq!(local_day["done"], json!(1));

    assert_eq!(
        core_code(&query(&db, "summary-stats", &[("tz_offset_minutes", "2000")]).unwrap_err()),
        ErrorCode::InvalidArgument
    );
}

#[test]
fn summary_stats_aggregates_by_day_and_fills_window() {
    let db = db();
    let mutations = Mutations::new(&db, "dev-a");
    let task = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b1",
        json!({ "op": "task.create", "title": "日报任务", "priority": "P2" }),
    );
    mutations
        .apply(
            "01930f00-0000-7000-8000-0000000000b2",
            &[json!({ "op": "task.complete", "id": task })],
            false,
        )
        .expect("complete");

    let result = query(&db, "summary-stats", &[("days", "3")]).expect("summary view");
    assert_eq!(result.view, "summary-stats");
    assert_eq!(
        result.fields,
        vec!["date", "created", "done", "reopened", "deleted"]
    );
    assert_eq!(result.items.len(), 3, "窗口内每天一行（无变更补 0）");
    let today = qs_core::now().date().to_string();
    let first = &result.items[0];
    assert_eq!(first["date"], json!(today), "按日期倒序，首行是今天");
    assert_eq!(first["created"], json!(1));
    assert_eq!(first["done"], json!(1));
    assert_eq!(first["reopened"], json!(0));
    assert_eq!(result.total, 3);
    assert_eq!(result.stats["created"], json!(1));
    assert_eq!(result.stats["done"], json!(1));
    assert_eq!(result.stats["todo"], json!(0));
    assert!(result.rev > 0);

    // 窗口上限与参数错误。
    assert_eq!(
        core_code(&query(&db, "summary-stats", &[("days", "0")]).unwrap_err()),
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        core_code(&query(&db, "summary-stats", &[("days", "91")]).unwrap_err()),
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        core_code(&query(&db, "summary-stats", &[("filter.bogus", "x")]).unwrap_err()),
        ErrorCode::InvalidFilter
    );
    // date 过滤收窄窗口。
    let filtered = query(
        &db,
        "summary-stats",
        &[("days", "7"), ("filter.date__gte", today.as_str())],
    )
    .expect("filtered");
    assert_eq!(filtered.items.len(), 1);
}

#[test]
fn inbox_view_reports_registry_source_id() {
    let db = db();
    let received = qs_core::format_ts(qs_core::now());
    create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000f1",
        json!({
            "op": "item.upsert",
            "source_id": "script:todoist",
            "external_id": "ext-1",
            "kind": "bug",
            "title": "登录页 500",
            "received_at": received,
        }),
    );
    let result = query(&db, "inbox", &[]).expect("inbox view");
    assert_eq!(result.items.len(), 1);
    let item = &result.items[0];
    assert_eq!(item["source"], json!("script:todoist"));
    assert_eq!(item["title"], json!("登录页 500"));
    assert_eq!(item["external_id"], json!("ext-1"));
}

#[test]
fn inbox_view_hides_triaged_items() {
    let db = db();
    let received = qs_core::format_ts(qs_core::now());
    let item_id = create_task(
        &db,
        "dev-a",
        "item.created",
        json!({
            "op": "item.upsert",
            "source_id": "zentao_bugs:mine",
            "external_id": "73378",
            "kind": "bug",
            "title": "待分配 bug",
            "received_at": received,
        }),
    );
    assert_eq!(query(&db, "inbox", &[]).expect("before").items.len(), 1);

    create_task(
        &db,
        "dev-a",
        "triage.recorded",
        json!({ "op": "triage", "item_id": item_id, "state": "invalid" }),
    );

    let after = query(&db, "inbox", &[]).expect("after");
    assert_eq!(after.items.len(), 0, "分诊过的消息不该再出现在待分诊列表");
    assert_eq!(after.total, 0);
}

#[test]
fn inbox_history_returns_all_sorted_by_handled_time_with_triage_fields() {
    let db = db();
    let item_a = create_task(
        &db,
        "dev-a",
        "item-a",
        json!({
            "op": "item.upsert",
            "source_id": "zentao_bugs:mine",
            "external_id": "1001",
            "kind": "bug",
            "title": "已转待办",
            "status": "triaged",
            "received_at": "2026-12-09T08:00:00.000Z",
        }),
    );
    let item_b = create_task(
        &db,
        "dev-a",
        "item-b",
        json!({
            "op": "item.upsert",
            "source_id": "zentao_bugs:mine",
            "external_id": "1002",
            "kind": "bug",
            "title": "待分诊",
            "status": "new",
            "received_at": "2026-12-09T10:00:00.000Z",
        }),
    );
    let item_c = create_task(
        &db,
        "dev-a",
        "item-c",
        json!({
            "op": "item.upsert",
            "source_id": "gitlab:issues",
            "external_id": "iid-7",
            "kind": "issue",
            "title": "已忽略",
            "status": "ignored",
            "received_at": "2026-12-09T09:00:00.000Z",
        }),
    );
    let task_a = create_task(
        &db,
        "dev-a",
        "task-a",
        json!({ "op": "task.create", "title": "转出的待办" }),
    );
    create_task(
        &db,
        "dev-a",
        "triage-a",
        json!({
            "op": "triage",
            "item_id": item_a,
            "state": "valid",
            "task_id": task_a,
            "note": "顺手修",
            "actor": "user",
        }),
    );
    create_task(
        &db,
        "dev-a",
        "triage-c",
        json!({
            "op": "triage",
            "item_id": item_c,
            "state": "invalid",
            "reason": "not_mine",
        }),
    );
    // 固定处理时间：a=11:00（最新），c=09:30；b 未分诊回退 received_at=10:00。
    let pin = |item: &str, at: &str| {
        db.conn()
            .execute(
                "UPDATE triage SET created_at = ?1, updated_at = ?1 WHERE item_id = ?2",
                [at, item],
            )
            .expect("pin triage time");
    };
    pin(&item_a, "2026-12-09T11:00:00.000Z");
    pin(&item_c, "2026-12-09T09:30:00.000Z");

    // 默认 inbox 行为不变：仅待分诊 b，原默认字段，stats 仍为 {}。
    let before = query(&db, "inbox", &[]).expect("default inbox");
    assert_eq!(before.items.len(), 1);
    assert_eq!(before.items[0]["id"], json!(item_b));
    assert_eq!(before.total, 1);
    assert_eq!(before.stats, json!({}));
    assert_eq!(
        before.fields,
        qs_core::views::view("inbox").unwrap().default_fields
    );
    assert!(
        before.items[0].get("triaged").is_none(),
        "默认 inbox 不返回历史字段"
    );

    // history=1：全部（待分诊 + 已分诊），按处理时间倒序：a(11:00) → b(10:00) → c(09:30)。
    let history = query(&db, "inbox", &[("history", "1")]).expect("history inbox");
    assert_eq!(history.fields, qs_core::views::INBOX_HISTORY_DEFAULT_FIELDS);
    assert_eq!(history.total, 3);
    assert_eq!(history.stats, json!({ "triaged": 2, "untriaged": 1 }));
    let ids: Vec<&str> = history
        .items
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![item_a.as_str(), item_b.as_str(), item_c.as_str()]);

    let a = &history.items[0];
    assert_eq!(a["source"], json!("zentao_bugs:mine"));
    assert_eq!(a["external_id"], json!("1001"));
    assert_eq!(a["triaged"], json!(true));
    assert_eq!(a["status"], json!("triaged"));
    assert_eq!(a["triage_state"], json!("valid"));
    assert_eq!(a["triage_task_id"], json!(task_a));
    assert_eq!(a["triage_note"], json!("顺手修"));
    assert_eq!(a["triage_actor"], json!("user"));
    assert_eq!(a["triage_at"], json!("2026-12-09T11:00:00.000Z"));
    assert!(a["triage_id"].as_str().is_some());

    let b = &history.items[1];
    assert_eq!(b["triaged"], json!(false));
    assert_eq!(b["triage_id"], Value::Null);
    assert_eq!(b["triage_state"], Value::Null);
    assert_eq!(b["triage_at"], Value::Null);
    assert_eq!(b["received_at"], json!("2026-12-09T10:00:00.000Z"));

    let c = &history.items[2];
    assert_eq!(c["triaged"], json!(true));
    assert_eq!(c["triage_state"], json!("invalid"));
    assert_eq!(c["triage_reason"], json!("not_mine"));
    assert_eq!(c["triage_at"], json!("2026-12-09T09:30:00.000Z"));

    // 历史模式下过滤 + 显式 fields 收窄同样生效（stats 跟随过滤集合）。
    let narrowed = query(
        &db,
        "inbox",
        &[
            ("history", "1"),
            ("filter.source", "zentao_bugs:mine"),
            ("filter.status", "triaged"),
            ("fields", "id,title,triaged,triage_state,triage_at"),
        ],
    )
    .expect("narrowed history");
    assert_eq!(narrowed.total, 1);
    assert_eq!(narrowed.stats, json!({ "triaged": 1, "untriaged": 0 }));
    assert_eq!(
        narrowed.fields,
        vec!["id", "title", "triaged", "triage_state", "triage_at"]
    );
    assert_eq!(narrowed.items[0].len(), 5);
    assert_eq!(narrowed.items[0]["id"], json!(item_a));

    // 默认模式请求分诊字段容错返回 false/null，不报错、不改变待分诊集合。
    let compat = query(
        &db,
        "inbox",
        &[("fields", "id,triaged,triage_state,triage_at")],
    )
    .expect("non-history triage fields");
    assert_eq!(compat.total, 1);
    assert_eq!(compat.items[0]["id"], json!(item_b));
    assert_eq!(compat.items[0]["triaged"], json!(false));
    assert_eq!(compat.items[0]["triage_state"], Value::Null);
    assert_eq!(compat.items[0]["triage_at"], Value::Null);

    // history=0 / false 与缺省一致；非法取值或用于非 inbox 视图报 invalid_argument。
    for raw in ["0", "false"] {
        let off = query(&db, "inbox", &[("history", raw)]).expect("history off");
        assert_eq!(off.total, 1);
        assert_eq!(off.fields, before.fields);
        assert_eq!(off.stats, json!({}));
    }
    assert_eq!(
        core_code(&query(&db, "inbox", &[("history", "2")]).unwrap_err()),
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        core_code(&query(&db, "tasks", &[("history", "1")]).unwrap_err()),
        ErrorCode::InvalidArgument
    );
}

#[test]
fn inbox_history_uses_latest_live_triage_and_respects_soft_deletes() {
    let db = db();
    let item_multi = create_task(
        &db,
        "dev-a",
        "item-multi",
        json!({
            "op": "item.upsert",
            "source_id": "zentao_bugs:mine",
            "external_id": "2001",
            "kind": "bug",
            "title": "多次分诊",
            "received_at": "2026-12-09T08:00:00.000Z",
        }),
    );
    let item_deleted = create_task(
        &db,
        "dev-a",
        "item-deleted-triage",
        json!({
            "op": "item.upsert",
            "source_id": "zentao_bugs:mine",
            "external_id": "2002",
            "kind": "bug",
            "title": "分诊行被软删",
            "received_at": "2026-12-09T09:00:00.000Z",
        }),
    );
    let task = create_task(
        &db,
        "dev-a",
        "task-multi",
        json!({ "op": "task.create", "title": "转出的待办" }),
    );

    // 同一 item 两条分诊：invalid(08:10) 在前、valid(08:40) 在后；历史取最新一条。
    create_task(
        &db,
        "dev-a",
        "triage-m1",
        json!({
            "op": "triage",
            "item_id": item_multi,
            "state": "invalid",
            "reason": "not_mine",
        }),
    );
    create_task(
        &db,
        "dev-a",
        "triage-m2",
        json!({
            "op": "triage",
            "item_id": item_multi,
            "state": "valid",
            "task_id": task,
        }),
    );
    db.conn()
        .execute(
            "UPDATE triage SET created_at = ?1, updated_at = ?1 WHERE item_id = ?2 AND state = 'invalid'",
            ["2026-12-09T08:10:00.000Z", &item_multi],
        )
        .expect("pin invalid");
    db.conn()
        .execute(
            "UPDATE triage SET created_at = ?1, updated_at = ?1 WHERE item_id = ?2 AND state = 'valid'",
            ["2026-12-09T08:40:00.000Z", &item_multi],
        )
        .expect("pin valid");

    // 另一条分诊行被软删：不算已分诊，回落到待分诊（与 NOT EXISTS 口径一致）。
    create_task(
        &db,
        "dev-a",
        "triage-d",
        json!({
            "op": "triage",
            "item_id": item_deleted,
            "state": "invalid",
        }),
    );
    db.conn()
        .execute(
            "UPDATE triage SET deleted_at = ?1 WHERE item_id = ?2",
            ["2026-12-09T09:10:00.000Z", &item_deleted],
        )
        .expect("soft delete triage");

    let history = query(&db, "inbox", &[("history", "1")]).expect("history");
    assert_eq!(history.total, 2);
    assert_eq!(history.stats, json!({ "triaged": 1, "untriaged": 1 }));
    // 排序：软删分诊的 item 回退 received_at(09:00) → multi 处理时间 08:40。
    let ids: Vec<&str> = history
        .items
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![item_deleted.as_str(), item_multi.as_str()]);

    let multi = history
        .items
        .iter()
        .find(|row| row["id"] == json!(item_multi))
        .expect("multi row");
    assert_eq!(multi["triaged"], json!(true));
    assert_eq!(
        multi["triage_state"],
        json!("valid"),
        "取最新一条未删除分诊"
    );
    assert_eq!(multi["triage_task_id"], json!(task));
    assert_eq!(multi["triage_at"], json!("2026-12-09T08:40:00.000Z"));
    assert!(
        multi.get("triage_reason").is_some(),
        "最新行理由为空也返回 null"
    );

    let deleted = history
        .items
        .iter()
        .find(|row| row["id"] == json!(item_deleted))
        .expect("deleted-triage row");
    assert_eq!(deleted["triaged"], json!(false));
    assert_eq!(deleted["triage_state"], Value::Null);
    assert_eq!(deleted["triage_at"], Value::Null);

    // 默认 inbox 同样把「分诊行已软删」的消息视为待分诊。
    let default = query(&db, "inbox", &[]).expect("default");
    assert_eq!(default.total, 1);
    assert_eq!(default.items[0]["id"], json!(item_deleted));
    assert_eq!(default.stats, json!({}));
}

#[test]
fn task_view_projects_tags_source_external_url_and_filters_by_tag() {
    let db = db();
    let id = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b1",
        json!({
            "op": "task.create",
            "title": "写周报",
            "source_id": "zentao_bugs:mine",
            "external_id": "73378",
            "url": "  https://example.com/bug/73378  ",
            "tags": ["work", "urgent"],
        }),
    );
    let fields = "id,title,tags,source_id,external_id,url";
    let result = query(&db, "tasks", &[("fields", fields)]).expect("tasks with new fields");
    assert_eq!(
        result.fields,
        vec!["id", "title", "tags", "source_id", "external_id", "url"]
    );
    let row = &result.items[0];
    assert_eq!(row["id"], json!(id));
    assert_eq!(
        row["tags"],
        json!(["work", "urgent"]),
        "tags 投影为 JSON 数组"
    );
    assert_eq!(row["source_id"], json!("zentao_bugs:mine"));
    assert_eq!(row["external_id"], json!("73378"));
    assert_eq!(
        row["url"],
        json!("https://example.com/bug/73378"),
        "url 去首尾空白"
    );

    // 默认字段集保持契约不变：不传 fields 时不出现新增字段。
    let default = query(&db, "tasks", &[]).expect("default fields");
    for field in ["tags", "source_id", "external_id", "url"] {
        assert!(
            !default.items[0].contains_key(field),
            "默认字段集不应包含 {field}"
        );
    }

    // tags 过滤 = JSON 数组包含语义；多值取「任一命中」。
    let hit = query(&db, "tasks", &[("filter.tags", "urgent")]).expect("tag hit");
    assert_eq!(hit.items.len(), 1);
    assert_eq!(hit.total, 1);
    let miss = query(&db, "tasks", &[("filter.tags", "home")]).expect("tag miss");
    assert_eq!(miss.items.len(), 0);
    let either = query(&db, "tasks", &[("filter.tags", "work,home")]).expect("tag any");
    assert_eq!(either.items.len(), 1);
    let excluded = query(&db, "tasks", &[("filter.tags__ne", "work")]).expect("tag ne");
    assert_eq!(excluded.items.len(), 0);
    // 非法 tags 操作符在解析期就拒绝。
    let err = query(&db, "tasks", &[("filter.tags__like", "wor")]).expect_err("reject like");
    assert_eq!(core_code(&err), ErrorCode::InvalidFilter);

    // 单实体视图也支持新增字段。
    let single = query(&db, &format!("task/{id}"), &[("fields", "id,tags,url")])
        .expect("task view with fields");
    assert_eq!(single.items[0]["tags"], json!(["work", "urgent"]));
    assert_eq!(
        single.items[0]["url"],
        json!("https://example.com/bug/73378")
    );
}

#[test]
fn task_update_rewrites_tags_and_clears_blank_url() {
    let db = db();
    let id = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b2",
        json!({
            "op": "task.create",
            "title": "改标签",
            "url": "https://example.com/a",
            "tags": ["work"],
        }),
    );
    create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000b3",
        json!({
            "op": "task.update",
            "id": id,
            "tags": ["errand", "urgent"],
            "url": "   ",
        }),
    );
    let row = &query(&db, "tasks", &[("fields", "id,tags,url")])
        .expect("read back")
        .items[0];
    assert_eq!(row["tags"], json!(["errand", "urgent"]));
    assert_eq!(row["url"], Value::Null, "空串 url 落 NULL");

    // tags 存量非法文本时视图容错为 []（不让坏数据打挂整个列表）。
    db.conn()
        .execute("UPDATE tasks SET tags = 'not-json' WHERE id = ?1", [&id])
        .expect("corrupt tags");
    let tolerant = &query(&db, "tasks", &[("fields", "id,tags")])
        .expect("tolerant read")
        .items[0];
    assert_eq!(tolerant["tags"], json!([]));
}

#[test]
fn task_view_projects_description_and_supports_manual_order() {
    let db = db();
    let first = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c1",
        json!({ "op": "task.create", "title": "甲", "description": "第一件", "sort": 1 }),
    );
    let second = create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c2",
        json!({ "op": "task.create", "title": "乙", "sort": 0 }),
    );

    // description/sort 不在默认字段集（默认契约不变），显式 fields 才返回。
    let default = query(&db, "tasks", &[]).expect("default fields");
    assert!(!default.fields.contains(&"description"));
    assert!(!default.fields.contains(&"sort"));

    let projected = query(
        &db,
        "tasks",
        &[("fields", "id,title,description,sort"), ("order", "manual")],
    )
    .expect("manual order");
    assert_eq!(
        projected
            .items
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        vec![second.clone(), first.clone()]
    );
    assert_eq!(projected.items[1]["description"], json!("第一件"));
    assert_eq!(projected.items[1]["sort"], json!(1));

    // 手工 update 改 sort 后，manual 顺序跟着变；updated 排序仍可用。
    create_task(
        &db,
        "dev-a",
        "01930f00-0000-7000-8000-0000000000c3",
        json!({ "op": "task.update", "id": first, "sort": -1 }),
    );
    let reordered =
        query(&db, "tasks", &[("fields", "id"), ("order", "manual")]).expect("manual again");
    assert_eq!(
        reordered
            .items
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        vec![first.clone(), second.clone()]
    );
    query(&db, "tasks", &[("order", "updated")]).expect("updated order");

    // 非任务列表视图不接受 order；未知值报 invalid_argument。
    let err = query(&db, "today", &[("order", "bogus")]).expect_err("bad order value");
    assert_eq!(core_code(&err), ErrorCode::InvalidArgument);
    let err = query(&db, &format!("task/{first}"), &[("order", "manual")])
        .expect_err("order on entity view");
    assert_eq!(core_code(&err), ErrorCode::InvalidArgument);
}
