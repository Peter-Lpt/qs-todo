-- 0008：外部状态回写 / 对账（ADR-0022）。
-- 只做加法：旧列一个不动，未知字段由 ext 保留。
-- items.status 保持为「本地三态」new|read|triaged；外部状态拆到 external_status/external_state。

ALTER TABLE items ADD COLUMN external_status TEXT NULL;      -- 源侧原始状态字符串（如 active）
ALTER TABLE items ADD COLUMN external_state TEXT NULL;       -- open|closed|cancelled|other（manifest.status_map 映射）
ALTER TABLE items ADD COLUMN external_updated_at TEXT NULL;  -- 源侧更新时间（与 source_updated_at 同源，保留旧列）
ALTER TABLE items ADD COLUMN content_hash TEXT NULL;          -- 规范化内容指纹：stale 判定不再只看时间
ALTER TABLE items ADD COLUMN last_applied_seq INTEGER NOT NULL DEFAULT 0; -- 对账写回的 changes.seq（守护手改判据）

CREATE INDEX idx_items_external_state ON items(source_id, external_state);

-- task ↔ 外部对象映射（多对一：一个 task 可合并多个外部对象；task_id NULL = 软解绑）。
CREATE TABLE external_links (
    id          TEXT PRIMARY KEY NOT NULL,
    rev         INTEGER NOT NULL DEFAULT 1,
    source_id   TEXT NOT NULL,
    external_id TEXT NOT NULL,
    task_id     TEXT NULL,
    unlinked_at TEXT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    deleted_at  TEXT NULL,
    ext         TEXT NOT NULL DEFAULT '{}',
    -- 上次同步时任务的 updated_at：之后任务若被改过 = 用户手改，complete 策略跳过（ADR-0022）。
    last_task_updated_at TEXT NULL,
    last_outcome         TEXT NULL,
    last_reason          TEXT NULL,
    last_synced_at       TEXT NULL,
    UNIQUE (source_id, external_id)
);
CREATE INDEX idx_external_links_task ON external_links(task_id, unlinked_at);

-- 回填：已有 tasks.source_id/external_id 视为人工建立的映射。
INSERT OR IGNORE INTO external_links (id, source_id, external_id, task_id, created_at, updated_at)
SELECT 'el-' || id, source_id, external_id, id, created_at, updated_at
FROM tasks
WHERE source_id IS NOT NULL AND external_id IS NOT NULL AND deleted_at IS NULL;

-- 对账审计：每次决策一行（applied/suggested/skipped_user/already_done/policy_ignore/no_task）。
CREATE TABLE reconciliations (
    id          TEXT PRIMARY KEY NOT NULL,
    source_id   TEXT NOT NULL,
    external_id TEXT NOT NULL,
    task_id     TEXT NULL,
    outcome     TEXT NOT NULL,
    reason      TEXT NOT NULL,
    mutation_id TEXT NULL,
    created_at  TEXT NOT NULL
);
CREATE INDEX idx_reconciliations_source ON reconciliations(source_id, created_at);
