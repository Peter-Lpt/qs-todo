#!/usr/bin/env bash
# 全量 CI：格式、lint、测试、依赖边界。CI 红则不可合 main。
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo fmt --check =="
cargo fmt --all -- --check

echo "== cargo clippy -D warnings =="
cargo clippy --workspace --all-targets -- -D warnings

echo "== cargo test =="
cargo test --workspace

echo "== 依赖边界（ci/check-deps.sh） =="
./ci/check-deps.sh

echo "ci: 全部通过"