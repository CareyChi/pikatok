INSERT INTO local_runtime_sessions (session_id, title) VALUES
  ('00000000-0000-4000-8000-000000000001', '示例标题'),
  ('00000000-0000-4000-8000-000000000002', NULL);

-- 基准时间 T = 1767571200000（2026-01-05T00:00:00Z）。raw 列为虚构的用量对象，只作结构占位。
INSERT INTO local_runtime_token_usage (id, session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd, raw) VALUES
  -- 带推理与缓存读取的一次调用。
  (1, '00000000-0000-4000-8000-000000000001', 'mavis', 'pi-agent', 'turn-example-001', 'example-vendor/example-model-a', 1767571260000, 1000, 300, 120, 4000, 0, 0, '{"input":1000,"output":300,"cacheRead":4000,"cacheWrite":0,"totalTokens":5300,"cost":{"total":0}}'),
  -- 写入缓存，毫秒级时间。
  (2, '00000000-0000-4000-8000-000000000001', 'mavis', 'pi-agent', 'turn-example-001', 'example-vendor/example-model-a', 1767571320500, 2000, 500, 0, 0, 50, 0, '{"input":2000,"output":500,"cacheRead":0,"cacheWrite":50,"totalTokens":2550,"cost":{"total":0}}'),
  -- 另一会话、另一模型，推理与缓存都非零。
  (3, '00000000-0000-4000-8000-000000000002', 'worker', 'pi-agent', 'turn-example-002', 'example-vendor/example-model-b', 1767571380000, 10, 40, 5, 20, 0, 0, '{"input":10,"output":40,"cacheRead":20,"cacheWrite":0,"totalTokens":70,"cost":{"total":0}}'),
  -- 有费用记录。
  (4, '00000000-0000-4000-8000-000000000001', 'mavis', 'pi-agent', 'turn-example-003', 'example-vendor/example-model-a', 1767571500250, 800, 180, 30, 9000, 0, 0.0042, '{"input":800,"output":180,"cacheRead":9000,"cacheWrite":0,"totalTokens":9980,"cost":{"total":0.0042}}'),
  -- 输入为 0、全部由缓存读取。
  (5, '00000000-0000-4000-8000-000000000002', 'worker', 'pi-agent', 'turn-example-004', 'example-vendor/example-model-b', 1767571560000, 0, 25, 0, 1000, 0, NULL, '{"input":0,"output":25,"cacheRead":1000,"cacheWrite":0,"totalTokens":1025,"cost":{"total":0}}'),
  -- 另一代理，无推理与缓存。
  (6, '00000000-0000-4000-8000-000000000003', 'bunny', 'pi-agent', 'turn-example-005', 'example-vendor/example-model-a', 1767571620000, 300, 60, 0, 0, 0, 0, '{"input":300,"output":60,"cacheRead":0,"cacheWrite":0,"totalTokens":360,"cost":{"total":0}}');

UPDATE local_runtime_sessions SET updated_at_ms=1767607200000;
UPDATE local_runtime_sessions SET parent_session_id='00000000-0000-4000-8000-000000000001' WHERE session_id='00000000-0000-4000-8000-000000000002';
INSERT INTO local_runtime_message_rows (id, session_id, role, created_at_ms, data_json) VALUES (1,'00000000-0000-4000-8000-000000000002','user',1767607200001,'{"msg_content": "<system-reminder>fixture generated reminder</system-reminder>"}');
INSERT INTO local_runtime_message_rows (id, session_id, role, created_at_ms, data_json) VALUES (2,'00000000-0000-4000-8000-000000000002','user',1767607200002,'{"msg_content": "  Look\n at this 🍊 orchard   tree"}');
