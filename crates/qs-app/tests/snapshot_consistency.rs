//! 一致性验收：GUI 客户端与 CLI 在同一 rev 上输出一致；
//! 事件增量（seq 前进）后快照刷新到新 rev。

use serde_json::{Value, json};

use qs_app::client::GuiClient;
use qs_serve::api;
use qs_store::Db;
use qs_store::migrate::{migrate_local, migrate_qs};
use qs_store::mutation::Mutations;

const TOKEN: &str = "test-token";

/// 起一个真的 TCP 服务（随机端口），返回 `http://127.0.0.1:port`。
fn spawn_server() -> String {
    let db = Db::open_in_memory().expect("open");
    migrate_qs(&db).expect("migrate");
    let local = Db::open_in_memory().expect("open local");
    migrate_local(&local).expect("migrate local");
    Mutations::new(&db, "dev-a")
        .apply(
            "01930f00-0000-7000-8000-000000000701",
            &[json!({"op": "task.create", "title": "GUI 一致性任务"})],
            false,
        )
        .expect("seed");
    let router = api::router_with_db(Some(TOKEN.to_owned()), db, local);

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tx.send(format!("http://{addr}")).expect("send addr");
            axum::serve(listener, router).await.expect("serve");
        });
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("server addr")
}

#[test]
fn gui_and_cli_agree_on_same_rev() {
    let base = spawn_server();
    let gui = GuiClient::new(&base, Some(TOKEN.to_owned()));
    let cli = qs_cli::Client::new(&base, Some(TOKEN.to_owned()));

    let snapshot = gui.snapshot().expect("gui snapshot");
    assert_eq!(snapshot.rev, 1);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].title, "GUI 一致性任务");

    // CLI 走同一个 API：同一 rev 的 items 与 GUI 快照逐项一致。
    let cli_view: Value = cli
        .post("/v1/commands/task.list", json!({"args": {"limit": 100}}))
        .expect("cli list");
    assert_eq!(cli_view["rev"], json!(snapshot.rev));
    let cli_items = cli_view["items"].as_array().expect("items");
    assert_eq!(cli_items.len(), snapshot.items.len());
    for (cli_item, gui_item) in cli_items.iter().zip(&snapshot.items) {
        assert_eq!(cli_item["id"], json!(gui_item.id));
        assert_eq!(cli_item["title"], json!(gui_item.title));
        assert_eq!(cli_item["status"], json!(gui_item.status));
    }
}

#[test]
fn event_increment_refreshes_snapshot_to_new_rev() {
    let base = spawn_server();
    let gui = GuiClient::new(&base, Some(TOKEN.to_owned()));
    let before = gui.snapshot().expect("initial snapshot");
    assert_eq!(before.rev, 1);

    // 新增任务 → 事件 seq 前进 → GUI 重取快照到新 rev。
    gui.add("GUI 新任务").expect("add");
    let (head, events) = gui.after(before.rev).expect("events");
    assert!(!events.is_empty(), "新增后应有事件");
    assert!(events.iter().any(|event| event["name"] == "task.created"));

    let refreshed = gui.snapshot().expect("refreshed snapshot");
    assert_eq!(refreshed.rev, head, "快照 rev == 事件 head");
    assert_eq!(refreshed.items.len(), 2);
    assert!(
        refreshed
            .items
            .iter()
            .any(|item| item.title == "GUI 新任务")
    );

    // 完成 → 再次增量刷新，done 计数前进。
    let id = refreshed
        .items
        .iter()
        .find(|item| item.title == "GUI 新任务")
        .expect("new task")
        .id
        .clone();
    gui.complete(&id).expect("complete");
    let (head, events) = gui.after(refreshed.rev).expect("events 2");
    assert!(events.iter().any(|event| event["name"] == "task.completed"));
    let after_done = gui.snapshot().expect("snapshot after done");
    assert_eq!(after_done.rev, head);
    assert_eq!(after_done.stats["done"], json!(1));
}
