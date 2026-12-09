-- sources 兼作集成注册表（ADR-0012）。
-- config_schema 驱动设置页渲染；credential_ref 只存引用；status 为设备态 JSON。
ALTER TABLE sources ADD COLUMN config_schema TEXT NOT NULL DEFAULT '{}';
ALTER TABLE sources ADD COLUMN credential_ref TEXT NULL;
ALTER TABLE sources ADD COLUMN status TEXT NOT NULL DEFAULT '{}';
