-- 基准时间 T = 1767571200000（2026-01-05T00:00:00Z）。
INSERT INTO session (id, directory) VALUES
  ('ses_z_a', '/synthetic/project-z-a'),
  ('ses_z_b', '/synthetic/project-z-b');

INSERT INTO model_usage (id, logical_request_id, attempt_index, session_id, turn_id, provider_id, model_id, status, started_at, completed_at, input_tokens, output_tokens, reasoning_tokens, cache_creation_input_tokens, cache_read_input_tokens) VALUES
  -- 完整记录：缓存读写与推理都非零；输入含缓存，扣除后为 1000。
  ('zc_b_01', 'lr_b_01', 0, 'ses_z_a', 'turn_b_01', 'example-provider', 'example-model-a', 'completed', 1767571200000, 1767571260000, 5050, 400, 120, 50, 4000),
  -- 缓存字段为空：按 0 计。
  ('zc_b_02', 'lr_b_02', 0, 'ses_z_a', 'turn_b_02', 'example-provider', 'example-model-a', 'completed', 1767571260000, 1767571320000, 2000, 500, 0, NULL, NULL),
  -- 另一个会话、另一个模型与服务商。
  ('zc_b_03', 'lr_b_03', 0, 'ses_z_b', 'turn_b_03', 'example-other', 'example-model-b', 'completed', 1767571320000, 1767571380000, 30, 45, 5, 0, 20),
  -- 运行中：没有完成时间与用量，不计。
  ('zc_b_04', 'lr_b_04', 0, 'ses_z_a', 'turn_b_04', 'example-provider', 'example-model-a', 'running', 1767571380000, NULL, NULL, NULL, NULL, NULL, NULL),
  -- 会话行缺失：没有工作目录；写入缓存的 token 全部计为缓存写入。
  ('zc_b_05', 'lr_b_05', 0, 'ses_z_missing', 'turn_b_05', 'example-provider', 'example-model-a', 'completed', 1767571380000, 1767571440000, 1200, 80, 0, 900, 0);
