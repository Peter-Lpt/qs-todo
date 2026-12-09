#!/bin/sh
# DSH 包装器（ADR-0014）：把一次 headless 会话包成一条 execution。
#
# 用法: qs-run.sh <task_id> [--runner dsh|claude] -- <command...>
#   <task_id>        qs-todo 任务 id（缺省取 QS_TASK_ID）
#   --runner NAME    dsh（默认）| claude
#   --               分隔符；后面是完整子命令，原样执行
#
# 转调: qs run --task <task_id> --runner <runner> -- <command...>
#   claim / stdout 逐字节透传 / 结束 detach 都由 qs CLI 负责；不自动 done。
# 失败: fail-open —— qs 不可用时只记一行日志，照常 exec 命令，绝不阻塞 agent。
# 安全: token 只从 QS_TOKEN 环境变量继承，不打印、不落命令行。

set -u

log_line() {
  printf 'qs-run: %s\n' "$1" >&2
}

usage() {
  cat >&2 <<'EOF'
usage: qs-run.sh <task_id> [--runner dsh|claude] -- <command...>

  <task_id>       qs-todo 任务 id（也可用 QS_TASK_ID）
  --runner NAME   dsh（默认）| claude
  --              分隔符；后面是完整子命令（原样执行）

example:
  qs-run.sh <task_id> --runner dsh -- dsh --profile headless --json "整理今天的待办"
  qs-run.sh <task_id> -- claude -p "整理今天的待办"
EOF
}

# 位置参数里的 task_id 优先；没有位置参数时回退 QS_TASK_ID。
task_id=""
runner=${QS_RUNNER:-dsh}

while [ $# -gt 0 ]; do
  case "$1" in
    --runner)
      if [ $# -lt 2 ]; then
        log_line "--runner 需要参数"
        exit 2
      fi
      runner=$2
      shift 2
      ;;
    --runner=*)
      runner=${1#--runner=}
      shift
      ;;
    --)
      shift
      break
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      log_line "unknown flag: $1"
      usage
      exit 2
      ;;
    *)
      if [ -z "$task_id" ]; then
        task_id=$1
        shift
      else
        log_line "unexpected argument: $1"
        usage
        exit 2
      fi
      ;;
  esac
done

if [ -z "$task_id" ]; then
  task_id=${QS_TASK_ID:-}
fi
if [ -z "$task_id" ]; then
  log_line "missing <task_id>（或设置 QS_TASK_ID）"
  usage
  exit 2
fi
case "$runner" in
  dsh|claude) ;;
  *)
    log_line "unknown runner: $runner（支持 dsh / claude）"
    exit 2
    ;;
esac
if [ $# -eq 0 ]; then
  log_line "missing command after --"
  usage
  exit 2
fi

qs_bin=${QS_BIN:-qs}
if ! command -v "$qs_bin" >/dev/null 2>&1; then
  log_line "qs not found (QS_BIN=$qs_bin); running command without execution tracking"
  exec "$@"
fi

# claim 失败时 qs run 不会执行子命令；先预检任务可否 claim（服务可达 + 任务存在 +
# token 正确），预检失败只记日志、直接跑命令（fail-open）。
if ! "$qs_bin" task show "$task_id" >/dev/null 2>&1; then
  log_line "preflight failed (qs-serve unreachable / task $task_id not claimable); running command without execution tracking"
  exec "$@"
fi

# claim / stdout 透传 / 结束 detach 由 qs run 负责；stdout 逐字节保留。
exec "$qs_bin" run --task "$task_id" --runner "$runner" -- "$@"