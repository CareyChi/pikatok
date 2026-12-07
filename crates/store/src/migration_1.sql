CREATE TABLE plugins (
    id TEXT PRIMARY KEY NOT NULL,
    enabled INTEGER NOT NULL,
    approved_digest TEXT,
    extra_roots TEXT NOT NULL,
    usage_digest TEXT,
    dedup_digest TEXT
);
CREATE TABLE files (
    id INTEGER PRIMARY KEY,
    plugin_id TEXT NOT NULL,
    stream_id TEXT NOT NULL,
    path TEXT NOT NULL,
    file_key TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    cursor TEXT,
    context TEXT,
    bad_records INTEGER NOT NULL,
    last_error TEXT,
    inapplicable INTEGER NOT NULL,
    read_at INTEGER NOT NULL,
    UNIQUE(plugin_id, stream_id, path)
);
CREATE TABLE projects (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE
);
CREATE TABLE usage_events (
    id INTEGER PRIMARY KEY,
    plugin_id TEXT NOT NULL,
    file_id INTEGER NOT NULL REFERENCES files(id),
    dedup BLOB NOT NULL,
    ts INTEGER NOT NULL,
    model TEXT NOT NULL,
    provider TEXT,
    service_tier TEXT NOT NULL DEFAULT 'standard',
    session TEXT,
    project_id INTEGER REFERENCES projects(id),
    subagent INTEGER NOT NULL,
    granularity INTEGER NOT NULL,
    input INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    output INTEGER NOT NULL,
    reasoning INTEGER NOT NULL,
    reported_cost INTEGER,
    reported_currency TEXT,
    status INTEGER NOT NULL,
    price_model TEXT,
    price_from TEXT,
    tier INTEGER,
    currency TEXT,
    cost INTEGER,
    UNIQUE(plugin_id, dedup)
);
CREATE INDEX usage_events_ts ON usage_events(ts);
CREATE INDEX usage_events_plugin_ts ON usage_events(plugin_id, ts);
CREATE INDEX usage_events_model_ts ON usage_events(model, ts);
CREATE INDEX usage_events_project_ts ON usage_events(project_id, ts);
CREATE INDEX usage_events_session_ts ON usage_events(session, ts);
CREATE INDEX usage_events_file ON usage_events(file_id);
CREATE INDEX usage_events_provider_model_price ON usage_events(provider, model, price_model);
CREATE INDEX usage_events_unpriced ON usage_events(status) WHERE status <> 0;
CREATE INDEX usage_events_high_tier ON usage_events(ts) WHERE tier >= 1;
CREATE TABLE daily_rollup (
    day TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    model TEXT NOT NULL,
    project_id INTEGER NOT NULL,
    status INTEGER NOT NULL,
    tier INTEGER NOT NULL,
    currency TEXT NOT NULL,
    requests INTEGER NOT NULL,
    input INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    output INTEGER NOT NULL,
    reasoning INTEGER NOT NULL,
    cost INTEGER NOT NULL,
    PRIMARY KEY(day, plugin_id, model, project_id, status, tier, currency)
);
CREATE TABLE app_state (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
