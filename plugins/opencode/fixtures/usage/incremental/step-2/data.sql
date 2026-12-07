-- 在第 1 步的库上追加：补全进行中的行、新增一行、改写已产出的行。
UPDATE session_message
SET time_updated = 1767657841000,
    data = '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"tool-calls","tokens":{"input":300,"output":60,"reasoning":10,"cache":{"read":500,"write":0}},"time":{"created":1767657715000,"completed":1767657840000}}'
WHERE id = 'msg_inc_02';

INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES
  ('msg_inc_04', 'ses_inc_a', 'assistant', 4, 1767657895000, 1767657901000,
   '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"stop","tokens":{"input":400,"output":80,"reasoning":0,"cache":{"read":0,"write":0}},"time":{"created":1767657895000,"completed":1767657900000}}');

-- 已产出的行被改写（tokens 变化）：以后写入的为准。
UPDATE session_message
SET time_updated = 1767657961000,
    data = '{"agent":"build","model":{"id":"example-model-a","providerID":"example-provider","variant":"high"},"content":[],"cost":0,"finish":"tool-calls","tokens":{"input":150,"output":20,"reasoning":5,"cache":{"read":300,"write":0}},"time":{"created":1767657655000,"completed":1767657660000}}'
WHERE id = 'msg_inc_01';

UPDATE session_v2 SET time_updated = 1767657961000 WHERE id = 'ses_inc_a';
