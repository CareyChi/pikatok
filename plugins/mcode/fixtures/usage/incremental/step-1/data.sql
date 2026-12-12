INSERT INTO local_runtime_sessions (session_id, title) VALUES
  ('00000000-0000-4000-8000-000000000001', '示例标题'),
  ('00000000-0000-4000-8000-000000000002', NULL);

-- 增量用例第一步：写入 id 1–3。基准时间与 basic 相同。
INSERT INTO local_runtime_token_usage (id, session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd, raw) VALUES
  (1, '00000000-0000-4000-8000-000000000001', 'mavis', 'pi-agent', 'turn-example-001', 'example-vendor/example-model-a', 1767571260000, 1000, 300, 120, 4000, 0, 0, '{"input":1000,"output":300,"cacheRead":4000,"cacheWrite":0,"totalTokens":5300,"cost":{"total":0}}'),
  (2, '00000000-0000-4000-8000-000000000001', 'mavis', 'pi-agent', 'turn-example-001', 'example-vendor/example-model-a', 1767571320500, 2000, 500, 0, 0, 50, 0, '{"input":2000,"output":500,"cacheRead":0,"cacheWrite":50,"totalTokens":2550,"cost":{"total":0}}'),
  (3, '00000000-0000-4000-8000-000000000002', 'worker', 'pi-agent', 'turn-example-002', 'example-vendor/example-model-b', 1767571380000, 10, 40, 5, 20, 0, 0, '{"input":10,"output":40,"cacheRead":20,"cacheWrite":0,"totalTokens":70,"cost":{"total":0}}');
