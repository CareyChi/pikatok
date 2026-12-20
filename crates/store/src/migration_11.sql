CREATE TABLE session_info (
    plugin_id TEXT NOT NULL, session TEXT NOT NULL,
    title TEXT, title_ts INTEGER, prompt TEXT, parent TEXT,
    PRIMARY KEY (plugin_id, session)
) WITHOUT ROWID;

-- 记录来源；文件重置时重选仍在册文件中的候选，不误删其他文件提供的名称。
CREATE TABLE session_info_sources (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, file_id INTEGER NOT NULL REFERENCES files(id),
    plugin_id TEXT NOT NULL, session TEXT NOT NULL,
    title TEXT, title_ts INTEGER, title_seq INTEGER,
    prompt TEXT, prompt_seq INTEGER, parent TEXT, parent_seq INTEGER,
    UNIQUE (file_id, session)
);
CREATE INDEX session_info_sources_key ON session_info_sources(plugin_id,session);
CREATE INDEX usage_plugin_session_title ON usage_events(plugin_id,session,ts DESC,id DESC)
WHERE session_title IS NOT NULL AND trim(session_title) <> '';
