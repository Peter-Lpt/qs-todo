#!/usr/bin/env bash
# 依赖边界检查（ADR-0006）。CI 必须跑这个脚本，失败则不可合 main。
#
# 规则：
#   1. qs-core 不得出现：任何 qs-* crate、cpui、rusqlite、网络库（reqwest/hyper/axum/tokio/ureq）。
#   2. 只有 qs-store 可以依赖 rusqlite。
#   3. 只有 qs-app 可以依赖 cpui。
#   4. 分层单向：store/api 不得反向依赖上层。
#   5. qs-integrations（集成适配层）不得依赖内核/存储/GUI（任何 qs-*、cpui、rusqlite），
#      也不得直接依赖异步运行时或其它 HTTP 栈（tokio/hyper/axum/ureq 只能经 reqwest 传递引入）。
set -euo pipefail
cd "$(dirname "$0")/.."

fail=0

tree_of() {
  # 只看运行时依赖：测试的 dev-dependency 允许拉真 serve（qs-app 的 GUI 一致性测试）。
  cargo tree -p "$1" --edges normal --prefix none --no-dedupe 2>/dev/null \
    | awk '{print $1}' | sed 's/[()]//g' | sort -u
}

direct_tree_of() {
  # 只看直接依赖（深度 1）。给「传递依赖里必然出现、但不该自己直接引」的库用：
  # reqwest 的 blocking API 会传递引入 tokio/hyper，禁的是「自己直接引」而不是传递依赖。
  cargo tree -p "$1" --edges normal --depth 1 --prefix none --no-dedupe 2>/dev/null \
    | awk 'NR > 1 {print $1}' | sed 's/[()]//g' | sort -u
}

check_forbidden() {
  local crate="$1" pkg="$2"
  shift 2
  local tree
  tree="$(tree_of "$pkg")"
  for forbidden in "$@"; do
    if grep -qx "$forbidden" <<<"$tree"; then
      echo "ci: FAIL: $pkg 依赖了禁止的 crate: $forbidden" >&2
      fail=1
    fi
  done
}

check_forbidden_direct() {
  local crate="$1" pkg="$2"
  shift 2
  local tree
  tree="$(direct_tree_of "$pkg")"
  for forbidden in "$@"; do
    if grep -qx "$forbidden" <<<"$tree"; then
      echo "ci: FAIL: $pkg 直接依赖了禁止的 crate: $forbidden" >&2
      fail=1
    fi
  done
}

# 1. core 干净
check_forbidden qs-core qs-core \
  qs-store qs-api qs-serve qs-cli qs-app \
  cpui rusqlite reqwest hyper axum tokio ureq

# 2. rusqlite 仅 store
for pkg in qs-core qs-api qs-cli qs-app; do
  check_forbidden "$pkg" "$pkg" rusqlite
done

# 3. cpui 仅 app
for pkg in qs-core qs-store qs-api qs-serve qs-cli; do
  check_forbidden "$pkg" "$pkg" cpui
done

# 4. store 不得反向依赖 api/serve/cli/app（分层单向）
check_forbidden qs-store qs-store qs-api qs-serve qs-cli qs-app
check_forbidden qs-api qs-api qs-store qs-serve qs-cli qs-app cpui

# 5. 集成适配层：不碰内核/存储/GUI；异步运行时与其它 HTTP 栈只能经 reqwest 传递（不直接引）
check_forbidden qs-integrations qs-integrations \
  qs-core qs-store qs-api qs-serve qs-cli qs-app cpui rusqlite axum ureq
check_forbidden_direct qs-integrations qs-integrations tokio hyper axum ureq

if [[ "$fail" -ne 0 ]]; then
  echo "ci: 依赖边界检查失败" >&2
  exit 1
fi
echo "ci: 依赖边界检查通过（qs-core 干净；rusqlite 仅 qs-store；cpui 仅 qs-app；qs-integrations 仅适配层）"