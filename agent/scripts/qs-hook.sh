#!/bin/sh
# qs-todo agent hook 统一入口（ADR-0014）。
#
# 用法: qs-hook.sh <provider> <event>
#   provider: claude | dsh（dsh 目前走 qs-run.sh，保留该参数为将来 native hook）
#   event:    SessionStart | Stop | PostToolUse | SessionEnd
#
# 行为: 从 stdin 读 hook JSON，原样转给 `qs hook <provider> <event>`；
#       qs CLI 负责解析字段并映射到 claim / beat / detach。
# 超时: 内部 300ms 硬超时（后台跑 + watchdog kill，macOS 无 timeout 命令）。
# 失败: fail-open —— 只往 stderr 记一行日志（并追加到日志文件），始终 exit 0。
# 安全: token 只从 QS_TOKEN 环境变量继承，不打印、不写配置、不落命令行。

set -u

provider=${1:-}
event=${2:-}

LOG_DIR=${QS_AGENT_LOG_DIR:-"${HOME:-/tmp}/.qs-todo/agent/logs"}
LOG_FILE=""
if mkdir -p "$LOG_DIR" 2>/dev/null && : >>"$LOG_DIR/qs-hook.log" 2>/dev/null; then
  LOG_FILE="$LOG_DIR/qs-hook.log"
fi

# 一行日志：stderr（agent 侧可见）+ 可选日志文件（调试用）。
log_line() {
  printf 'qs-hook: %s\n' "$1" >&2
  if [ -n "$LOG_FILE" ]; then
    printf '%s qs-hook: %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z')" "$1" >>"$LOG_FILE" 2>/dev/null || true
  fi
}

if [ -z "$provider" ] || [ -z "$event" ]; then
  log_line "usage: qs-hook.sh <provider> <event>（fail-open 跳过）"
  exit 0
fi

# 读 stdin：hook 场景是 JSON 管道；手动在终端调试时给空对象，避免卡住。
payload_file=$(mktemp "${TMPDIR:-/tmp}/qs-hook.XXXXXX") || {
  log_line "$provider $event: mktemp failed（fail-open 跳过）"
  exit 0
}
trap 'rm -f "$payload_file"' EXIT HUP INT TERM
if [ -t 0 ]; then
  printf '{}' >"$payload_file"
else
  cat >"$payload_file" 2>/dev/null || printf '{}' >"$payload_file"
fi

qs_bin=${QS_BIN:-qs}
if ! command -v "$qs_bin" >/dev/null 2>&1; then
  log_line "$provider $event: qs not found (QS_BIN=$qs_bin)（fail-open 跳过）"
  exit 0
fi

# 300ms 超时：qs 在后台跑，watchdog 到点 TERM/KILL；watchdog 本身不阻塞会话退出。
qs_out=${LOG_FILE:-/dev/null}
"$qs_bin" hook "$provider" "$event" <"$payload_file" >>"$qs_out" 2>&1 &
hook_pid=$!
(
  sleep 0.3
  kill -TERM "$hook_pid" 2>/dev/null
  sleep 0.1
  kill -KILL "$hook_pid" 2>/dev/null
) &
watchdog_pid=$!

status=0
wait "$hook_pid" || status=$?
kill "$watchdog_pid" 2>/dev/null || true
wait "$watchdog_pid" 2>/dev/null || true

if [ "$status" -ne 0 ]; then
  log_line "$provider $event failed (exit $status)（fail-open，不影响会话）"
fi
exit 0