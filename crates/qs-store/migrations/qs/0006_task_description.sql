-- 0006：tasks 补描述列（任务详情抽屉「描述」；纯文本，可为 NULL）。
ALTER TABLE tasks ADD COLUMN description TEXT NULL;
