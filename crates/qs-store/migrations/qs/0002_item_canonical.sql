-- 0002：items 补齐 canonical item 字段（ADR-0012）。
-- 0001 的 items 是收件箱骨架；ingest 落库需要 summary/priority/due_at/actor/tags/source_updated_at/group_hint。
ALTER TABLE items ADD COLUMN summary TEXT NULL;
ALTER TABLE items ADD COLUMN priority TEXT NULL;
ALTER TABLE items ADD COLUMN due_at TEXT NULL;
ALTER TABLE items ADD COLUMN actor TEXT NULL;
ALTER TABLE items ADD COLUMN tags TEXT NULL;               -- JSON array 文本
ALTER TABLE items ADD COLUMN source_updated_at TEXT NULL;  -- 源侧更新时间（staleness 判定）
ALTER TABLE items ADD COLUMN group_hint TEXT NULL;
