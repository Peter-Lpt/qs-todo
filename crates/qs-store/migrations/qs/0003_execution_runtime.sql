-- 0003：执行/会话模型补运行时列（心跳 + 设备归属）。
ALTER TABLE executions ADD COLUMN heartbeat_at TEXT NULL;
ALTER TABLE executions ADD COLUMN device_id TEXT NULL;

CREATE INDEX idx_executions_status_heartbeat ON executions(status, heartbeat_at);
