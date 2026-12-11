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
