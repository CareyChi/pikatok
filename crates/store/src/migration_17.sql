-- 独立的请求计时来源，同时保留尚未匹配用量的计时记录。
CREATE TABLE request_timing_sources (
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    plugin_id TEXT NOT NULL,
    dedup BLOB NOT NULL,
    duration_ms INTEGER CHECK(duration_ms > 0),
    first_token_ms INTEGER CHECK(first_token_ms IS NULL OR (duration_ms IS NOT NULL AND first_token_ms >= 0 AND first_token_ms <= duration_ms)),
    PRIMARY KEY(file_id, dedup)
);
CREATE INDEX request_timing_sources_key ON request_timing_sources(plugin_id, dedup);

-- 位 1/2 分别表示当前显示耗时/首字来自独立来源，而不是原生用量。
ALTER TABLE usage_events ADD COLUMN timing_filled_mask INTEGER NOT NULL DEFAULT 0;
