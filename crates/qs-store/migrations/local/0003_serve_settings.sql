-- local.db v3：服务端行为设置（设备本地、不进同步）。
-- 单行表：id 固定 1；poll_interval_seconds = 0 表示关闭自动拉取。

CREATE TABLE serve_settings (
    id                    INTEGER PRIMARY KEY CHECK (id = 1),
    poll_interval_seconds INTEGER NOT NULL DEFAULT 0,
    updated_at            TEXT NOT NULL
);