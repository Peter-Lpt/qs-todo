-- 触发链 v1（ADR-0015）：triage 状态机收敛 + triggers / logs 新表 +
-- dispatches 承载派发 + tasks/executions hook 运行时列。
--
-- 说明：
-- - `when`/`then` 是 SQL 关键字，落库列名加 `_json` 后缀；视图里仍投影为 `when`/`then`。
-- - `at` 不做独立列：与行契约一致用 `created_at`，视图里投影为 `at`。

-- ---------- tasks：生命周期权威状态 + 完成来源时间 ----------

ALTER TABLE tasks ADD COLUMN state TEXT NULL;         -- open|dispatched|done|failed
ALTER TABLE tasks ADD COLUMN done_at TEXT NULL;       -- 人工/命令完成时间（可补记）
ALTER TABLE tasks ADD COLUMN hook_done_at TEXT NULL;  -- hook 回调完成时间
UPDATE tasks SET state = CASE WHEN status = 'done' THEN 'done' ELSE 'open' END
 WHERE state IS NULL;
CREATE INDEX idx_tasks_state ON tasks(state);

-- ---------- triage：state 枚举收敛（todo/agent → valid + task_id/dispatch_id） ----------

CREATE TABLE triage_new (
    id          TEXT PRIMARY KEY NOT NULL,
    rev         INTEGER NOT NULL DEFAULT 1,
    item_id     TEXT NOT NULL,
    state       TEXT NOT NULL,                        -- valid|invalid|done|other
    task_id     TEXT NULL,
    dispatch_id TEXT NULL,
    reason      TEXT NULL,                            -- not_mine|duplicate|expired|already_done|other
    note        TEXT NULL,
    actor       TEXT NOT NULL DEFAULT 'user',         -- user|agent|rule|trigger
    batch_id    TEXT NULL,                            -- 产生它的 mutation 批次
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    deleted_at  TEXT NULL,
    ext         TEXT NOT NULL DEFAULT '{}'
);
INSERT INTO triage_new (id, rev, item_id, state, task_id, created_at, updated_at, deleted_at, ext)
SELECT id, rev, item_id,
       CASE decision WHEN 'task' THEN 'valid' WHEN 'drop' THEN 'invalid'
                     WHEN 'snooze' THEN 'other' ELSE 'other' END,
       task_id, created_at, updated_at, deleted_at, ext
  FROM triage;
DROP TABLE triage;
ALTER TABLE triage_new RENAME TO triage;
CREATE INDEX idx_triage_item ON triage(item_id, created_at);
CREATE INDEX idx_triage_state ON triage(state, created_at);

-- ---------- dispatches：派发单（v1 允许无关联任务，由 agent 直接接单） ----------

CREATE TABLE dispatches_new (
    id                 TEXT PRIMARY KEY NOT NULL,
    rev                INTEGER NOT NULL DEFAULT 1,
    task_id            TEXT NULL,
    group_id           TEXT NULL,
    trigger_id         TEXT NULL,                     -- 哪个触发器派发（手工派发为 NULL）
    status             TEXT NOT NULL DEFAULT 'pending', -- pending|accepted|running|done|failed|cancelled
    runner             TEXT NULL,
    repo               TEXT NULL,
    brief              TEXT NULL,
    auto_complete_task INTEGER NOT NULL DEFAULT 1,    -- hook 回调 done 时是否自动完成关联任务
    batch_id           TEXT NULL,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    deleted_at         TEXT NULL,
    ext                TEXT NOT NULL DEFAULT '{}'
);
INSERT INTO dispatches_new (id, rev, task_id, group_id, created_at, updated_at, deleted_at, ext)
SELECT id, rev, task_id, group_id, created_at, updated_at, deleted_at, ext
  FROM dispatches;
DROP TABLE dispatches;
ALTER TABLE dispatches_new RENAME TO dispatches;
CREATE INDEX idx_dispatches_task ON dispatches(task_id, status);
CREATE INDEX idx_dispatches_trigger ON dispatches(trigger_id, created_at);

-- ---------- executions：dispatch 关联 + hook 幂等键/完成时间 ----------

ALTER TABLE executions ADD COLUMN dispatch_id TEXT NULL;
ALTER TABLE executions ADD COLUMN hook_event_id TEXT NULL;  -- hook 回调幂等键
ALTER TABLE executions ADD COLUMN hook_done_at TEXT NULL;
CREATE UNIQUE INDEX idx_executions_hook_event
    ON executions(hook_event_id) WHERE hook_event_id IS NOT NULL;

-- ---------- triggers（新表） ----------

CREATE TABLE triggers (
    id             TEXT PRIMARY KEY NOT NULL,
    rev            INTEGER NOT NULL DEFAULT 1,
    name           TEXT NOT NULL,
    enabled        INTEGER NOT NULL DEFAULT 1,
    dry_run        INTEGER NOT NULL DEFAULT 0,        -- 观察期：只写日志不执行
    when_json      TEXT NOT NULL,                     -- {"source":…, "conditions":[…]}（AND）
    then_json      TEXT NOT NULL,                     -- {"action":…, "plan_template":{…}}
    cooldown_s     INTEGER NOT NULL DEFAULT 600,
    max_per_batch  INTEGER NOT NULL DEFAULT 5,
    last_fired_at  TEXT NULL,
    fire_count     INTEGER NOT NULL DEFAULT 0,
    ok_count       INTEGER NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    deleted_at     TEXT NULL,
    ext            TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_triggers_enabled ON triggers(enabled, updated_at);

-- ---------- logs（新表）：触发器/hook/派发的可追溯日志 ----------

CREATE TABLE logs (
    id             TEXT PRIMARY KEY NOT NULL,
    rev            INTEGER NOT NULL DEFAULT 1,
    level          TEXT NOT NULL,                     -- debug|info|warn|error
    category       TEXT NOT NULL,                     -- source|triage|trigger|dispatch|hook|system
    trace_id       TEXT NULL,                         -- 串起一次链路的 trace（默认 = batch_id）
    trigger_id     TEXT NULL,
    batch_id       TEXT NULL,
    execution_id   TEXT NULL,
    hook_event_id  TEXT NULL,                         -- hook 回调幂等键（重复回调只记一条）
    message        TEXT NOT NULL,
    detail         TEXT NOT NULL DEFAULT '{}',        -- JSON
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    deleted_at     TEXT NULL,
    ext            TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_logs_level_at ON logs(level, created_at);
CREATE INDEX idx_logs_category_at ON logs(category, created_at);
CREATE INDEX idx_logs_trace ON logs(trace_id);
CREATE INDEX idx_logs_trigger ON logs(trigger_id, created_at);
CREATE UNIQUE INDEX idx_logs_hook_event
    ON logs(hook_event_id) WHERE hook_event_id IS NOT NULL;

-- ---------- mutations：批次 actor（人工 / 触发器 / hook / agent） ----------

ALTER TABLE mutations ADD COLUMN actor TEXT NOT NULL DEFAULT 'user';