-- 基准时间 T = 1767571200000（2026-01-05T00:00:00Z），行按 time_updated 升序排列。
INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated) VALUES
  ('ses_basic_a', 'prj_example', 'slug-a', '/synthetic/project-a', '示例标题', '2.2.6', 1767571200000, 1767571800000),
  ('ses_basic_b', 'prj_example', 'slug-b', '/synthetic/project-b', NULL, '2.2.6', 1767571200000, 1767571800000);

INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES
  -- 用户消息与空闲、合成记录：没有用量，由查询的 type 条件排除。
  ('msg_basic_u01', 'ses_basic_a', 'user', 1, 1767571200000, 1767571201000,
   '{"text":"placeholder","files":[],"agents":[],"time":{"created":1767571200000}}'),
  ('msg_basic_i01', 'ses_basic_a', 'idle', 2, 1767571201000, 1767571201500,
   '{"outcome":"succeeded","time":{"created":1767571201000}}'),
  ('msg_basic_s01', 'ses_basic_a', 'synthetic', 3, 1767571202000, 1767571202500,
   '{"text":"placeholder","time":{"created":1767571202000}}'),
  -- 完整记录：缓存读写与推理都非零。
  ('msg_basic_a01', 'ses_basic_a', 'assistant', 4, 1767571255000, 1767571261000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[{"type":"text","text":"placeholder","time":{"created":1767571255000,"completed":1767571259000}}],"cost":0,"finish":"stop","rawFinish":"stop","tokens":{"input":1000,"output":300,"reasoning":120,"cache":{"read":4000,"write":50}},"time":{"created":1767571255000,"firstToken":1767571255250,"streamed":1767571259000,"completed":1767571260000}}'),
  -- 推理与缓存都为 0。
  ('msg_basic_a02', 'ses_basic_a', 'assistant', 5, 1767571315000, 1767571321000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[{"type":"text","text":"placeholder","time":{"created":1767571315000,"completed":1767571319000}}],"cost":0,"finish":"tool-calls","rawFinish":"tool_calls","tokens":{"input":2000,"output":500,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1767571315000,"streamed":1767571319000,"completed":1767571320000}}'),
  -- 另一个会话、另一个模型与服务商。
  ('msg_basic_b01', 'ses_basic_b', 'assistant', 1, 1767571375000, 1767571381000,
   '{"agent":"build","model":{"id":"example-model-b","providerID":"example-other","variant":"max"},"content":[{"type":"text","text":"placeholder","time":{"created":1767571375000,"completed":1767571379000}}],"cost":0,"finish":"stop","rawFinish":"stop","tokens":{"input":10,"output":40,"reasoning":5,"cache":{"read":20,"write":0}},"time":{"created":1767571375000,"streamed":1767571379000,"completed":1767571380000}}'),
  -- 中止的响应：有完成时间与错误，没有 tokens。
  ('msg_basic_a03', 'ses_basic_a', 'assistant', 6, 1767571435000, 1767571441000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"finish":"error","error":{"type":"aborted","message":"placeholder"},"time":{"created":1767571435000,"completed":1767571440000}}'),
  -- 进行中的响应：没有完成时间与 tokens。
  ('msg_basic_b02', 'ses_basic_b', 'assistant', 2, 1767571495000, 1767571500000,
   '{"agent":"build","model":{"id":"example-model-b","providerID":"example-other","variant":"max"},"content":[],"time":{"created":1767571495000}}'),
  -- tokens 缺少 reasoning：不合规，计为解析失败。
  ('msg_basic_a04', 'ses_basic_a', 'assistant', 7, 1767571555000, 1767571561000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"finish":"stop","tokens":{"input":5,"output":5,"cache":{"read":0,"write":0}},"time":{"created":1767571555000,"completed":1767571560000}}'),
  -- data 不是 JSON：计为解析失败。
  ('msg_basic_a05', 'ses_basic_a', 'assistant', 8, 1767571615000, 1767571620000, 'not json'),
  -- 完成的上下文压缩：tokens 在 data 根下，时间取创建时间。
  ('msg_basic_a06', 'ses_basic_a', 'compaction', 9, 1767571680000, 1767571691000,
   '{"status":"completed","reason":"auto","summary":"placeholder","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"cost":0,"tokens":{"input":800,"output":150,"reasoning":30,"cache":{"read":9000,"write":0}},"time":{"created":1767571680000}}'),
  -- 运行中的压缩：没有 tokens。
  ('msg_basic_a07', 'ses_basic_a', 'compaction', 10, 1767571700000, 1767571700500,
   '{"status":"running","reason":"manual","summary":"","time":{"created":1767571700000}}'),
  -- 失败的压缩：有 tokens 但没有 model，无法归属模型，不产出。
  ('msg_basic_a08', 'ses_basic_a', 'compaction', 11, 1767571720000, 1767571720500,
   '{"status":"failed","reason":"auto","error":{"type":"unknown","message":"placeholder"},"cost":0,"tokens":{"input":50,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1767571720000}}'),
  -- 所属会话行缺失：仍产出记录，但没有工作目录。
  ('msg_basic_x01', 'ses_basic_missing', 'assistant', 1, 1767571795000, 1767571801000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"stop","tokens":{"input":7,"output":8,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1767571795000,"completed":1767571800000}}');

UPDATE session_v2 SET parent_id='ses_basic_a' WHERE id='ses_basic_b';
