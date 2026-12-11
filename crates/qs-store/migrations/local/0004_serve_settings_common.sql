-- local.db v4：集成通用配置（设备本地、不进同步）。
-- JSON object 文本；键的语义由 qs-integrations 解释（timeout_ms/python/脚本路径…）。

ALTER TABLE serve_settings ADD COLUMN integration_common TEXT NOT NULL DEFAULT '{}';
