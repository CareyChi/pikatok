CREATE TABLE quota_accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    plugin_id TEXT NOT NULL,
    auto INTEGER NOT NULL,
    label TEXT NOT NULL,
    inputs TEXT NOT NULL,
    secret_refs TEXT NOT NULL,
    refresh_secs INTEGER,
    enabled INTEGER NOT NULL,
    sort INTEGER NOT NULL
);
CREATE UNIQUE INDEX quota_accounts_auto_plugin ON quota_accounts(plugin_id) WHERE auto = 1;

CREATE TABLE quota_snapshots (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES quota_accounts(id) ON DELETE CASCADE,
    item TEXT NOT NULL,
    label TEXT,
    ts INTEGER NOT NULL,
    used_ppm INTEGER,
    used TEXT,
    "limit" TEXT,
    unit TEXT NOT NULL,
    window_minutes INTEGER,
    resets_at INTEGER,
    amount TEXT,
    total TEXT,
    currency TEXT
);
CREATE INDEX quota_snapshots_account_item_ts ON quota_snapshots(account_id, item, ts);

CREATE TABLE quota_state (
    account_id INTEGER PRIMARY KEY REFERENCES quota_accounts(id) ON DELETE CASCADE,
    plan TEXT,
    fetched_at INTEGER,
    error_kind TEXT,
    error_message TEXT,
    error_at INTEGER
);

CREATE TABLE alerts_sent (
    account_id INTEGER NOT NULL REFERENCES quota_accounts(id) ON DELETE CASCADE,
    item TEXT NOT NULL,
    threshold TEXT NOT NULL,
    period INTEGER NOT NULL,
    PRIMARY KEY(account_id, item, threshold, period)
);

-- 使日志重读一次，补读额度表建立前未入库的被动额度。
UPDATE plugins SET usage_digest = NULL;
