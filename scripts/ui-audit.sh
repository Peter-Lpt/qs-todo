#!/usr/bin/env bash
# UI 审计测试：真进程起服务 + 种子数据 → 开 qs-app 窗口 →
# 窗口截图 + 应用自报 JSON（帧数/在线/条目/rev）→ 断言并输出截图路径。
#
# 用法: bash scripts/ui-audit.sh
# 产物: target/ui-audit/ui-audit.png（给人和 agent 看的效果反馈）
# 退出码: 0 通过；1 断言失败；2 环境不满足（非 macOS / 已有 qs-app 在跑）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
OUT="$ROOT/target/ui-audit"
PORT="${QS_AUDIT_PORT:-8790}"
DATA="$(mktemp -d "${TMPDIR:-/tmp}/qs-ui-audit.XXXXXX")"
APP_PID=""
SERVE_PID=""
LOG="$OUT/ui-audit.log"

cleanup() {
  [[ -n "$APP_PID" ]] && kill "$APP_PID" 2>/dev/null || true
  [[ -n "$SERVE_PID" ]] && kill "$SERVE_PID" 2>/dev/null || true
  rm -rf "$DATA"
}
trap cleanup EXIT

mkdir -p "$OUT"
: > "$LOG"

# OCR 对冒号/空格/项目符号不稳定：断言前把两侧的空白与标点去掉再比对。
ocr_has() { # $1=OCR 文件 $2=期望文本
  python3 - "$1" "$2" <<'PY'
import re, sys
ocr = open(sys.argv[1], encoding="utf-8", errors="replace").read()
want = sys.argv[2]
norm = lambda text: re.sub(r"[\s:：•·.．]", "", text)
sys.exit(0 if norm(want) in norm(ocr) else 1)
PY
}
ocr_lacks() { # $1=OCR 文件 $2=不应出现的文本（悬浮窗范围过滤用）
  python3 - "$1" "$2" <<'PY'
import re, sys
ocr = open(sys.argv[1], encoding="utf-8", errors="replace").read()
unwanted = sys.argv[2]
norm = lambda text: re.sub(r"[\s:：•·.．]", "", text)
sys.exit(1 if norm(unwanted) in norm(ocr) else 0)
PY
}

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "ui-audit: 仅支持 macOS（需要 screencapture/CGWindow）" >&2
  exit 2
fi
if pgrep -f 'target/debug/qs-app' >/dev/null 2>&1; then
  echo "ui-audit: 已有 qs-app 在运行，先退出它，避免截错窗口" >&2
  exit 2
fi
if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1; then
  echo "ui-audit: 端口 $PORT 被占用，用 QS_AUDIT_PORT 换一个" >&2
  exit 2
fi

echo "== ui-audit: build =="
cargo build -q -p qs-serve -p qs-app -p qs-cli

echo "== ui-audit: start serve on 127.0.0.1:$PORT (data=$DATA) =="
QS_DATA_DIR="$DATA" QS_ADDR="127.0.0.1:$PORT" ./target/debug/qs-serve >>"$LOG" 2>&1 &
SERVE_PID=$!
for _ in $(seq 1 40); do
  curl -sf -m 1 "http://127.0.0.1:$PORT/v1/health" >/dev/null 2>&1 && break
  sleep 0.1
done
curl -sf -m 1 "http://127.0.0.1:$PORT/v1/health" >/dev/null || { echo "ui-audit: serve 未就绪" >&2; tail -20 "$LOG" >&2; exit 1; }

echo "== ui-audit: seed =="
QS="QS_SERVER=http://127.0.0.1:$PORT"
add_task() { env QS_SERVER="http://127.0.0.1:$PORT" ./target/debug/qs task add "$@" | head -1; }
add_task 写周报 priority=P1 due_at="$(date -u -v+1d '+%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || date -u '+%Y-%m-%dT%H:%M:%SZ')"
add_task 改标题 priority=P3
add_task 已经完成的任务 >/dev/null
task_id_by_title() {
  curl -sf "http://127.0.0.1:$PORT/v1/views/tasks?limit=100" \
    | python3 -c 'import sys,json; d=json.load(sys.stdin); print(next((i["id"] for i in d["items"] if i["title"]==sys.argv[1]), ""))' "$1"
}
DONE_ID="$(task_id_by_title 已经完成的任务)"
[[ -n "$DONE_ID" ]] && env QS_SERVER="http://127.0.0.1:$PORT" ./target/debug/qs task done id="$DONE_ID" >/dev/null
EXEC_ID="$(task_id_by_title 写周报)"
[[ -n "$EXEC_ID" ]] && env QS_SERVER="http://127.0.0.1:$PORT" ./target/debug/qs session attach task_id="$EXEC_ID" session_id=audit-session runner=claude >/dev/null

# 来源/标签/原文种子：禅道来源 + bug 编号 + 原文链接 + 标签 + 工作分组（悬浮窗范围过滤用）。
TOMORROW="$(date -u -v+1d '+%Y-%m-%dT%H:%M:%SZ' 2>/dev/null || date -u '+%Y-%m-%dT%H:%M:%SZ')"
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/commands/task.add" \
  -H 'content-type: application/json' \
  -d "{\"args\":{\"title\":\"禅道登录修复\",\"priority\":\"P1\",\"due_at\":\"$TOMORROW\",\"group_id\":\"work\",\"tags\":[\"bug\",\"登录\"],\"source_id\":\"zentao_bugs:mine\",\"external_id\":\"7788\",\"url\":\"https://zentao.example.com/bug-view-7788.html\"}}" >/dev/null
curl -sf -m 2 "http://127.0.0.1:$PORT/v1/views/tasks?limit=100&fields=id%2Ctitle%2Ctags%2Cexternal_id%2Curl" \
  | grep -q '7788' || { echo "ui-audit: 来源/标签种子失败" >&2; exit 1; }

echo "== ui-audit: launch app =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=4 \
  ./target/debug/qs-app >"$OUT/app-stdout.log" 2>"$OUT/app-stderr.log" &
APP_PID=$!

WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到 qs-app 窗口" >&2
  cat "$OUT/app-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
echo "window: id=$WINDOW_ID size=${WIDTH}x${HEIGHT}"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit.png"
[[ -s "$OUT/ui-audit.png" ]] || { echo "ui-audit: 截图失败" >&2; exit 1; }

echo "== ui-audit: wait app self-report =="
set +e
wait "$APP_PID"
APP_CODE=$?
set -e
APP_PID=""
AUDIT_JSON="$(grep -m1 '^{' "$OUT/app-stdout.log" || true)"
echo "audit: ${AUDIT_JSON:-<none>}"
[[ -n "$AUDIT_JSON" ]] || { echo "ui-audit: 应用没输出审计 JSON" >&2; cat "$OUT/app-stderr.log" >&2; exit 1; }

python3 - "$AUDIT_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("GUI 未连上服务（online=false）")
if report.get("frames", 0) < 2:
    problems.append(f"帧数过少: {report.get('frames')}")
if not (2 <= report.get("items", -1) <= 4):
    problems.append(f"列表条目异常: {report.get('items')}（期望 3）")
if report.get("rev", 0) < 3:
    problems.append(f"rev 未推进: {report.get('rev')}")
if problems:
    print("ui-audit FAIL:", "; ".join(problems))
    sys.exit(1)
print("ui-audit PASS: frames=%s items=%s rev=%s" % (report["frames"], report["items"], report["rev"]))
PY

# 截图不是空白：宽高与窗口一致，且 PNG 有实际像素内容。
python3 - "$OUT/ui-audit.png" "$WIDTH" "$HEIGHT" <<'PY'
import struct, sys, zlib
path, width, height = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
data = open(path, "rb").read()
if not data.startswith(b"\x89PNG\r\n\x1a\n"):
    print("ui-audit FAIL: 不是 PNG"); sys.exit(1)
w, h = struct.unpack(">II", data[16:24])
if w < width * 0.8 or h < height * 0.8:
    print(f"ui-audit FAIL: 截图尺寸 {w}x{h} 与窗口 {width}x{height} 不符"); sys.exit(1)
print(f"ui-audit screenshot: {path} ({w}x{h}, {len(data)} bytes)")
PY
echo "== ui-audit: OCR assert =="
OCR="$OUT/ui-audit.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit.png" > "$OCR" 2>"$OUT/ocr-stderr.log" || {
  echo "ui-audit: OCR 失败" >&2; cat "$OUT/ocr-stderr.log" >&2; exit 1;
}
# 「已经完成的任务」这一组在列表改成按标签分组后没了，改断言常驻的快速添加行与未分类组头。
for expected in "QS-TODO" "写周报" "改标题" "添加待办" "禅道登录修复" "#7788" "bug"; do
  if ! ocr_has "$OCR" "$expected"; then
    echo "ui-audit FAIL: 截图里识别不到「$expected」" >&2
    cat "$OCR" >&2
    exit 1
  fi
done
echo "ui-audit OCR OK: $(wc -l < "$OCR" | tr -d ' ') 行文本，标题全部可见"

echo "== ui-audit: detail drawer (QS_UI_AUDIT_DEMO_DETAIL=1) =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_DEMO_DETAIL=1 \
  ./target/debug/qs-app >"$OUT/app-detail-stdout.log" 2>"$OUT/app-detail-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到详情抽屉窗口" >&2
  cat "$OUT/app-detail-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-detail.png"
[[ -s "$OUT/ui-audit-detail.png" ]] || { echo "ui-audit: 详情抽屉截图失败" >&2; exit 1; }
set +e
wait "$APP_PID"
set -e
APP_PID=""
DETAIL_JSON="$(grep -m1 '^{' "$OUT/app-detail-stdout.log" || true)"
echo "audit-detail: ${DETAIL_JSON:-<none>}"
[[ -n "$DETAIL_JSON" ]] || { echo "ui-audit: 详情抽屉没输出审计 JSON" >&2; cat "$OUT/app-detail-stderr.log" >&2; exit 1; }
python3 - "$DETAIL_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("详情抽屉 GUI 未连上服务")
if report.get("page") != "today":
    problems.append(f"页面不是 today: {report.get('page')}")
if not report.get("detail"):
    problems.append("详情抽屉未打开（detail=false）")
if problems:
    print("ui-audit FAIL:", "; ".join(problems)); sys.exit(1)
print("ui-audit detail PASS: page=%s detail=%s" % (report["page"], report["detail"]))
PY
OCR_DETAIL="$OUT/ui-audit-detail.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-detail.png" > "$OCR_DETAIL" 2>"$OUT/ocr-detail-stderr.log" || {
  echo "ui-audit: 详情抽屉 OCR 失败" >&2; cat "$OUT/ocr-detail-stderr.log" >&2; exit 1;
}
for expected in "待办详情" "标题" "分组" "标签" "描述"; do
  if ! ocr_has "$OCR_DETAIL" "$expected"; then
    echo "ui-audit FAIL: 详情抽屉识别不到「$expected」" >&2; cat "$OCR_DETAIL" >&2; exit 1
  fi
done
echo "ui-audit detail OCR OK: $(wc -l < "$OCR_DETAIL" | tr -d ' ') 行文本"

echo "== ui-audit: seed integration + settings page =="
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/sources" \
  -H 'content-type: application/json' \
  -d '{"id":"script:todoist","kind":"push","name":"Todoist 导入","config_schema":{"type":"object","properties":{"project":{"type":"string","enum":["inbox","work"]},"token":{"type":"string","x-secret":true}},"required":["project","token"]},"config":{"project":"inbox"},"credentials":{"token":"audit-token-123"},"enabled":true}' >/dev/null
curl -sf -m 2 "http://127.0.0.1:$PORT/v1/sources" | grep -q 'script:todoist' || { echo "ui-audit: 集成种子失败" >&2; exit 1; }

# 触发链种子：一条触发器 + 收件箱两条 + 触发一次（产生日志/派发）+ 一条分诊记录。
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/triggers" \
  -H 'content-type: application/json' \
  -d '{"name":"禅道 P0 自动派发","when":{"source":"zentao","conditions":[{"field":"title","op":"contains","value":"缺陷"}]},"then":{"action":"dispatch","plan_template":{"title":"{{item.title}}","runner":"dsh","repo":"qs-todo","brief":"修复 {{item.title}}","auto_complete_task":true}},"cooldown_s":600,"max_per_batch":5}' >/dev/null
TRIGGER_ID="$(curl -sf -m 2 "http://127.0.0.1:$PORT/v1/triggers?limit=10" | python3 -c 'import sys,json; d=json.load(sys.stdin); print(next((i["id"] for i in d["items"] if i["name"]=="禅道 P0 自动派发"), ""))')"
[[ -n "$TRIGGER_ID" ]] || { echo "ui-audit: 触发器种子失败" >&2; exit 1; }
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/ingest" -H 'content-type: application/json' \
  -d '{"mutation_id":"01930f00-0000-7000-8000-00000000a001","source":"script:todoist","items":[{"external_id":"audit-bug-1","kind":"bug","title":"登录页 500","summary":"线上缺陷：登录报错","url":"https://example.com/bug/1","received_at":"2026-12-08T16:00:00Z"},{"external_id":"audit-bug-2","kind":"bug","title":"导出超时","summary":"导出 3 分钟未返回","url":"https://example.com/bug/2","received_at":"2026-12-08T15:00:00Z"}]}' >/dev/null
read -r ITEM1 ITEM2 <<<"$(curl -sf -m 2 "http://127.0.0.1:$PORT/v1/views/inbox?limit=10" | python3 -c 'import sys,json; d=json.load(sys.stdin); ids=[i["id"] for i in d["items"]]; ids+=["",""]; print(ids[0], ids[1])')"
[[ -n "$ITEM1" ]] || { echo "ui-audit: 收件箱种子失败" >&2; exit 1; }
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/mutations" -H 'content-type: application/json' \
  -d "{\"mutation_id\":\"01930f00-0000-7000-8000-00000000a002\",\"ops\":[{\"op\":\"trigger.fire\",\"trigger_id\":\"$TRIGGER_ID\",\"item_ids\":[\"$ITEM1\"]}]}" >/dev/null
curl -sf -m 2 -X POST "http://127.0.0.1:$PORT/v1/triage" -H 'content-type: application/json' \
  -d "{\"item_id\":\"$ITEM2\",\"state\":\"other\",\"note\":\"等产品确认\"}" >/dev/null

QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_PAGE=settings \
  ./target/debug/qs-app >"$OUT/app-settings-stdout.log" 2>"$OUT/app-settings-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到设置页窗口" >&2
  cat "$OUT/app-settings-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-settings.png"
[[ -s "$OUT/ui-audit-settings.png" ]] || { echo "ui-audit: 设置页截图失败" >&2; exit 1; }

set +e
wait "$APP_PID"
set -e
APP_PID=""
SETTINGS_JSON="$(grep -m1 '^{' "$OUT/app-settings-stdout.log" || true)"
echo "audit-settings: ${SETTINGS_JSON:-<none>}"
[[ -n "$SETTINGS_JSON" ]] || { echo "ui-audit: 设置页没输出审计 JSON" >&2; cat "$OUT/app-settings-stderr.log" >&2; exit 1; }
python3 - "$SETTINGS_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("设置页 GUI 未连上服务（online=false）")
if report.get("page") != "settings":
    problems.append(f"页面不是 settings: {report.get('page')}")
if report.get("sources", 0) < 1:
    problems.append(f"注册表条目未加载: {report.get('sources')}")
if problems:
    print("ui-audit FAIL:", "; ".join(problems))
    sys.exit(1)
print("ui-audit settings PASS: page=%s sources=%s" % (report["page"], report["sources"]))
PY

OCR2="$OUT/ui-audit-settings.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-settings.png" > "$OCR2" 2>"$OUT/ocr-settings-stderr.log" || {
  echo "ui-audit: 设置页 OCR 失败" >&2; cat "$OUT/ocr-settings-stderr.log" >&2; exit 1;
}
for expected in "设置" "通用" "跟随系统" "默认优先级" "默认截止" "悬浮窗数据范围" "Dock" "数据"; do
  if ! ocr_has "$OCR2" "$expected"; then
    echo "ui-audit FAIL: 设置页识别不到「$expected」" >&2
    cat "$OCR2" >&2
    exit 1
  fi
done
echo "ui-audit settings OCR OK: $(wc -l < "$OCR2" | tr -d ' ') 行文本"

echo "== ui-audit: settings integrations section =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_PAGE=settings QS_UI_AUDIT_SECTION=integrations \
  ./target/debug/qs-app >"$OUT/app-settings-integrations-stdout.log" 2>"$OUT/app-settings-integrations-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到集成设置分区窗口" >&2
  cat "$OUT/app-settings-integrations-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-settings-integrations.png"
[[ -s "$OUT/ui-audit-settings-integrations.png" ]] || { echo "ui-audit: 集成设置分区截图失败" >&2; exit 1; }
set +e
wait "$APP_PID"
set -e
APP_PID=""
INTEGRATIONS_JSON="$(grep -m1 '^{' "$OUT/app-settings-integrations-stdout.log" || true)"
echo "audit-settings-integrations: ${INTEGRATIONS_JSON:-<none>}"
[[ -n "$INTEGRATIONS_JSON" ]] || { echo "ui-audit: 集成设置分区没输出审计 JSON" >&2; cat "$OUT/app-settings-integrations-stderr.log" >&2; exit 1; }
OCR_INTEGRATIONS="$OUT/ui-audit-settings-integrations.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-settings-integrations.png" > "$OCR_INTEGRATIONS" 2>"$OUT/ocr-integrations-stderr.log" || {
  echo "ui-audit: 集成设置分区 OCR 失败" >&2; cat "$OUT/ocr-integrations-stderr.log" >&2; exit 1;
}
# 源卡片上的「测试连接 / 编辑」是图标按钮（文字只在 tooltip 里，OCR 拍不到），
# 这里断言的是真正渲染出来的文案：通用配置区、自动拉取、集成源表头与新建按钮。
for expected in "集成设置" "自动拉取" "通用配置" "集成源" "新建集成"; do
  if ! ocr_has "$OCR_INTEGRATIONS" "$expected"; then
    echo "ui-audit FAIL: 集成设置分区识别不到「$expected」" >&2; cat "$OCR_INTEGRATIONS" >&2; exit 1
  fi
done
echo "ui-audit integrations OCR OK: $(wc -l < "$OCR_INTEGRATIONS" | tr -d ' ') 行文本"

echo "== ui-audit: settings triggers section =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_PAGE=settings QS_UI_AUDIT_SECTION=triggers \
  ./target/debug/qs-app >"$OUT/app-settings-triggers-stdout.log" 2>"$OUT/app-settings-triggers-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到触发器分区窗口" >&2
  cat "$OUT/app-settings-triggers-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-settings-triggers.png"
[[ -s "$OUT/ui-audit-settings-triggers.png" ]] || { echo "ui-audit: 触发器分区截图失败" >&2; exit 1; }
set +e
wait "$APP_PID"
set -e
APP_PID=""
TRIGGERS_JSON="$(grep -m1 '^{' "$OUT/app-settings-triggers-stdout.log" || true)"
echo "audit-settings-triggers: ${TRIGGERS_JSON:-<none>}"
[[ -n "$TRIGGERS_JSON" ]] || { echo "ui-audit: 触发器分区没输出审计 JSON" >&2; cat "$OUT/app-settings-triggers-stderr.log" >&2; exit 1; }
python3 - "$TRIGGERS_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("触发器分区 GUI 未连上服务")
if report.get("page") != "settings":
    problems.append(f"页面不是 settings: {report.get('page')}")
if report.get("triggers", 0) < 1:
    problems.append(f"触发器未加载: {report.get('triggers')}")
if problems:
    print("ui-audit FAIL:", "; ".join(problems)); sys.exit(1)
print("ui-audit triggers PASS: page=%s triggers=%s" % (report["page"], report["triggers"]))
PY
OCR_TRIGGERS="$OUT/ui-audit-settings-triggers.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-settings-triggers.png" > "$OCR_TRIGGERS" 2>"$OUT/ocr-triggers-stderr.log" || {
  echo "ui-audit: 触发器分区 OCR 失败" >&2; cat "$OUT/ocr-triggers-stderr.log" >&2; exit 1;
}
for expected in "触发器" "禅道" "自动派发" "试运行" "新建触发器" "规则命中后写日志"; do
  if ! ocr_has "$OCR_TRIGGERS" "$expected"; then
    echo "ui-audit FAIL: 触发器分区识别不到「$expected」" >&2; cat "$OCR_TRIGGERS" >&2; exit 1
  fi
done
echo "ui-audit triggers OCR OK: $(wc -l < "$OCR_TRIGGERS" | tr -d ' ') 行文本"
echo "== ui-audit: settings edit form (schema 驱动) =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_PAGE=settings QS_UI_AUDIT_SECTION=integrations QS_UI_AUDIT_EDIT=script:todoist \
  ./target/debug/qs-app >"$OUT/app-settings-edit-stdout.log" 2>"$OUT/app-settings-edit-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到编辑表单窗口" >&2
  cat "$OUT/app-settings-edit-stderr.log" >&2 || true
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
sleep 1  # 等 sources/编辑表单在首帧后加载
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-settings-edit.png"
[[ -s "$OUT/ui-audit-settings-edit.png" ]] || { echo "ui-audit: 编辑表单截图失败" >&2; exit 1; }
set +e
wait "$APP_PID"
set -e
APP_PID=""
EDIT_JSON="$(grep -m1 '^{' "$OUT/app-settings-edit-stdout.log" || true)"
echo "audit-settings-edit: ${EDIT_JSON:-<none>}"
[[ -n "$EDIT_JSON" ]] || { echo "ui-audit: 编辑表单没输出审计 JSON" >&2; cat "$OUT/app-settings-edit-stderr.log" >&2; exit 1; }

OCR3="$OUT/ui-audit-settings-edit.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-settings-edit.png" > "$OCR3" 2>"$OUT/ocr-settings-edit-stderr.log" || {
  echo "ui-audit: 编辑表单 OCR 失败" >&2; cat "$OUT/ocr-settings-edit-stderr.log" >&2; exit 1;
}
for expected in "编辑：script:todoist" "project" "凭据" "保存"; do
  if ! ocr_has "$OCR3" "$expected"; then
    echo "ui-audit FAIL: 编辑表单识别不到「$expected」" >&2
    cat "$OCR3" >&2
    exit 1
  fi
done
echo "ui-audit settings-edit OCR OK: $(wc -l < "$OCR3" | tr -d ' ') 行文本"
# 统一的开窗 → 截图 → 等自报 JSON（新页面复用）。
shoot_app() { # $1=page $2=name → stdout 输出审计 JSON
  local page="$1"
  local name="$2"
  local out="$OUT/ui-audit-$name.png"
  QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_UI_AUDIT_PAGE="$page" \
    ./target/debug/qs-app >"$OUT/app-$name-stdout.log" 2>"$OUT/app-$name-stderr.log" &
  APP_PID=$!
  local win=""
  for _ in $(seq 1 40); do
    win="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
    sleep 0.15
  done
  if [[ -z "${win:-}" ]]; then
    echo "ui-audit: 等不到 $page 页窗口" >&2
    cat "$OUT/app-$name-stderr.log" >&2 || true
    exit 1
  fi
  local window_id width height
  read -r window_id width height <<<"$win"
  screencapture -x -l"$window_id" "$out"
  [[ -s "$out" ]] || { echo "ui-audit: $page 截图失败" >&2; exit 1; }
  set +e
  wait "$APP_PID"
  set -e
  APP_PID=""
  local json
  json="$(grep -m1 '^{' "$OUT/app-$name-stdout.log" || true)"
  echo "audit-$name: ${json:-<none>}" >&2
  [[ -n "$json" ]] || { echo "ui-audit: $page 没输出审计 JSON" >&2; cat "$OUT/app-$name-stderr.log" >&2; exit 1; }
  printf '%s' "$json"
}

echo "== ui-audit: logs page =="
LOGS_JSON="$(shoot_app logs logs)"
python3 - "$LOGS_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("日志页 GUI 未连上服务")
if report.get("page") != "logs":
    problems.append(f"页面不是 logs: {report.get('page')}")
if report.get("logs", 0) < 1:
    problems.append(f"日志未加载: {report.get('logs')}")
if report.get("triggers", 0) < 1:
    problems.append(f"触发器未加载: {report.get('triggers')}")
if problems:
    print("ui-audit FAIL:", "; ".join(problems)); sys.exit(1)
print("ui-audit logs PASS: page=%s logs=%s triggers=%s" % (report["page"], report["logs"], report["triggers"]))
PY
OCR_LOGS="$OUT/ui-audit-logs.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-logs.png" > "$OCR_LOGS" 2>"$OUT/ocr-logs-stderr.log" || {
  echo "ui-audit: 日志页 OCR 失败" >&2; cat "$OUT/ocr-logs-stderr.log" >&2; exit 1;
}
for expected in "日志" "触发器命中" "trace" "日志详"; do
  if ! ocr_has "$OCR_LOGS" "$expected"; then
    echo "ui-audit FAIL: 日志页识别不到「$expected」" >&2; cat "$OCR_LOGS" >&2; exit 1
  fi
done
echo "ui-audit logs OCR OK: $(wc -l < "$OCR_LOGS" | tr -d ' ') 行文本"

echo "== ui-audit: inbox triage page =="
INBOX_JSON="$(shoot_app inbox inbox)"
python3 - "$INBOX_JSON" <<'PY'
import json, sys
report = json.loads(sys.argv[1])
problems = []
if not report.get("online"):
    problems.append("消息页 GUI 未连上服务")
if report.get("page") != "inbox":
    problems.append(f"页面不是 inbox: {report.get('page')}")
if report.get("triage", 0) < 1:
    problems.append(f"分诊记录未加载: {report.get('triage')}")
if problems:
    print("ui-audit FAIL:", "; ".join(problems)); sys.exit(1)
print("ui-audit inbox PASS: page=%s triage=%s" % (report["page"], report["triage"]))
PY
OCR_INBOX="$OUT/ui-audit-inbox.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/ui-audit-inbox.png" > "$OCR_INBOX" 2>"$OUT/ocr-inbox-stderr.log" || {
  echo "ui-audit: 消息页 OCR 失败" >&2; cat "$OUT/ocr-inbox-stderr.log" >&2; exit 1;
}
for expected in "消息" "登录页 500" "转今日" "无效" "有效"; do
  if ! ocr_has "$OCR_INBOX" "$expected"; then
    echo "ui-audit FAIL: 消息页识别不到「$expected」" >&2; cat "$OCR_INBOX" >&2; exit 1
  fi
done
echo "ui-audit inbox OCR OK: $(wc -l < "$OCR_INBOX" | tr -d ' ') 行文本"


echo "== ui-audit: dark theme =="
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" QS_UI_AUDIT=1 QS_UI_AUDIT_SECONDS=3 QS_GUI_DARK=1 \
  ./target/debug/qs-app >"$OUT/app-dark-stdout.log" 2>"$OUT/app-dark-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到暗色窗口" >&2; cat "$OUT/app-dark-stderr.log" >&2 || true; exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
screencapture -x -l"$WINDOW_ID" "$OUT/ui-audit-dark.png"
[[ -s "$OUT/ui-audit-dark.png" ]] || { echo "ui-audit: 暗色截图失败" >&2; exit 1; }
set +e
wait "$APP_PID"
set -e
APP_PID=""
python3 - "$OUT/ui-audit-dark.png" <<'PYASSERT'
import struct, sys
data = open(sys.argv[1], 'rb').read()
w, h = struct.unpack('>II', data[16:24])
print(f"ui-audit dark screenshot: {w}x{h}")
if w < 800 or h < 500:
    print("ui-audit FAIL: 暗色截图尺寸异常"); sys.exit(1)
PYASSERT
echo "ui-audit dark OK"

echo "== ui-audit: float resizable (gui.json 360x420) =="
cat > "$DATA/gui.json" <<'JSONSEED'
{"version":"qs.gui_settings.v1","theme":"light","default_priority":null,"default_due":"today","default_group":null,"float_enabled":true,"float_mode":"card","float_width":360,"float_height":420,"dock_badge":false,"float_scope":"all","source_icons":{"zentao_bugs:mine":"Bug"}}
JSONSEED
QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" ./target/debug/qs-app >"$OUT/app-float-stdout.log" 2>"$OUT/app-float-stderr.log" &
APP_PID=$!
WIN=""
for _ in $(seq 1 40); do
  WIN="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" float 2>/dev/null)" && break
  sleep 0.15
done
if [[ -z "${WIN:-}" ]]; then
  echo "ui-audit: 等不到悬浮窗（float_enabled=true，期望 360x420）" >&2
  cat "$OUT/app-float-stderr.log" >&2 || true
  kill "$APP_PID" 2>/dev/null || true; APP_PID=""
  exit 1
fi
read -r WINDOW_ID WIDTH HEIGHT <<<"$WIN"
echo "float window: id=$WINDOW_ID size=${WIDTH}x${HEIGHT}"
screencapture -x -l"$WINDOW_ID" "$OUT/float-resizable.png"
kill "$APP_PID" 2>/dev/null || true
wait "$APP_PID" 2>/dev/null || true
APP_PID=""
[[ -s "$OUT/float-resizable.png" ]] || { echo "ui-audit: 悬浮窗截图失败" >&2; exit 1; }
python3 - "$OUT/float-resizable.png" "$WIDTH" "$HEIGHT" <<'PYASSERT'
import struct, sys
path = sys.argv[1]
win_w, win_h = float(sys.argv[2]), float(sys.argv[3])
data = open(path, 'rb').read()
w, h = struct.unpack('>II', data[16:24])
print(f"ui-audit float screenshot: {w}x{h} (window {int(win_w)}x{int(win_h)})")
if abs(win_w - 360) > 12 or abs(win_h - 420) > 20:
    print(f"ui-audit FAIL: 悬浮窗尺寸未按 gui.json 恢复: {win_w}x{win_h}（期望 360±12 x 420±20）")
    sys.exit(1)
if w < win_w * 0.8 or h < win_h * 0.8:
    print(f"ui-audit FAIL: 悬浮窗截图尺寸 {w}x{h} 与窗口不符")
    sys.exit(1)
PYASSERT
OCR_FLOAT="$OUT/float-resizable.ocr.txt"
xcrun swift scripts/ui_ocr.swift "$OUT/float-resizable.png" > "$OCR_FLOAT" 2>"$OUT/ocr-float-stderr.log" || {
  echo "ui-audit: 悬浮窗 OCR 失败" >&2; cat "$OUT/ocr-float-stderr.log" >&2; exit 1;
}
for expected in "今日" "写周报" "禅道登录修复" "#7788"; do
  if ! ocr_has "$OCR_FLOAT" "$expected"; then
    echo "ui-audit FAIL: 悬浮窗识别不到「$expected」" >&2; cat "$OCR_FLOAT" >&2; exit 1
  fi
done
echo "ui-audit float resizable OK: 360x420, OCR $(wc -l < "$OCR_FLOAT" | tr -d ' ') 行文本"

# 悬浮窗数据范围：work 只显示分组任务，personal 只显示未分组任务。
float_scope_shot() { # $1=scope $2=name → 截图并 OCR 输出路径
  local scope="$1" name="$2" out="$OUT/float-$name.png"
  cat > "$DATA/gui.json" <<JSONSEED
{"version":"qs.gui_settings.v1","theme":"light","default_priority":null,"default_due":"today","default_group":null,"float_enabled":true,"float_mode":"card","float_width":360,"float_height":420,"dock_badge":false,"float_scope":"$scope","source_icons":{}}
JSONSEED
  QS_DATA_DIR="$DATA" QS_SERVER="http://127.0.0.1:$PORT" ./target/debug/qs-app >"$OUT/app-float-$name-stdout.log" 2>"$OUT/app-float-$name-stderr.log" &
  APP_PID=$!
  local win=""
  for _ in $(seq 1 40); do
    win="$(xcrun swift scripts/ui_window_id.swift "$APP_PID" float 2>/dev/null)" && break
    sleep 0.15
  done
  if [[ -z "${win:-}" ]]; then
    echo "ui-audit: 等不到 float_scope=$scope 的悬浮窗" >&2
    cat "$OUT/app-float-$name-stderr.log" >&2 || true
    kill "$APP_PID" 2>/dev/null || true; APP_PID=""; exit 1
  fi
  read -r window_id _ _ <<<"$win"
  screencapture -x -l"$window_id" "$out"
  kill "$APP_PID" 2>/dev/null || true
  wait "$APP_PID" 2>/dev/null || true
  APP_PID=""
  [[ -s "$out" ]] || { echo "ui-audit: 悬浮窗($scope)截图失败" >&2; exit 1; }
  xcrun swift scripts/ui_ocr.swift "$out" > "$OUT/float-$name.ocr.txt" 2>"$OUT/ocr-float-$name-stderr.log" || {
    echo "ui-audit: 悬浮窗($scope) OCR 失败" >&2; cat "$OUT/ocr-float-$name-stderr.log" >&2; exit 1;
  }
  printf '%s' "$OUT/float-$name.ocr.txt"
}

echo "== ui-audit: float scope work =="
OCR_WORK="$(float_scope_shot work scope-work)"
ocr_has "$OCR_WORK" "禅道登录修复" || { echo "ui-audit FAIL: 工作范围的悬浮窗看不到分组任务" >&2; cat "$OCR_WORK" >&2; exit 1; }
ocr_lacks "$OCR_WORK" "写周报" || { echo "ui-audit FAIL: 工作范围的悬浮窗混入了个人任务" >&2; cat "$OCR_WORK" >&2; exit 1; }
echo "ui-audit float scope work OK"

echo "== ui-audit: float scope personal =="
OCR_PERSONAL="$(float_scope_shot personal scope-personal)"
ocr_has "$OCR_PERSONAL" "写周报" || { echo "ui-audit FAIL: 个人范围的悬浮窗看不到个人任务" >&2; cat "$OCR_PERSONAL" >&2; exit 1; }
ocr_lacks "$OCR_PERSONAL" "禅道登录修复" || { echo "ui-audit FAIL: 个人范围的悬浮窗混入了工作分组任务" >&2; cat "$OCR_PERSONAL" >&2; exit 1; }
echo "ui-audit float scope personal OK"

echo "ui-audit: DONE (today=$OUT/ui-audit.png, settings=$OUT/ui-audit-settings.png, edit=$OUT/ui-audit-settings-edit.png, logs=$OUT/ui-audit-logs.png, inbox=$OUT/ui-audit-inbox.png, float=$OUT/float-resizable.png)"
