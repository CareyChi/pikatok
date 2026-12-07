-- 第一步的运行中行完成：完成时间晚于游标，开始时间早于游标，仍须读到。
UPDATE model_usage SET status = 'completed', completed_at = 1767571350000, input_tokens = 630, output_tokens = 60, reasoning_tokens = 10, cache_creation_input_tokens = 0, cache_read_input_tokens = 300 WHERE id = 'zc_i_02';

INSERT INTO model_usage (id, logical_request_id, attempt_index, session_id, turn_id, provider_id, model_id, status, started_at, completed_at, input_tokens, output_tokens, reasoning_tokens, cache_creation_input_tokens, cache_read_input_tokens) VALUES
  ('zc_i_04', 'lr_i_04', 0, 'ses_z_a', 'turn_i_04', 'example-provider', 'example-model-a', 'completed', 1767571330000, 1767571360000, 1100, 250, 0, 0, 100);
