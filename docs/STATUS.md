# 项目状态

> 面向贡献者：项目当前具备什么、怎么验证、还缺什么。最后更新：2026-12-09。

## 当前能力

- **内核 / 契约**：双库（领域 `qs.db` schema v6 + 设备 `local.db` schema v3）与迁移；UUIDv7、`rev`、
  软删、字段级 `changes`；批次 Op 幂等与 undo；视图 / 过滤 / 投影与 `json|md|text` 渲染器；
  canonical item ingest 去重与 cursor；命令注册表与 capabilities 双向校验（[I1–I11](contract/I1-I8.md)）。
- **服务**：`qs-serve` 是唯一持库 / 写进程（`127.0.0.1`，Bearer token + scope），提供 HTTP API、SSE 事件、
  集成轮询调度与启动补扫（[ADR-0006](adr/0006-process-boundary.md)、[ADR-0009](adr/0009-process-lifecycle.md)）。
- **CLI**：`qs` 子命令由 `/v1/commands` 注册表派生（`qs --help` 与 capabilities 逐项相等）；另有
  `qs report daily`、`qs hook`、`qs task spawn`、`qs run` 等组合动作。
- **GUI**：CPUI 主窗六页（今日 / 执行 / 收件箱 / 监控 / 日志 / 设置）+ 可缩放悬浮窗 + 非模态详情抽屉；
  标签、来源图标 / 编号 / 原文链接、桶内拖拽排序、行内改标题、删除与撤销；纯 HTTP 客户端（无 SQL、无跨库访问）。
- **触发链**：分诊四选一 → 触发器（条件→计划、dry-run、冷却、启用 / 停用）→ 派发 → `hook.finish` 幂等回调 →
  日志按 trace 串联；ingest 成功后在**同一事务**内自动评估触发器（[ADR-0015](adr/0015-trigger-chain.md)）。
- **集成**：`gitlab` / `zentao` 走 REST pull；`zentao_bugs` / `pif` / `wps` 走本机 CLI 桥接 pull
  （复用本机登录态，不新增密钥；桥接脚本路径经配置项或环境变量指定）。配置 schema 驱动表单，凭据只存引用
  （[ADR-0012](adr/0012-integration-config.md)、[ADR-0016](adr/0016-integrations-framework.md)）。
- **agent 接入**：`agent/` 提供 skill、Claude Code hooks、DSH 包装器；`claim / beat / note / done` 只走
  HTTP / CLI；hook 300ms fail-open；会话结束只 detach，不自动完成任务（[ADR-0014](adr/0014-agent-access.md)）。

## 如何验证

```bash
cargo build --workspace     # 二进制落在 target/debug（qs-serve / qs / qs-app）
cargo test --workspace      # 单测 + 契约测试（真实临时库与本地 mock HTTP）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
bash ci/check.sh            # 上述 + 依赖边界（ci/check-deps.sh）
bash scripts/ui-audit.sh    # GUI 多场景截图 + OCR 断言（隔离数据目录与端口）

# 真库手动验证（隔离目录更安全）
QS_DATA_DIR=/tmp/qs-demo cargo run -p qs-serve         # 127.0.0.1:8787
curl -s 127.0.0.1:8787/v1/views/today
curl -s 127.0.0.1:8787/v1/capabilities
./target/debug/qs --help                               # 需 serve 在线
./target/debug/qs-app                                  # 未检测到 serve 时自动拉起
```

## 下一步

1. **数据安全**：`qs backup` / 恢复、`qs doctor`（含孤儿文件与残留状态检查）。
2. **触发链 runner**：`dispatch` 目前只落库；补派发队列、超时与重试，让「派发 → 执行 → 回调」全自动。
3. **性能与并发**：长写锁、大视图分页、SSE 背压压测；单批 30s 写事务上限的实测边界。
4. **集成真机联调**：WPS 多维表格需真实表格链接；GitLab / 禅道需真实地址与凭据做一轮端到端。

## 已知限制

- **CPUI 0.1.4**：无系统托盘、无 `hide_window`、无 blur / focus 事件（只能轮询 `window_focused()`）；
  小窗内的 Popover / Select 会被窗口边界裁切，模态只封本窗。macOS 的 Dock / 菜单栏能力由 `qs-app` 直接用
  AppKit 补齐，其他平台为 no-op。
- **集成验证**：GitLab / 禅道走公开 REST，本地 mock 覆盖成功 / 401 / 超时 / 分页 / 坏条目；端到端联调需要真实地址与凭据。
  PIF / WPS / 禅道我的 Bug 走本机 CLI 桥接，同样由 mock 与假 CLI 脚本覆盖；WPS 真实表格链接待提供，PIF 本机列表当前为 0 条。
  部分上游字段（如只有日期的截止时间）刻意不映射进 `due_at`，留在 `ext` 里。
- **凭据**：`sources` 凭据是本地明文文件（`0600`，`<data>/creds/`），响应中脱敏；不是服务端加密方案，共享机器需自行评估。
- **触发器冷却**：自动 fire 遇冷却静默跳过（不写日志，避免噪声）；手动 fire 保留冷却日志。
- **完成来源**：`done_source` / `done_at` 不在 `tasks` 视图默认字段白名单内（需显式 `fields` 请求）。
- **hook 幂等**：重复回调只产生 0 change，但仍会写一条空 changes 的 mutation 行（幂等标记，可接受）。
