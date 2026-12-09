# ADR-0015 触发链 v1：分诊 / 触发器 / 派发 / hook 回调 / 日志（qs.db v4）

- 状态：已接受
- 日期：2026-12-08
- 对应：I1/I2/I3（写入只走批次、事件由 changes 派生）

## 背景

外部条目到「待办被 agent 干完」链路需要可撤销、可追溯：分诊四选一 → 触发器条件→动作 → 派发 → hook 回调 → 自动完成 → 日志按 trace 串联。
本 ADR 记录后端落地的契约形状与语义；UI 不在本文范围。

## 决策

### 数据形状（`qs.db` v4，迁移 `0004_trigger_chain.sql`）

- `tasks` 增列：`state(open|dispatched|done|failed)`、`done_at`、`hook_done_at`；`status='done'` 回填 `state='done'`，其余 `open`。`done` 布尔保留为兼容派生值，权威是 `state`。
- `triage` 重建为：`id,rev,item_id,state(valid|invalid|done|other),task_id,dispatch_id,reason,note,actor(默认 user),batch_id,created_at,updated_at,deleted_at,ext`；`valid` 必须带 `task_id` 或 `dispatch_id`，其余三态必须带 `reason` 或 `note`。
- `dispatches` 重建：`task_id` 可空、`trigger_id`、`status(默认 pending)`、`runner`、`repo`、`brief`、`auto_complete_task(默认 1)`、`batch_id`。
- `executions` 增列 `dispatch_id`、`hook_event_id`、`hook_done_at`；`hook_event_id` 建唯一索引（非空行）作幂等兜底。
- 新表 `triggers`：`name, enabled(默认 1), dry_run(默认 0), when_json, then_json, cooldown_s(默认 600), max_per_batch(默认 5), last_fired_at, fire_count, ok_count`；视图投影回 `when`/`then`（SQL 关键字，列名加 `_json`）。
- 新表 `logs`：`level(debug|info|warn|error)`、`category(source|triage|trigger|dispatch|hook|system)`、`trace_id, trigger_id, batch_id, execution_id, hook_event_id, message, detail(JSON)`；视图的 `at` 投影自 `created_at`；`hook_event_id` 唯一索引保证重复回调只记一条。
- `mutations` 增列 `actor(默认 user)`，取值为 `user|trigger|agent|hook`。

### 状态机

```text
item:  new ─分诊→ invalid | valid | done | other
valid ─plan→ create_todo → task(open)
             └ dispatch → dispatch(pending→…) → execution → hook → task.state=done(done_source=hook)
trigger: enabled + when → then → 命中写 log（可 dry_run）
```

- `triage` 写入同时把 item `status` 置 `triaged`（`triage.recorded` + `item.updated` 两条 change）。
- `dispatch` 落库同时把任务 `state=dispatched`（幂等；已完成任务跳过），change 实体为 `dispatch`。
- `hook.finish` 只置 `status=state=done`、`done_at`、`done_source=hook`、`hook_done_at`，不改其他字段。

### 写入口与 Op（`/v1/mutations` 及链式接口同一套）

新增 Op：`triage`、`item.upsert`、`dispatch`、`trigger.create|update|delete|fire`、`hook.finish`。
新增事件：`triage.recorded`、`dispatch.created`、`trigger.created|updated|deleted|fired`、`hook.finished`（均由 changes 派生，I3）。
幂等：批次 id 由 `mutation_id` 或生成；`hook.finish` 以 `hook_event_id` 幂等，重复回调返回 0 change。
撤销：`triage.recorded`（软删 triage + item 回 new）、`dispatch`（软删）、`trigger.*`、`trigger.fire`（回退计数）、`execution.finished`（回 running）、`item.created/updated` 可逆；undo 冲突判定按批次 applied_at + rowid 顺序。

### 查询与接口

- 新视图：`triggers`、`logs`、`dispatches`、`triage`（`GET /v1/views/{view}` 与专用列表接口同一投影）。
- 链式接口：`GET/POST /v1/triggers`、`PATCH/DELETE /v1/triggers/{id}`、`POST /v1/triggers/{id}/enable|disable|dry-run`、`GET/POST /v1/triage`、`GET /v1/logs`、`GET/POST /v1/dispatches`、`POST /v1/hook/finish`。
- 日志只写 `logs` 表、不产 changes（I3-1：事件单向由 changes 派生，观测数据不入事件流）。

## v1 简化（明确取舍）

- 触发器条件只实现 `source` 相等 + 条件 AND（`eq/ne/contains/like`，字段支持 `a.b` 嵌套）；OR/括号留给后续版本。
- plan 模板只实现 `create_todo` 与 `dispatch` 两种动作；模板变量 `{{item.*}}`、`{{trigger.id|name}}`、`{{now}}`。
- `dry-run` 只返回将写的 ops（`task.create` / `dispatch`）与命中列表，不落库、不产 change，只写一条 info 日志。
- 触发器仅支持 `enable/disable` 与 `enabled` 列，观察期语义由 `dry_run` 表达；`last_fired_at/fire_count/ok_count` 由 `trigger.fire` 维护。

## 后果

- `/v1` 只做加法：新表、新列、新视图、新接口；旧响应字段不变。
- 契约测试需覆盖每个新接口至少一正一反例（见 `contracts/v1/{triggers,logs,triage,dispatches,hook}.json`），并同步 `capabilities` fixture 的 views/events/ops 清单。
- 未实现（后续）：触发器 OR 组合、`update_task` plan、观察期自动到期、日志保留期清理、`撤销本规则全部` 的批量入口。