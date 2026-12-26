-- 虚构样本库的表结构：含用量表与会话标题所需的列。
-- 样本库由 build.mjs 按各用例的 data.sql 生成，见该脚本开头的说明。
CREATE TABLE local_runtime_token_usage (
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL,
  agent_name TEXT NOT NULL,
  framework_type TEXT NOT NULL,
  turn_id TEXT,
  model TEXT,
  ts INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL,
  output_tokens INTEGER NOT NULL,
  reasoning_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL,
  cache_write_tokens INTEGER NOT NULL,
  cost_usd REAL,
  raw TEXT
);

CREATE TABLE local_runtime_sessions (
  session_id TEXT PRIMARY KEY,
  title TEXT,
  parent_session_id TEXT,
  updated_at_ms INTEGER
);

CREATE TABLE local_runtime_message_rows (
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  data_json TEXT NOT NULL
);
