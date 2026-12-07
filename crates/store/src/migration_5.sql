-- 配置 id 不复用：删除配置后，旧切换记录不会归到新配置上。
CREATE TABLE profiles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL,
    name TEXT NOT NULL,
    base_url TEXT,
    secret_ref TEXT,
    models TEXT NOT NULL,
    extra TEXT NOT NULL,
    multiplier_ppm INTEGER NOT NULL,
    sort INTEGER NOT NULL
);

-- profile_id 不设外键：切换记录是历史，删除配置时保持原样。
CREATE TABLE switch_log (
    id INTEGER PRIMARY KEY,
    target TEXT NOT NULL,
    profile_id INTEGER,
    ts INTEGER NOT NULL,
    hash_before TEXT NOT NULL,
    hash_after TEXT NOT NULL,
    written_keys TEXT NOT NULL
);
CREATE INDEX switch_log_target_ts ON switch_log(target, ts);
