-- 0007：tasks 补任务组列（ADR-0019）。
-- 子项：bundle_id 指向组行（父任务）的 id；组行本身 bundle_id 为 NULL。
ALTER TABLE tasks ADD COLUMN bundle_id TEXT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_bundle ON tasks(bundle_id);
