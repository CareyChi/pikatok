-- 基准时间 D = 1767657600000（2026-01-06T00:00:00Z）。
INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated) VALUES
  ('ses_inc_a', 'prj_example', 'slug-inc', '/synthetic/project-a', '示例标题', '2.2.6', 1767657600000, 1767657781000);

INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES
  ('msg_inc_01', 'ses_inc_a', 'assistant', 1, 1767657655000, 1767657661000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"tool-calls","tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":300,"write":0}},"time":{"created":1767657655000,"completed":1767657660000}}'),
  -- 进行中：此时没有完成时间与 tokens，下一步才补全。
  ('msg_inc_02', 'ses_inc_a', 'assistant', 2, 1767657715000, 1767657721000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"time":{"created":1767657715000}}'),
  -- 本步最后一行：下一步的查询会因 >= 游标再次读到它。
  ('msg_inc_03', 'ses_inc_a', 'assistant', 3, 1767657775000, 1767657781000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"stop","tokens":{"input":200,"output":40,"reasoning":0,"cache":{"read":0,"write":10}},"time":{"created":1767657775000,"completed":1767657780000}}');
