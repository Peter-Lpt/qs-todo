//! 验收测试：批次写入 / 幂等 / 撤销 / rev / 软删（真库，非桩）。
//!
//! 覆盖任务卡验收：同 idempotency_id 重放结果一致；undo 后 rev 单调递增且数据回到前态；
//! migration 从空库跑通（见 migrate.rs 内单测）。

use qs_core::ErrorCode;
use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;
use serde_json::{Value, json};

const DEVICE: &str = "test-device";

fn setup() -> Db {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    db
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn()
        .query_row(sql, [], |row| row.get(0))
        .expect("count")
}

fn task_row(db: &Db, id: &str) -> (i64, String, String, Option<String>, Option<String>) {
    db.conn()
        .query_row(
            "SELECT rev, title, status, deleted_at, completed_at FROM tasks WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("task row")
}

fn create_task(m: &Mutations<'_>, mutation_id: &str, title: &str) -> String {
    let outcome = m
        .apply(
            mutation_id,
            &[json!({"op": "task.create", "title": title})],
            false,
        )
        .expect("create");
    outcome.changes[0]["entity_id"]
        .as_str()
        .expect("entity id")
        .to_owned()
}

#[test]
fn create_batch_writes_row_change_and_mutation_atomically() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let outcome = m
        .apply(
            "01930f00-0000-7000-8000-0000000000a1",
            &[json!({
                "op": "task.create",
                "title": "写周报",
                "group_id": "g_work",
                "due_at": "2026-12-09T10:00:00+08:00"
            })],
            false,
        )
        .expect("apply");

    assert_eq!(
        outcome.mutation_id.as_deref(),
        Some("01930f00-0000-7000-8000-0000000000a1")
    );
    assert_eq!(outcome.changes.len(), 1);
    let change = &outcome.changes[0];
    assert_eq!(change["entity"], "task");
    assert_eq!(change["op"], "task.create");
    // due_at 归一到 UTC 毫秒
    assert_eq!(
        change["fields"]["due_at"]["now"],
        "2026-12-09T02:00:00.000Z"
    );
    assert_eq!(change["fields"]["status"]["now"], "todo");
    assert_eq!(change["fields"]["created_at"]["was"], Value::Null);

    let id = change["entity_id"].as_str().expect("id");
    let (rev, title, status, deleted_at, _) = task_row(&db, id);
    assert_eq!(
        (rev, title.as_str(), status.as_str()),
        (1, "写周报", "todo")
    );
    assert!(deleted_at.is_none());
    assert_eq!(count(&db, "SELECT COUNT(*) FROM changes"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 1);
    // changes.mutation_id 外键指向 mutations
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM changes c JOIN mutations mu ON mu.id = c.mutation_id"
        ),
        1
    );
}

#[test]
fn replay_same_id_same_body_returns_first_result() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let id = "01930f00-0000-7000-8000-0000000000a1";
    let ops = [json!({"op": "task.create", "title": "写周报"})];
    let first = m.apply(id, &ops, false).expect("first");
    let second = m.apply(id, &ops, false).expect("replay");

    assert!(second.replayed);
    assert_eq!(first.changes, second.changes, "重放必须原样返回首次结果");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM changes"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 1);
}

#[test]
fn replay_same_id_different_body_conflicts() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let id = "01930f00-0000-7000-8000-0000000000a1";
    m.apply(id, &[json!({"op": "task.create", "title": "A"})], false)
        .expect("first");
    let err = m
        .apply(id, &[json!({"op": "task.create", "title": "B"})], false)
        .expect_err("conflict");
    assert_eq!(err.code, ErrorCode::IdempotencyConflict);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 1);
}

#[test]
fn dry_run_writes_nothing_but_predicts_changes() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let id = "01930f00-0000-7000-8000-0000000000a3";
    let outcome = m
        .apply(id, &[json!({"op": "task.create", "title": "预览"})], true)
        .expect("dry run");

    assert!(outcome.mutation_id.is_none());
    assert!(outcome.undo_hint.is_none());
    assert_eq!(outcome.changes.len(), 1);
    assert_eq!(outcome.changes[0]["seq"], Value::Null);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM changes"), 0);
}

#[test]
fn update_and_complete_bump_rev_monotonically() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let task_id = create_task(&m, "01930f00-0000-7000-8000-0000000000b1", "写周报");

    m.apply(
        "01930f00-0000-7000-8000-0000000000b2",
        &[json!({"op": "task.update", "id": task_id, "title": "写周报（改）", "due_at": "2026-12-10T09:00:00+08:00"})],
        false,
    )
    .expect("update");
    let (rev, title, _, _, _) = task_row(&db, &task_id);
    assert_eq!(rev, 2);
    assert_eq!(title, "写周报（改）");

    m.apply(
        "01930f00-0000-7000-8000-0000000000b3",
        &[json!({"op": "task.complete", "id": task_id})],
        false,
    )
    .expect("complete");
    let (rev, _, status, _, completed_at) = task_row(&db, &task_id);
    assert_eq!(rev, 3);
    assert_eq!(status, "done");
    assert!(completed_at.is_some());

    // done_source 默认 user；重开清空 completed_at 且 rev 继续增
    let done_source: Option<String> = db
        .conn()
        .query_row(
            "SELECT done_source FROM tasks WHERE id = ?1",
            [&task_id],
            |row| row.get(0),
        )
        .expect("done_source");
    assert_eq!(done_source.as_deref(), Some("user"));
    m.apply(
        "01930f00-0000-7000-8000-0000000000b4",
        &[json!({"op": "task.reopen", "id": task_id})],
        false,
    )
    .expect("reopen");
    let (rev, _, status, _, completed_at) = task_row(&db, &task_id);
    assert_eq!((rev, status.as_str()), (4, "todo"));
    assert!(completed_at.is_none());
}

#[test]
fn undo_create_soft_deletes_and_is_monotonic() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let batch = "01930f00-0000-7000-8000-0000000000c1";
    let task_id = create_task(&m, batch, "写周报");

    let undo = m.undo(batch).expect("undo");
    assert_eq!(undo.undoed.len(), 1);
    assert!(undo.skipped.is_empty());

    let (rev, _, _, deleted_at, _) = task_row(&db, &task_id);
    assert_eq!(rev, 2, "撤销也是普通写入，rev 只增不减");
    assert!(deleted_at.is_some(), "撤销 create = 软删");
    // 原批次只写 undone_by，不被改写
    let undone_by: Option<String> = db
        .conn()
        .query_row(
            "SELECT undone_by FROM mutations WHERE id = ?1",
            [batch],
            |row| row.get(0),
        )
        .expect("undone_by");
    assert_eq!(undone_by.as_deref(), Some(undo.mutation_id.as_str()));
    // 补偿批次 kind=undo、undo_of 指向原批次
    let (kind, undo_of): (String, Option<String>) = db
        .conn()
        .query_row(
            "SELECT kind, undo_of FROM mutations WHERE id = ?1",
            [&undo.mutation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("undo mutation");
    assert_eq!(kind, "undo");
    assert_eq!(undo_of.as_deref(), Some(batch));
}

#[test]
fn undo_update_restores_previous_values() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let create_batch = "01930f00-0000-7000-8000-0000000000d1";
    let task_id = create_task(&m, create_batch, "原标题");
    let update_batch = "01930f00-0000-7000-8000-0000000000d2";
    m.apply(
        update_batch,
        &[json!({"op": "task.update", "id": task_id, "title": "新标题", "priority": "P1"})],
        false,
    )
    .expect("update");
    let (rev_before, title, _, _, _) = task_row(&db, &task_id);
    assert_eq!((rev_before, title.as_str()), (2, "新标题"));

    m.undo(update_batch).expect("undo update");
    let (rev_after, title, _, _, _) = task_row(&db, &task_id);
    assert!(rev_after > rev_before, "rev 单调递增");
    assert_eq!(title, "原标题", "撤销 update = 字段回到前态");
    let priority: Option<String> = db
        .conn()
        .query_row(
            "SELECT priority FROM tasks WHERE id = ?1",
            [&task_id],
            |row| row.get(0),
        )
        .expect("priority");
    assert!(priority.is_none());
}

#[test]
fn undo_rejects_when_field_changed_by_later_batch() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let task_id = create_task(&m, "01930f00-0000-7000-8000-0000000000e0", "任务");
    let batch1 = "01930f00-0000-7000-8000-0000000000e1";
    m.apply(
        batch1,
        &[json!({"op": "task.update", "id": task_id, "title": "第一次"})],
        false,
    )
    .expect("batch1");
    let batch2 = "01930f00-0000-7000-8000-0000000000e2";
    m.apply(
        batch2,
        &[json!({"op": "task.update", "id": task_id, "title": "第二次"})],
        false,
    )
    .expect("batch2");

    let err = m.undo(batch1).expect_err("conflict");
    assert_eq!(err.code, ErrorCode::UndoConflict);
    let details = err.details.as_array().expect("details array");
    assert_eq!(details[0]["field"], "title");
    assert_eq!(details[0]["conflicting_mutation_id"], batch2);
    // 撤销失败后原批次未被标记
    let undone_by: Option<String> = db
        .conn()
        .query_row(
            "SELECT undone_by FROM mutations WHERE id = ?1",
            [batch1],
            |row| row.get(0),
        )
        .expect("undone_by");
    assert!(undone_by.is_none());
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 3);
}

#[test]
fn second_undo_of_same_batch_is_already_undone() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let batch = "01930f00-0000-7000-8000-0000000000f1";
    create_task(&m, batch, "任务");
    m.undo(batch).expect("first undo");
    let err = m.undo(batch).expect_err("second undo");
    assert_eq!(err.code, ErrorCode::AlreadyUndone);
    assert!(err.details["undone_by"].as_str().is_some());
}

#[test]
fn failures_roll_back_whole_batch() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let err = m
        .apply(
            "01930f00-0000-7000-8000-0000000000a9",
            &[
                json!({"op": "task.create", "title": "会被回滚"}),
                json!({"op": "task.update", "id": "01930f00-0000-7000-8000-0000000000ff", "title": "不存在"}),
            ],
            false,
        )
        .expect_err("should fail");
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM tasks"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM mutations"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM changes"), 0);
}

#[test]
fn rejects_unknown_and_unimplemented_ops_and_duplicate_entities() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);

    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000101",
            &[json!({"op": "nope"})],
            false,
        )
        .expect_err("unknown op");
    assert_eq!(err.code, ErrorCode::UnknownOp);

    // 注册表里已知但尚未实现（如 group.create）：501，不是 unknown_op
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000102",
            &[json!({"op": "group.create", "name": "x"})],
            false,
        )
        .expect_err("unimplemented");
    assert_eq!(err.code, ErrorCode::NotImplemented);

    let task_id = create_task(&m, "01930f00-0000-7000-8000-000000000103", "任务");
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000104",
            &[
                json!({"op": "task.complete", "id": task_id}),
                json!({"op": "task.update", "id": task_id, "title": "重复实体"}),
            ],
            false,
        )
        .expect_err("duplicate entity");
    assert_eq!(err.code, ErrorCode::DuplicateEntityOp);
}

#[test]
fn changes_are_append_only_and_sequenced() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let task_id = create_task(&m, "01930f00-0000-7000-8000-000000000201", "任务");
    m.apply(
        "01930f00-0000-7000-8000-000000000202",
        &[json!({"op": "task.complete", "id": task_id})],
        false,
    )
    .expect("complete");
    let seqs: Vec<i64> = {
        let mut stmt = db
            .conn()
            .prepare("SELECT seq FROM changes ORDER BY seq")
            .expect("prepare");
        stmt.query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect")
    };
    assert_eq!(seqs, vec![1, 2], "AUTOINCREMENT 严格递增");
    // 每条 change 的 fields 非空（I1-2）
    let empty: i64 = count(
        &db,
        "SELECT COUNT(*) FROM changes WHERE fields = '{}' OR fields = ''",
    );
    assert_eq!(empty, 0);
}

#[test]
fn task_create_and_update_normalize_url_and_keep_tags() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let outcome = m
        .apply(
            "01930f00-0000-7000-8000-000000000301",
            &[json!({
                "op": "task.create",
                "title": "带链接的任务",
                "url": "  https://example.com/x  ",
                "tags": ["work", "urgent"],
            })],
            false,
        )
        .expect("create");
    let id = outcome.changes[0]["entity_id"].as_str().unwrap().to_owned();
    assert_eq!(
        outcome.changes[0]["fields"]["url"]["now"],
        json!("https://example.com/x"),
        "create 的 change diff 带归一后的 url"
    );
    let (url, tags): (Option<String>, String) = db
        .conn()
        .query_row("SELECT url, tags FROM tasks WHERE id = ?1", [&id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("task row");
    assert_eq!(url.as_deref(), Some("https://example.com/x"));
    assert_eq!(tags, r#"["work","urgent"]"#);

    // 空白 url → NULL（清空链接）。
    m.apply(
        "01930f00-0000-7000-8000-000000000302",
        &[json!({"op": "task.update", "id": id, "url": "   "})],
        false,
    )
    .expect("clear url");
    let url: Option<String> = db
        .conn()
        .query_row("SELECT url FROM tasks WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .expect("url");
    assert_eq!(url, None);

    // 撤销 update 把 url 写回前态（url 在 task 补丁白名单内）。
    m.undo("01930f00-0000-7000-8000-000000000302")
        .expect("undo url update");
    let url: Option<String> = db
        .conn()
        .query_row("SELECT url FROM tasks WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .expect("url");
    assert_eq!(url.as_deref(), Some("https://example.com/x"));

    // 非法类型拒绝整批（不落库）。
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000303",
            &[json!({"op": "task.update", "id": id, "url": 42})],
            false,
        )
        .expect_err("url must be a string");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

fn task_sort(db: &Db, id: &str) -> i64 {
    db.conn()
        .query_row("SELECT sort FROM tasks WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .expect("sort")
}

fn ordered_ids(db: &Db) -> Vec<String> {
    let mut stmt = db
        .conn()
        .prepare("SELECT id FROM tasks WHERE deleted_at IS NULL ORDER BY sort, created_at, id")
        .expect("prepare");
    stmt.query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<Vec<String>, _>>()
        .expect("ids")
}

#[test]
fn task_description_round_trip_and_update() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let outcome = m
        .apply(
            "01930f00-0000-7000-8000-000000000311",
            &[json!({
                "op": "task.create",
                "title": "带描述",
                "description": "初版描述"
            })],
            false,
        )
        .expect("create");
    let id = outcome.changes[0]["entity_id"].as_str().unwrap().to_owned();
    assert_eq!(
        outcome.changes[0]["fields"]["description"]["now"],
        json!("初版描述")
    );
    let description: Option<String> = db
        .conn()
        .query_row(
            "SELECT description FROM tasks WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .expect("description");
    assert_eq!(description.as_deref(), Some("初版描述"));

    m.apply(
        "01930f00-0000-7000-8000-000000000312",
        &[json!({"op": "task.update", "id": id, "description": "改版描述"})],
        false,
    )
    .expect("update description");
    let description: Option<String> = db
        .conn()
        .query_row(
            "SELECT description FROM tasks WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .expect("description");
    assert_eq!(description.as_deref(), Some("改版描述"));

    // null 清空描述。
    m.apply(
        "01930f00-0000-7000-8000-000000000313",
        &[json!({"op": "task.update", "id": id, "description": null})],
        false,
    )
    .expect("clear description");
    let description: Option<String> = db
        .conn()
        .query_row(
            "SELECT description FROM tasks WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .expect("description");
    assert_eq!(description, None);
}

#[test]
fn task_update_sort_and_reorder_persist_order() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let mut ids = Vec::new();
    for (index, id) in ["t-1", "t-2", "t-3"].iter().enumerate() {
        m.apply(
            &format!("01930f00-0000-7000-8000-0000000004{:02}", index + 1),
            &[json!({"op": "task.create", "id": id, "title": id})],
            false,
        )
        .expect("create");
        ids.push((*id).to_owned());
    }
    let (t1, t2, t3) = (&ids[0], &ids[1], &ids[2]);

    // task.update {sort} 生效。
    m.apply(
        "01930f00-0000-7000-8000-000000000411",
        &[json!({"op": "task.update", "id": t3, "sort": 5})],
        false,
    )
    .expect("update sort");
    assert_eq!(task_sort(&db, t3), 5);

    // 批量重排：一个 mutation 写 3 条 change，sort 依 ids 顺序写 0,1,2。
    let reorder_id = "01930f00-0000-7000-8000-000000000412";
    let outcome = m
        .apply(
            reorder_id,
            &[json!({"op": "task.reorder", "ids": [t3, t1, t2]})],
            false,
        )
        .expect("reorder");
    assert_eq!(outcome.changes.len(), 3);
    assert!(
        outcome
            .changes
            .iter()
            .all(|change| change["op"] == json!("task.reorder"))
    );
    assert_eq!(
        outcome.changes[0]["fields"]["sort"],
        json!({"was": 5, "now": 0})
    );
    assert_eq!(ordered_ids(&db), vec![t3.clone(), t1.clone(), t2.clone()]);
    assert_eq!((task_sort(&db, t1), task_sort(&db, t2)), (1, 2));

    // 整批可 undo：顺序回到重排前（t1=0,t2=0,t3=5）。
    m.undo(reorder_id).expect("undo reorder");
    assert_eq!(task_sort(&db, t1), 0);
    assert_eq!(task_sort(&db, t2), 0);
    assert_eq!(task_sort(&db, t3), 5);
    assert_eq!(ordered_ids(&db), vec![t1.clone(), t2.clone(), t3.clone()]);

    // 幂等：同一目标顺序重复重排，最终顺序不变（仍每个 id 一条 change）。
    let first = m
        .apply(
            "01930f00-0000-7000-8000-000000000413",
            &[json!({"op": "task.reorder", "ids": [t1, t2, t3]})],
            false,
        )
        .expect("reorder again");
    assert_eq!(first.changes.len(), 3);
    let before = ordered_ids(&db);
    let second = m
        .apply(
            "01930f00-0000-7000-8000-000000000414",
            &[json!({"op": "task.reorder", "ids": [t1, t2, t3]})],
            false,
        )
        .expect("reorder repeated");
    assert_eq!(second.changes.len(), 3);
    assert_eq!(ordered_ids(&db), before);
    assert_eq!(ordered_ids(&db), vec![t1.clone(), t2.clone(), t3.clone()]);
}

#[test]
fn task_reorder_validates_all_ids_and_rejects_duplicates() {
    let db = setup();
    let m = Mutations::new(&db, DEVICE);
    let id = create_task(&m, "01930f00-0000-7000-8000-000000000421", "任务");

    // 任一 id 不存在 → 整批失败，先前的行也不能被改。
    m.apply(
        "01930f00-0000-7000-8000-000000000422",
        &[json!({"op": "task.update", "id": id, "sort": 7})],
        false,
    )
    .expect("seed sort");
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000423",
            &[json!({"op": "task.reorder", "ids": [id, "missing"]})],
            false,
        )
        .expect_err("missing id");
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(task_sort(&db, &id), 7);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM changes WHERE op = 'task.reorder'"
        ),
        0
    );

    // 批次内重复 id → invalid_argument。
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000424",
            &[json!({"op": "task.reorder", "ids": [id, id]})],
            false,
        )
        .expect_err("duplicate id");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    // 空 ids 拒绝。
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000425",
            &[json!({"op": "task.reorder", "ids": []})],
            false,
        )
        .expect_err("empty ids");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    // 已删除任务 → not_found 整批失败。
    let deleted = create_task(&m, "01930f00-0000-7000-8000-000000000426", "已删");
    m.apply(
        "01930f00-0000-7000-8000-000000000427",
        &[json!({"op": "task.delete", "id": deleted})],
        false,
    )
    .expect("delete");
    let err = m
        .apply(
            "01930f00-0000-7000-8000-000000000428",
            &[json!({"op": "task.reorder", "ids": [id, deleted]})],
            false,
        )
        .expect_err("deleted id");
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(task_sort(&db, &id), 7);
}

#[test]
fn purge_only_works_from_trash_and_removes_row() {
    let db = setup();
    let service = Mutations::new(&db, DEVICE);
    service
        .apply(
            "m-create",
            &[json!({"op": "task.create", "id": "t-purge", "title": "回收站里的任务"})],
            false,
        )
        .expect("create");

    // 没软删就彻底删除：拒绝（避免列表里点一下就没）。
    let error = service
        .apply(
            "m-purge-live",
            &[json!({"op": "task.purge", "id": "t-purge"})],
            false,
        )
        .expect_err("live purge rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE id = 't-purge'"),
        1
    );

    service
        .apply(
            "m-delete",
            &[json!({"op": "task.delete", "id": "t-purge"})],
            false,
        )
        .expect("delete");
    // 软删后仍能恢复。
    service
        .apply(
            "m-restore",
            &[json!({"op": "task.restore", "id": "t-purge"})],
            false,
        )
        .expect("restore");

    service
        .apply(
            "m-delete-2",
            &[json!({"op": "task.delete", "id": "t-purge"})],
            false,
        )
        .expect("delete 2");
    service
        .apply(
            "m-purge",
            &[json!({"op": "task.purge", "id": "t-purge"})],
            false,
        )
        .expect("purge");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE id = 't-purge'"),
        0
    );
}

#[test]
fn purge_expired_trash_keeps_recent_rows() {
    let db = setup();
    let service = Mutations::new(&db, DEVICE);
    service
        .apply(
            "m-create",
            &[json!({"op": "task.create", "id": "t-old", "title": "很久以前删的"})],
            false,
        )
        .expect("create");
    service
        .apply(
            "m-delete",
            &[json!({"op": "task.delete", "id": "t-old"})],
            false,
        )
        .expect("delete");
    // 手改软删时间：40 天前（超过 30 天保留期）。
    db.conn()
        .execute(
            "UPDATE tasks SET deleted_at = datetime('now', '-40 days') WHERE id = 't-old'",
            [],
        )
        .expect("backdate");
    service
        .apply(
            "m-create-2",
            &[json!({"op": "task.create", "id": "t-new", "title": "刚删的"})],
            false,
        )
        .expect("create 2");
    service
        .apply(
            "m-delete-2",
            &[json!({"op": "task.delete", "id": "t-new"})],
            false,
        )
        .expect("delete 2");

    let removed = qs_store::mutation::purge_expired_trash(&db).expect("sweep");
    assert_eq!(removed, 1);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE id = 't-old'"),
        0
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM tasks WHERE id = 't-new'"),
        1
    );
}

#[test]
fn bundle_creates_parent_and_marks_children_then_unbundle_undoes() {
    let db = setup();
    let service = Mutations::new(&db, DEVICE);
    service
        .apply(
            "m-create",
            &[
                json!({"op": "task.create", "id": "t-a", "title": "写周报"}),
                json!({"op": "task.create", "id": "t-b", "title": "改标题"}),
                json!({"op": "task.create", "id": "t-c", "title": "别的"}),
            ],
            false,
        )
        .expect("create");

    service
        .apply(
            "m-bundle",
            &[json!({"op": "task.bundle", "id": "b-1", "ids": ["t-a", "t-b"]})],
            false,
        )
        .expect("bundle");

    let bundle_of = |id: &str| -> Option<String> {
        db.conn()
            .query_row("SELECT bundle_id FROM tasks WHERE id = ?1", [id], |row| {
                row.get::<_, Option<String>>(0)
            })
            .expect("bundle_id")
    };
    assert_eq!(bundle_of("t-a").as_deref(), Some("b-1"));
    assert_eq!(bundle_of("t-b").as_deref(), Some("b-1"));
    assert_eq!(bundle_of("t-c"), None, "没选中的任务不进组");
    // 组行是普通任务：标题默认「第一项 等 N 项」，且排在子项前面。
    let title: String = db
        .conn()
        .query_row("SELECT title FROM tasks WHERE id = 'b-1'", [], |row| {
            row.get(0)
        })
        .expect("bundle title");
    assert_eq!(title, "写周报 等 2 项");
    let bundle_sort = task_sort(&db, "b-1");
    assert!(bundle_sort < task_sort(&db, "t-a"));

    // 已经在组里的任务不能再组一层。
    let error = service
        .apply(
            "m-bundle-again",
            &[json!({"op": "task.bundle", "id": "b-2", "ids": ["t-a", "t-c"]})],
            false,
        )
        .expect_err("nested bundle rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    // 解散：子项回列表，组行软删。
    service
        .apply(
            "m-unbundle",
            &[json!({"op": "task.unbundle", "id": "b-1"})],
            false,
        )
        .expect("unbundle");
    assert_eq!(bundle_of("t-a"), None);
    assert_eq!(bundle_of("t-b"), None);
    let deleted: Option<String> = db
        .conn()
        .query_row("SELECT deleted_at FROM tasks WHERE id = 'b-1'", [], |row| {
            row.get(0)
        })
        .expect("bundle deleted_at");
    assert!(deleted.is_some(), "组行解散后进回收站");
}

#[test]
fn bundle_requires_two_ids_and_rejects_non_bundle_unbundle() {
    let db = setup();
    let service = Mutations::new(&db, DEVICE);
    service
        .apply(
            "m-create",
            &[json!({"op": "task.create", "id": "t-only", "title": "只有一个"})],
            false,
        )
        .expect("create");

    let error = service
        .apply(
            "m-bundle-one",
            &[json!({"op": "task.bundle", "ids": ["t-only"]})],
            false,
        )
        .expect_err("single id rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    let error = service
        .apply(
            "m-unbundle-plain",
            &[json!({"op": "task.unbundle", "id": "t-only"})],
            false,
        )
        .expect_err("plain task rejected");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
}
