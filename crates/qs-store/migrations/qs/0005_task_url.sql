-- 0005：tasks 补齐原文链接列（GUI 任务行展示来源 url / 分诊转待办回写来源链接）。
ALTER TABLE tasks ADD COLUMN url TEXT NULL;