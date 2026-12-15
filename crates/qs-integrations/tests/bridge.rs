//! 本机 CLI 桥接的端到端测试：用临时假脚本（chmod +x 的 sh）跑通 pull adapter。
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
fn pif_poll_runs_script_and_maps_items() {
    let temp = TempDir::new();
    let script = temp.script(
        "pif.sh",
        r#"#!/bin/sh
case "$*" in
  *"--json"*) ;;
  *) echo "missing --json: $*" >&2; exit 2 ;;
esac
cat <<'JSON'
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
JSON
"#,
    );
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&script),
        "state": "all",
        "limit": 10,
        "timeout_ms": 5000
    });
    let batch = adapter_for("aws.pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect("poll");
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].external_id, "PIF202612090001");
    assert_eq!(batch.items[0].actor.as_deref(), Some("张三"));

    // 0 条也是成功。
    let empty = temp.script(
        "pif_empty.sh",
        "#!/bin/sh\nprintf '{\"command\":\"pif\",\"count\":0,\"items\":[]}'\n",
    );
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&empty),
        "limit": 10,
        "timeout_ms": 5000
    });
    let batch = adapter_for("aws.pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect("empty poll");
    assert!(batch.items.is_empty());
    assert!(batch.dropped.is_empty());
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
cat <<'JSON'
{"code":0,"msg":"","data":{"sheets":[
  {"id":1,"name":"待办","sheet_type":"xlEtDataBaseSheet","fields":[{"id":"B","name":"标题"}]},
  {"id":2,"name":"说明","sheet_type":"xlEtFlexPaperSheet"}
]}}
JSON
  exit 0
fi
if [ "$2" = "record" ]; then
cat <<'JSON'
{"code":0,"msg":"","data":{"records":[
  {"id":"r1","fields":"{\"标题\":\"写周报\",\"截止时间\":\"2026-12-12 18:00:00\",\"状态\":\"未开始\"}"},
  {"id":"r2","fields":"{\"标题\":\"\",\"截止时间\":\"2026-12-13\"}"}
]}}
JSON
  exit 0
fi
echo "unexpected args: $*" >&2
exit 2
"#,
    );
    let config = json!({
        "wps_cli": as_str(&cli),
        "python": "sh",
        "wps_resolve_script": as_str(&resolve),
        "link": "https://365.kdocs.cn/l/fake",
        "sheet": "",
        "title_column": "标题",
        "due_column": "截止时间",
        "status_column": "状态",
        "limit": 10,
        "timeout_ms": 5000
    });
    let batch = adapter_for("wps.sheet")
        .expect("adapter")
        .poll(&config, None, None)
        .expect("poll");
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
fn pif_refresh_reads_history_and_marks_handled_as_closed() {
    let temp = TempDir::new();
    let script = temp.script(
        "pif_history.sh",
        r#"#!/bin/sh
case "$*" in
  *"--history"*) ;;
  *) echo "missing --history: $*" >&2; exit 2 ;;
esac
cat <<'JSON'
{"command":"pif","count":1,"items":[{
  "pif_no":"PIF202612460091",
  "title":"(协同)(处理)PIF202612460091-[2026-12-15]-形状规则不生效-示例客户",
  "state":"read",
  "app_id":"com.crmpaas.apps.service",
  "process_inst_id":"A011de",
  "form_open_url":"https://example.com/form/open?id=1",
  "fields":{"案件状态":"Proof","最近更新":"2026-12-15 11:05:08"},
  "opinions":[],
  "files":[]
}]}
JSON
"#,
    );
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&script),
        "timeout_ms": 5000
    });
    let adapter = adapter_for("aws.pif").expect("adapter");
    let items = adapter
        .refresh(&config, None, &["PIF202612460091".to_owned()])
        .expect("refresh");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].external_id, "PIF202612460091");
    assert_eq!(items[0].state.as_deref(), Some("closed"));
    assert_eq!(items[0].status.as_deref(), Some("Proof"));
    assert_eq!(items[0].title, "形状规则不生效-示例客户");
    assert!(
        adapter
            .refresh(&config, None, &[])
            .expect("empty refresh")
            .is_empty()
    );
}

#[test]
fn command_failures_map_to_failure_kinds() {
    let temp = TempDir::new();
    let auth = temp.script(
        "auth.sh",
        "#!/bin/sh\necho '需重新登录：sid 过期' >&2\nexit 3\n",
    );
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&auth),
        "timeout_ms": 5000
    });
    let error = adapter_for("aws.pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("auth");
    assert_eq!(error.kind, qs_integrations::FailureKind::NeedsAuth);

    let slow = temp.script("slow.sh", "#!/bin/sh\nsleep 2\necho '{}'\n");
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&slow),
        "timeout_ms": 100
    });
    let error = adapter_for("aws.pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("timeout");
    assert_eq!(error.kind, qs_integrations::FailureKind::Retryable);

    let invalid = temp.script("invalid.sh", "#!/bin/sh\necho 'not json'\n");
    let config = json!({
        "python": "sh",
        "aws_pif_script": as_str(&invalid),
        "timeout_ms": 5000
    });
    let error = adapter_for("aws.pif")
        .expect("adapter")
        .poll(&config, None, None)
        .expect_err("invalid json");
    assert_eq!(error.kind, qs_integrations::FailureKind::Config);
}
