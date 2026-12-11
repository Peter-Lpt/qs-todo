//! 状态回写 / 对账（ADR-0025）：同一外部变更重复拉取幂等；不覆盖用户手改；规则可配。

use serde_json::json;

use qs_store::Db;
use qs_store::migrate::migrate_qs;
use qs_store::mutation::Mutations;
use qs_store::reconcile::{Policy, apply};

const DEVICE: &str = "test-device";
const SOURCE: &str = "gitlab:team";
const EXTERNAL: &str = "gid://gitlab/Issue/101";

fn setup() -> Db {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    db
}

fn create_linked_task(db: &Db) -> String {
    Mutations::new(db, DEVICE)
        .apply(
            "m-create",
            &[json!({
                "op": "task.create",
                "title": "外部 issue 对应的任务",
                "source_id": SOURCE,
                "external_id": EXTERNAL
            })],
            false,
        )
        .expect("create")
        .changes[0]["entity_id"]
        .as_str()
        .expect("id")
        .to_owned()
}

fn task_status(db: &Db, id: &str) -> (String, Option<String>) {
    db.conn()
        .query_row(
            "SELECT status, done_source FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("task row")
}

fn complete_policy() -> Policy {
    Policy {
        mode: "complete".to_owned(),
        guards: vec!["user_modified".to_owned()],
    }
}

#[test]
fn external_close_completes_task_once_and_is_idempotent() {
    let db = setup();
    let task = create_linked_task(&db);

    let first = apply(
        &db,
        DEVICE,
        SOURCE,
        EXTERNAL,
        "closed",
        Some("已关闭"),
        Some("2026-12-01T10:00:00.000Z"),
        &complete_policy(),
    )
    .expect("reconcile");
    assert_eq!(first["outcome"], "applied");
    let (status, done_source) = task_status(&db, &task);
    assert_eq!(status, "done");
    assert_eq!(done_source.as_deref(), Some("sync"), "系统完成要标记来源");

    // 重复拉取同一个外部状态：不再产生变更。
    let second = apply(
        &db,
        DEVICE,
        SOURCE,
        EXTERNAL,
        "closed",
        Some("已关闭"),
        Some("2026-12-01T10:00:00.000Z"),
        &complete_policy(),
    )
    .expect("reconcile twice");
    assert_eq!(second["outcome"], "already_done");
    assert_eq!(task_status(&db, &task).0, "done");
}

#[test]
fn user_reopen_wins_over_stale_external_state() {
    let db = setup();
    let task = create_linked_task(&db);
    // 先由系统对账完成一次，写下 last_task_updated_at。
    let applied = apply(
        &db,
        DEVICE,
        SOURCE,
        EXTERNAL,
        "closed",
        Some("已关闭"),
        Some("2026-12-01T10:00:00.000Z"),
        &complete_policy(),
    )
    .expect("first sync");
    assert_eq!(applied["outcome"], "applied");
    let mutations = Mutations::new(&db, DEVICE);
    // 时间戳精度到秒：等一拍，让用户改动晚于上次同步。
    std::thread::sleep(std::time::Duration::from_millis(1100));
    mutations
        .apply(
            "m-user-reopen",
            &[json!({"op": "task.reopen", "id": task})],
            false,
        )
        .expect("reopen");

    // 外部还是旧状态（closed，时间更早）：守护命中，不覆盖用户手改。
    let outcome = apply(
        &db,
        DEVICE,
        SOURCE,
        EXTERNAL,
        "closed",
        Some("已关闭"),
        Some("2026-11-01T00:00:00.000Z"),
        &complete_policy(),
    )
    .expect("reconcile");
    assert_eq!(outcome["outcome"], "skipped_user");
    assert_eq!(task_status(&db, &task).0, "todo");
}

#[test]
fn policy_modes_are_configurable() {
    let db = setup();
    let task = create_linked_task(&db);
    let ignore = Policy {
        mode: "ignore".to_owned(),
        guards: Vec::new(),
    };
    let outcome =
        apply(&db, DEVICE, SOURCE, EXTERNAL, "closed", None, None, &ignore).expect("ignore");
    assert_eq!(outcome["outcome"], "policy_ignore");
    assert_eq!(task_status(&db, &task).0, "todo");

    let suggest = Policy {
        mode: "suggest".to_owned(),
        guards: vec!["none".to_owned()],
    };
    let outcome = apply(
        &db, DEVICE, SOURCE, EXTERNAL, "closed", None, None, &suggest,
    )
    .expect("suggest");
    assert_eq!(outcome["outcome"], "suggested");
    assert_eq!(task_status(&db, &task).0, "todo", "suggest 不改状态");

    let unguarded = Policy {
        mode: "complete".to_owned(),
        guards: Vec::new(),
    };
    let outcome = apply(
        &db, DEVICE, SOURCE, EXTERNAL, "closed", None, None, &unguarded,
    )
    .expect("complete");
    assert_eq!(outcome["outcome"], "applied");
    assert_eq!(task_status(&db, &task).0, "done");
    let _ = Mutations::new(&db, DEVICE);
}
