-- qs.db schema v1（领域库：可同步的数据）
-- 行契约见 ADR-0001：id/rev/created_at/updated_at/deleted_at/ext 五列所有领域表共享。
-- 写入只经 mutation 事务；本文件是唯一允许直接写行的白名单（ADR-0002 I2-4）。

PRAGMA user_version = 1;

-- ---------- 行契约表 ----------

CREATE TABLE tasks (
    id           TEXT PRIMARY KEY NOT NULL,
    rev          INTEGER NOT NULL DEFAULT 1,
    title        TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'todo',      -- todo|done
    priority     TEXT NULL,                          -- P0..P3
    group_id     TEXT NULL,
    due_at       TEXT NULL,
    completed_at TEXT NULL,
    done_source  TEXT NULL,                          -- agent|user
    source_id    TEXT NULL,                          -- 从 item 转来时的回链
    external_id  TEXT NULL,
    tags         TEXT NOT NULL DEFAULT '[]',         -- JSON array
    sort         INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    deleted_at   TEXT NULL,
    ext          TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_tasks_status_due ON tasks(status, due_at);
CREATE INDEX idx_tasks_updated ON tasks(updated_at);

CREATE TABLE groups (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    name       TEXT NOT NULL,
    sort       INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE dimensions (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    name       TEXT NOT NULL,
    sort       INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE items (
    id          TEXT PRIMARY KEY NOT NULL,
    rev         INTEGER NOT NULL DEFAULT 1,
    source_id   TEXT NOT NULL,
    external_id TEXT NOT NULL,
    kind        TEXT NOT NULL DEFAULT 'task',
    title       TEXT NOT NULL,
    body        TEXT NULL,
    url         TEXT NULL,
    raw         TEXT NULL,                           -- 适配层原始 JSON（文本，保真）
    status      TEXT NOT NULL DEFAULT 'new',         -- new|read|triaged
    unread      INTEGER NOT NULL DEFAULT 1,
    received_at TEXT NOT NULL,
    read_at     TEXT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    deleted_at  TEXT NULL,
    ext         TEXT NOT NULL DEFAULT '{}',
    UNIQUE (source_id, external_id)
);
CREATE INDEX idx_items_status ON items(status, received_at);

CREATE TABLE triage (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    item_id    TEXT NOT NULL,
    task_id    TEXT NULL,
    decision   TEXT NOT NULL,                        -- task|drop|snooze
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE dispatches (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    task_id    TEXT NOT NULL,
    group_id   TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE summaries (
    id           TEXT PRIMARY KEY NOT NULL,
    rev          INTEGER NOT NULL DEFAULT 1,
    kind         TEXT NOT NULL,                      -- daily|weekly
    period       TEXT NOT NULL,                      -- 2026-12-08 / 2026-W49
    content      TEXT NOT NULL,                      -- md
    generated_at TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    deleted_at   TEXT NULL,
    ext          TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE executions (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    task_id    TEXT NULL,
    session_id TEXT NOT NULL,
    runner     TEXT NOT NULL,
    status     TEXT NOT NULL,                        -- running|done|failed|lost
    started_at TEXT NOT NULL,
    ended_at   TEXT NULL,
    summary    TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_executions_task ON executions(task_id, status);

CREATE TABLE subscriptions (
    id         TEXT PRIMARY KEY NOT NULL,
    rev        INTEGER NOT NULL DEFAULT 1,
    url        TEXT NOT NULL,
    events     TEXT NOT NULL DEFAULT '[]',           -- JSON array
    secret_ref TEXT NULL,                            -- 仅存引用，不存明文（ADR-0008）
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT NULL,
    ext        TEXT NOT NULL DEFAULT '{}'
);

-- ---------- 变更日志与批次 ----------

CREATE TABLE mutations (
    id         TEXT PRIMARY KEY NOT NULL,            -- 客户端 UUIDv7 = 幂等键
    kind       TEXT NOT NULL,                        -- user|ingest|undo|system
    undo_of    TEXT NULL,                            -- kind=undo 时指向被撤批次
    request    TEXT NOT NULL,                        -- 规范化请求体（幂等比对）
    result     TEXT NOT NULL,                        -- 首次响应副本（幂等重放原样返回）
    undone_by  TEXT NULL,                            -- 被哪个 undo 批次撤销（唯一）
    created_at TEXT NOT NULL,
    applied_at TEXT NOT NULL,
    undone_at  TEXT NULL,
    CHECK (kind IN ('user','ingest','undo','system')),
    CHECK (undone_by IS NULL OR undo_of IS NULL)
);
CREATE INDEX idx_mutations_kind ON mutations(kind, applied_at);

CREATE TABLE changes (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,   -- 全局单调游标（ADR-0001）
    mutation_id TEXT NOT NULL REFERENCES mutations(id),
    entity      TEXT NOT NULL,                       -- task|item|group|...
    entity_id   TEXT NOT NULL,
    op          TEXT NOT NULL,                       -- 产生它的 Op 名
    fields      TEXT NOT NULL,                       -- JSON {"f":{"was":…,"now":…}}
    hlc         TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    at          TEXT NOT NULL
);
CREATE INDEX idx_changes_entity ON changes(entity, entity_id);
CREATE INDEX idx_changes_mutation ON changes(mutation_id);

-- ---------- 领域设置（设备设置不在本库） ----------
CREATE TABLE settings (
    key        TEXT PRIMARY KEY NOT NULL,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL
);