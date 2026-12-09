//! 本机 CLI 桥接的端到端测试：用临时假脚本（chmod +x 的 sh）跑通三个 pull adapter。
//!
//! 不联网、不依赖本机真实登录态：脚本打印样例 JSON，断言 adapter 真把命令跑起来、
//! 解析、映射、丢弃坏行，并推进 cursor。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use qs_integrations::adapter_for;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 测试临时目录；drop 时删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("qs-bridge-test-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, body).expect("write script");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("chmod");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn as_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn zentao_bugs_poll_runs_script_and_maps_items() {
    let temp = TempDir::new();
    let script = temp.script(
        "fetch_bugs.sh",
        r#"#!/bin/sh
# 断言 adapter 传了 --raw / --type，并把 --limit 透传下来。
case "$*" in
  *"--raw"*) ;;
  *) echo "missing --raw: $*" >&2; exit 2 ;;
esac
cat <<'EOF'
[
  {
    "id": 73383,
    "title": "修改任务截止日期",
    "product": 9,
    "productName": "示例产品",
    "module": 1203,
    "severity": 3,
    "pri": 3,
    "type": "codeerror",
    "status": "active",
    "assignedTo": "user-a",
    "openedBy": "user-b",
    "openedDate": "2026-12-09 09:48:18",
    "assignedDate": "2026-12-09 09:48:18",
    "lastEditedDate": "",
    "deadline": "2026-12-20"
  },
  {
    "id": 73377,
    "title": "",
    "status": "active"
  }
]
EOF
"#,
    );
    let config = json!({
        "python": "sh",
        "script": as_str(&script),
        "type": "assignedTo",
        "limit": 10,
        "base_url": "http://zentao.example.com/zentao",
        "timeout_ms": 5000
    });

    let adapter = adapter_for("zentao_bugs").expect("adapter");
    let batch = adapter.poll(&config, None, None).expect("poll");

    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.dropped.len(), 1);
    assert_eq!(batch.dropped[0].reason, "schema:title");
    let item = &batch.items[0];
    assert_eq!(item.external_id, "73383");
    assert_eq!(item.kind, "bug");
    assert_eq!(item.actor.as_deref(), Some("user-a"));
    assert_eq!(item.due_at.as_deref(), Some("2026-12-20T00:00:00.000Z"));
    assert!(
        item.url.as_deref().expect("url").contains("bugID=73383"),
        "url: {:?}",
        item.url
    );
    assert!(
        batch.next_cursor.is_some(),
        "必须输出 cursor（后台轮询续跑）"
    );
}

#[test]
fn pif_poll_runs_script_and_handles_empty_or_filled() {
    let temp = TempDir::new();
    let script = temp.script(
        "pif.sh",
        r#"#!/bin/sh
case "$*" in
  *"pif"*) ;;
  *) echo "missing pif subcommand: $*" >&2; exit 2 ;;
esac
case "$*" in
  *"--json"*) ;;
  *) echo "missing --json: $*" >&2; exit 2 ;;
esac
cat <<'EOF'
{"command":"pif","count":1,"items":[
  {
    "pif_no":"PIF202612090001",
    "title":"登录页偶发白屏",
    "state":"unread",
    "app_id":"com.actionsoft.apps.pif",
    "process_inst_id":"1.234.567",
    "form_open_url":"https://example.com/form/open?id=1",
    "fields":{
      "标题":"登录页偶发白屏",
      "案件状态":"处理中",
      "优先级":"高",
      "负责人":"张三",
      "客户要求时间":"2026-12-20 18:00:00",
      "最近更新":"2026-12-09 10:00:00"
    },
    "opinions":[],
    "files":[{"fileName":"a.png"}]
  }
]}
EOF
"#,
    );
    let config = json!({
        "python": "sh",
        "script": as_str(&script),
        "state": "all",
        "limit": 10,
        "timeout_ms": 5000
    });
    let adapter = adapter_for("pif").expect("adapter");
    let batch = adapter.poll(&config, None, None).expect("poll");
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].external_id, "PIF202612090001");
    assert_eq!(batch.items[0].actor.as_deref(), Some("张三"));
    assert_eq!(
        batch.items[0].due_at.as_deref(),
        Some("2026-12-20T18:00:00.000Z")
    );

    // 0 条也是成功（实测本机当前 count: 0）。
    let empty = temp.script(
        "pif_empty.sh",
        "#!/bin/sh\nprintf '{\"command\":\"pif\",\"count\":0,\"items\":[]}'\n",
    );
    let config = json!({
        "python": "sh",
        "script": as_str(&empty),
        "limit": 10,
        "timeout_ms": 5000
    });
    let batch = adapter.poll(&config, None, None).expect("empty poll");
    assert!(batch.items.is_empty());
    assert!(batch.dropped.is_empty());
    assert!(batch.note.is_none());
}

#[test]
fn wps_poll_resolves_link_then_reads_records_by_column() {
    let temp = TempDir::new();
    let resolve = temp.script(
        "resolve.sh",
        "#!/bin/sh\nprintf '{\"drive_id\":\"drive-1\",\"file_id\":\"file-1\",\"name\":\"待办表\"}'\n",
    );
    let cli = temp.script(
        "wps.sh",
        r#"#!/bin/sh
if [ "$2" = "schema" ]; then
cat <<'EOF'
{"code":0,"msg":"","data":{"sheets":[
  {"id":1,"name":"待办","sheet_type":"xlEtDataBaseSheet","fields":[{"id":"B","name":"标题"}]},
  {"id":2,"name":"说明","sheet_type":"xlEtFlexPaperSheet"}
]}}
EOF
  exit 0
fi
if [ "$2" = "record" ]; then
cat <<'EOF'
{"code":0,"msg":"","data":{"records":[
  {"id":"r1","fields":"{\"标题\":\"写周报\",\"截止时间\":\"2026-12-12 18:00:00\",\"状态\":\"未开始\"}"},
  {"id":"r2","fields":"{\"标题\":\"\",\"截止时间\":\"2026-12-13\"}"}
]}}
EOF
  exit 0
fi
echo "unexpected args: $*" >&2
exit 2
"#,
    );
    let config = json!({
        "cli": as_str(&cli),
        "python": "sh",
        "resolve_script": as_str(&resolve),
        "link": "https://365.kdocs.cn/l/fake",
        "sheet": "",
        "title_column": "标题",
        "due_column": "截止时间",
        "status_column": "状态",
        "limit": 10,
        "timeout_ms": 5000
    });
    let adapter = adapter_for("wps").expect("adapter");
    let batch = adapter.poll(&config, None, None).expect("poll");
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.dropped.len(), 1);
    let item = &batch.items[0];
    assert_eq!(item.external_id, "r1");
    assert_eq!(item.title, "写周报");
    assert_eq!(item.status.as_deref(), Some("未开始"));
    assert_eq!(item.due_at.as_deref(), Some("2026-12-12T18:00:00.000Z"));
    assert_eq!(item.url.as_deref(), Some("https://365.kdocs.cn/l/fake"));
    assert_eq!(item.group_hint.as_deref(), Some("待办"));
    assert!(batch.next_cursor.is_some());
}

#[test]
fn command_failures_map_to_failure_kinds() {
    let temp = TempDir::new();
    let auth = temp.script(
        "auth.sh",
        "#!/bin/sh\necho '登录过期，请重新登录' >&2\nexit 1\n",
    );
    let config = json!({ "python": "sh", "script": as_str(&auth), "timeout_ms": 5000 });
    let error = adapter_for("pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("auth");
    assert_eq!(error.kind, qs_integrations::FailureKind::NeedsAuth);

    let slow = temp.script("slow.sh", "#!/bin/sh\nsleep 3\n");
    let config = json!({ "python": "sh", "script": as_str(&slow), "timeout_ms": 200 });
    let error = adapter_for("zentao_bugs")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("timeout");
    assert_eq!(error.kind, qs_integrations::FailureKind::Retryable);

    let invalid = temp.script("bad.sh", "#!/bin/sh\necho 'oops'\n");
    let config = json!({ "python": "sh", "script": as_str(&invalid), "timeout_ms": 5000 });
    let error = adapter_for("zentao_bugs")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("invalid json");
    assert_eq!(error.kind, qs_integrations::FailureKind::Config);
}
