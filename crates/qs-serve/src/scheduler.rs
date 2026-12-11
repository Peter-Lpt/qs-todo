//! 后台自动拉取调度（ADR-0016 §5）：间隔从 local.db 的 `serve_settings` 每次循环重读。
//!
//! 语义保持旧 `spawn_poller` 不变：只轮询 enabled、kind 有 adapter、且已有 cursor 的源；
//! 单次失败只写 status + 打日志，不 panic，等下一轮。
//!
//! 热生效：关闭（0）时固定 5s 醒一次等待开启；开启时最多每 5s 醒一次重新读设置，
//! 所以 GUI 改完间隔/开关最多 5s 内按新值工作（不必重启 serve）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use qs_store::Db;
use qs_store::settings;

use crate::poller;

/// 关闭自动拉取时的等待时间（也是两次设置检查的最大间隔）。
const IDLE_WAIT: Duration = Duration::from_secs(5);
/// 读设置失败的兜底等待。
const RETRY_WAIT: Duration = Duration::from_secs(5);

/// 常驻线程的停止标志（进程生命周期内永不置位；测试用 `run` 自带标志）。
static NEVER_STOP: AtomicBool = AtomicBool::new(false);

/// 起后台轮询线程：数据库连不上时每 5s 重试，连上后进入调度循环。
pub fn spawn(data_dir: PathBuf) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (db, local) = loop {
            match (
                Db::open(data_dir.join("qs.db")),
                Db::open(data_dir.join("local.db")),
            ) {
                (Ok(db), Ok(local)) => break (db, local),
                (Err(error), _) | (_, Err(error)) => {
                    eprintln!(
                        "qs-serve: poller 打开数据库失败（{error}），{}s 后重试",
                        RETRY_WAIT.as_secs()
                    );
                    std::thread::sleep(RETRY_WAIT);
                }
            }
        };
        run(&db, &local, &data_dir, &NEVER_STOP);
    })
}

/// 调度循环（测试可直接调用；`stop` 置位后尽快返回）。
pub fn run(db: &Db, local: &Db, data_dir: &Path, stop: &AtomicBool) {
    let mut applied: Option<i64> = None;
    let mut elapsed = Duration::ZERO;
    while !stop.load(Ordering::Relaxed) {
        // 每轮都重读：GUI PATCH 后无需重启即可换间隔。
        let seconds = match settings::get(local) {
            Ok(settings) => settings.poll_interval_seconds,
            Err(error) => {
                eprintln!(
                    "qs-serve: poller 读设置失败（{error}），{}s 后重试",
                    RETRY_WAIT.as_secs()
                );
                sleep_unless_stopped(RETRY_WAIT, stop);
                continue;
            }
        };
        if applied != Some(seconds) {
            // 间隔变化（含开关）从零计时，避免旧间隔的等待时间串到新值上。
            applied = Some(seconds);
            elapsed = Duration::ZERO;
            if seconds == 0 {
                eprintln!("qs-serve: 自动拉取关闭（poll_interval_seconds=0）");
            } else {
                eprintln!("qs-serve: 自动拉取间隔 {seconds}s");
            }
        }
        if seconds == 0 {
            sleep_unless_stopped(IDLE_WAIT, stop);
            elapsed = Duration::ZERO;
            continue;
        }

        let interval = Duration::from_secs(seconds.max(0) as u64);
        if elapsed >= interval {
            for (id, result) in poller::poll_enabled_once(db, local, data_dir) {
                match result {
                    Ok(summary) => eprintln!(
                        "qs-serve: poll {id}: polled {} ingested {} dropped {}",
                        summary["polled"], summary["ingested"], summary["dropped"]
                    ),
                    Err(error) => {
                        eprintln!(
                            "qs-serve: poll {id} failed: {}",
                            error.into_qs_error().message
                        )
                    }
                }
            }
            elapsed = Duration::ZERO;
            continue;
        }

        // 分段睡：最长 5s 醒一次，让开关/间隔改动能及时生效。
        let slice = (interval - elapsed).min(IDLE_WAIT);
        if sleep_unless_stopped(slice, stop) {
            elapsed += slice;
        }
    }
}

/// 睡 `wait`，`stop` 提前置位则立即返回 `false`。
fn sleep_unless_stopped(wait: Duration, stop: &AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < wait {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let slice = (wait - slept).min(step);
        std::thread::sleep(slice);
        slept += slice;
    }
    true
}

/// 回收站清理的间隔（ADR-0018：保留 30 天，删掉的是软删任务本身，事件流保留）。
const TRASH_SWEEP: Duration = Duration::from_secs(3600);

/// 起回收站清理线程：启动先跑一次，之后每小时一次；失败只打日志，不影响 serve。
pub fn spawn_trash_sweeper(data_dir: PathBuf) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        loop {
            match Db::open(data_dir.join("qs.db")) {
                Ok(db) => match qs_store::mutation::purge_expired_trash(&db) {
                    Ok(0) => {}
                    Ok(removed) => eprintln!(
                        "qs-serve: 回收站清理 {removed} 条（保留 {} 天）",
                        qs_store::mutation::TRASH_KEEP_DAYS
                    ),
                    Err(error) => eprintln!("qs-serve: 回收站清理失败（{error}）"),
                },
                Err(error) => eprintln!("qs-serve: 回收站清理打不开数据库（{error}）"),
            }
            // 对账审计保留 90 天（独立于任务回收站）。
            if let Ok(db) = Db::open(data_dir.join("qs.db"))
                && let Err(error) = qs_store::reconcile::purge_older_than(&db, 90)
            {
                eprintln!("qs-serve: 对账审计清理失败（{error}）");
            }
            std::thread::sleep(TRASH_SWEEP);
        }
    })
}
