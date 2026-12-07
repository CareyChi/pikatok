-- 基准时间 T = 1767571200000（2026-01-05T00:00:00Z）。
INSERT INTO session (id, directory) VALUES
  ('ses_z_a', '/synthetic/project-z-a'),
  ('ses_z_b', '/synthetic/project-z-b');

INSERT INTO model_usage (id, logical_request_id, attempt_index, session_id, turn_id, provider_id, model_id, status, started_at, completed_at, input_tokens, output_tokens, reasoning_tokens, cache_creation_input_tokens, cache_read_input_tokens) VALUES
  ('zc_i_01', 'lr_i_01', 0, 'ses_z_a', 'turn_i_01', 'example-provider', 'example-model-a', 'completed', 1767571200000, 1767571260000, 5050, 400, 120, 50, 4000),
  -- 运行中：开始时间早于下一行的完成时间，本步不计，第二步完成后读到。
  ('zc_i_02', 'lr_i_02', 0, 'ses_z_b', 'turn_i_02', 'example-other', 'example-model-b', 'running', 1767571210000, NULL, NULL, NULL, NULL, NULL, NULL),
  ('zc_i_03', 'lr_i_03', 0, 'ses_z_b', 'turn_i_03', 'example-other', 'example-model-b', 'completed', 1767571220000, 1767571300000, 30, 45, 5, 0, 20);
