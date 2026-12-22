CREATE TABLE IF NOT EXISTS reprice_run (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    target TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS reprice_work (
    plugin_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    has_provider INTEGER NOT NULL CHECK(has_provider IN (0, 1)),
    model TEXT NOT NULL,
    applied TEXT,
    PRIMARY KEY(plugin_id, provider, has_provider, model)
) WITHOUT ROWID;
DROP INDEX IF EXISTS usage_events_provider_model_price;
CREATE INDEX usage_events_provider_model_price ON usage_events(provider, model, price_model, plugin_id);
CREATE TABLE IF NOT EXISTS reprice_ingest (
    plugin_id TEXT NOT NULL,
    dedup BLOB NOT NULL,
    target TEXT NOT NULL,
    PRIMARY KEY(plugin_id, dedup),
    FOREIGN KEY(plugin_id, dedup) REFERENCES usage_events(plugin_id, dedup) ON DELETE CASCADE
) WITHOUT ROWID;
