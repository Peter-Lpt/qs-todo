#!/usr/bin/env bash
# 数据源平台验收：自动部分（离线、临时库、不联网）+ 手工部分清单。
# 用法：bash scripts/acceptance-datasource.sh
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== 1/4 插件契约：内置目录 / schema / 第三方示例（不改核心代码） =="
cargo test -q -p qs-integrations --test contracts --test framework --test plugin_demo

echo "== 2/4 升级与迁移：旧 config / 旧 local.db / 未知字段保留 =="
cargo test -q -p qs-serve --test upgrade_real

echo "== 3/4 状态对账：外部关闭 → 本地完成、幂等、不覆盖手改 =="
cargo test -q -p qs-store --test reconcile
cargo test -q -p qs-serve --test poller_real

echo "== 4/4 旧 /v1 契约 + 多实例 =="
cargo test -q -p qs-serve --test integrations_real --test scheduler_real
cargo test -q -p qs-api

cat <<'EOF'

手工部分（需要真实凭据，只跑一次即可）：
1) 干净目录：rm -rf /tmp/qs-accept && QS_DATA_DIR=/tmp/qs-accept cargo run -p qs-serve
   - 另开终端 curl -s 127.0.0.1:8787/v1/integrations | jq '.items[].kind'
     应看到 6 个 plugin id（zentao.mybugs / zentao.tasks / gitlab.issues / github.issues / aws.pif / wps.sheet）
   - GUI 设置页新建「禅道我的 Bug」：只填地址 + 账号/密码 + reconcile_mode=complete，点「测试连接」→ 拉取
   - 确认不需要 ~/.agents 下任何脚本；machine.json 里应有 account/password，项目 qs.config.json 里没有
2) 升级：拿一份旧 qs.config.v1（kind/script 字段）放回，重启 serve，确认源/凭据/通用配置都在、
   qs.config.json.bak 生成、未知字段（随手加一个 "_x_test"）未被删
3) 对账：禅道上把一个 bug 标为已解决 → serve 下一轮 pull 后本地任务 status=done、done_source=sync；
   再拉一次不产生第二次变更；手动把该任务改回 todo → 再拉一次应 skipped_user 且不被覆盖
4) 回滚演练：cp qs.config.json.bak qs.config.json && cp <data_dir>/machine.json.bak <data_dir>/machine.json
   重启 serve 后源仍在（schema/config 由备份恢复）
5) 旧客户端：用升级前编译的 qs/q s-app 连新 serve，今日/分诊/悬浮窗不报错（契约测试已覆盖 JSON 形状）
EOF