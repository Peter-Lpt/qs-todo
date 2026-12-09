-- local.db schema v1（设备库：不离开本机、不进同步）
-- 写入经 device 模块；不写 changes、不涨 rev、不发事件（ADR-0005 I5-2）。

PRAGMA user_version = 1;

CREATE TABLE meta (
    key        TEXT PRIMARY KEY NOT NULL,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE cursors (
    source_id  TEXT PRIMARY KEY NOT NULL,
    cursor     TEXT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE execution_heartbeats (
    execution_id TEXT PRIMARY KEY NOT NULL,
    heartbeat_at TEXT NOT NULL
);

-- 集成/源注册表（ADR-0012：只存结构 + 凭据引用）
CREATE TABLE sources (
    id         TEXT PRIMARY KEY NOT NULL,
    kind       TEXT NOT NULL,
    name       TEXT NOT NULL,
    enabled    INTEGER NOT NULL DEFAULT 1,
    config     TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE page_state (
    key        TEXT PRIMARY KEY NOT NULL,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE usage_samples (
    id         TEXT PRIMARY KEY NOT NULL,
    source_id  TEXT NOT NULL,
    metric     TEXT NOT NULL,
    value      REAL NOT NULL,
    at         TEXT NOT NULL
);
CREATE INDEX idx_usage_at ON usage_samples(at);

CREATE TABLE system_samples (
    id          TEXT PRIMARY KEY NOT NULL,
    metric      TEXT NOT NULL,
    value       REAL NOT NULL,
    at          TEXT NOT NULL
);
CREATE INDEX idx_system_at ON system_samples(at);