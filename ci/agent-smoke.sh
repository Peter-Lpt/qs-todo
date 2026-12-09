#!/usr/bin/env bash
# Agent 接入冒烟：真起 qs-serve + 真 qs CLI，假 runner 替代真实 runner。
#
# 覆盖：
#   1. `qs task spawn`：claim → 子进程 stdout 透传 → 结束 detach，任务仍 todo（不自动 done）。
#   2. `qs hook`：SessionStart→running、Stop→beat、SessionEnd→done，任务仍 todo。
#   3. `qs run`：包装任意命令，stdout 透传、结束 detach。
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build -q -p qs-cli -p qs-serve
QS=./target/debug/qs
SERVE=./target/debug/qs-serve
DATA_DIR="$(mktemp -d)"
PORT="${QS_SMOKE_PORT:-8796}"
BASE="http://127.0.0.1:$PORT"
cleanup() { [[ -n "${SERVE_PID:-}" ]] && kill "$SERVE_PID" 2>/dev/null || true; }
trap cleanup EXIT

QS_DATA_DIR="$DATA_DIR" QS_ADDR="127.0.0.1:$PORT" "$SERVE" >/tmp/qs-agent-smoke-serve.log 2>&1 &
SERVE_PID=$!
for _ in $(seq 1 50); do
  if curl -fsS "$BASE/v1/health" >/dev/null 2>&1; then break; fi
  sleep 0.1
done

export QS_SERVER="$BASE"
export QS_STATE_DIR="$DATA_DIR/agent-state"

view() { curl -fsS "$BASE/v1/views/$1"; }
task_json() { view "task/$1"; }
executions() { view executions; }

new_task() {
  "$QS" task add "$1" | grep -oE '[0-9a-f-]{36}' | head -1
}

json_get() { python3 -c "import json,sys;d=json.load(sys.stdin);print($1)"; }

# 1) spawn：stdout 透传 + detach + 任务仍 todo
T1="$(new_task 'spawn 冒烟')"
OUT="$(QS_SPAWN_CMD='echo child-stdout-ok' "$QS" task spawn "$T1" runner=dsh)"
grep -q 'child-stdout-ok' <<<"$OUT" || { echo "FAIL: spawn 未透传 stdout" >&2; exit 1; }
[[ "$(task_json "$T1" | json_get 'd["items"][0]["status"]')" == "todo" ]] \
  || { echo "FAIL: spawn 后任务不应自动完成" >&2; exit 1; }
[[ "$(executions | json_get 'd["items"][0]["status"]')" == "done" ]] \
  || { echo "FAIL: spawn 子进程结束应 detach" >&2; exit 1; }

# 1b) note：追加备注 → 事件流出现 task.noted
"$QS" task note "$T1" '进度：联调一半' >/dev/null
"$QS" events.tail since=0 | grep -q 'task.noted' || { echo "FAIL: note 未产生 task.noted 事件" >&2; exit 1; }

# 2) hook：SessionStart/Stop/SessionEnd
T2="$(new_task 'hook 冒烟')"
printf '{"session_id":"sess-smoke"}' | QS_TASK_ID="$T2" QS_SESSION_ID=sess-smoke "$QS" hook claude SessionStart
[[ "$(executions | json_get 'd["items"][0]["status"]')" == "running" ]] \
  || { echo "FAIL: SessionStart 应产生 running execution" >&2; exit 1; }
QS_TASK_ID="$T2" QS_SESSION_ID=sess-smoke "$QS" hook claude Stop </dev/null
QS_TASK_ID="$T2" QS_SESSION_ID=sess-smoke "$QS" hook claude SessionEnd </dev/null
[[ "$(executions | json_get 'd["items"][0]["status"]')" == "done" ]] \
  || { echo "FAIL: SessionEnd 应 detach" >&2; exit 1; }
[[ "$(task_json "$T2" | json_get 'd["items"][0]["status"]')" == "todo" ]] \
  || { echo "FAIL: 会话结束不应完成任务" >&2; exit 1; }

# 3) run：包装任意命令
T3="$(new_task 'run 冒烟')"
OUT="$(QS_TASK_ID="$T3" "$QS" run --runner dsh -- echo run-child-ok)"
grep -q 'run-child-ok' <<<"$OUT" || { echo "FAIL: run 未透传 stdout" >&2; exit 1; }
[[ "$(executions | json_get 'd["items"][0]["status"]')" == "done" ]] \
  || { echo "FAIL: run 结束应 detach" >&2; exit 1; }

echo "agent-smoke: PASS（spawn / hook / run）"