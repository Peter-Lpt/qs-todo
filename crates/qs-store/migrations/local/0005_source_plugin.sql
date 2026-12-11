-- local.db v5：sources.kind → plugin_id（ADR-0021/0023，只做加法）。
-- kind 列保留（旧客户端读），同时写 plugin_id；旧值按 qs-integrations::normalize_id 的口径
-- 在应用层升级（这里先原样复制，不在 SQL 里写死产品名）。

ALTER TABLE sources ADD COLUMN plugin_id TEXT NOT NULL DEFAULT '';
UPDATE sources SET plugin_id = kind WHERE plugin_id = '' AND kind <> '';
CREATE INDEX idx_sources_plugin ON sources(plugin_id);
