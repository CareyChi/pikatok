-- 虚构样本库的表结构：只含接入所需的列，列名与 ZCode 的 model_usage、session 表一致，类型为推断。
-- 样本库由 build.mjs 按各用例的 data.sql 生成，见该脚本开头的说明。
CREATE TABLE `session` (
  `id` text PRIMARY KEY,
  `directory` text NOT NULL
);

CREATE TABLE `model_usage` (
  `id` text PRIMARY KEY,
  `logical_request_id` text NOT NULL,
  `attempt_index` integer NOT NULL,
  `session_id` text NOT NULL,
  `turn_id` text NOT NULL,
  `provider_id` text NOT NULL,
  `model_id` text NOT NULL,
  `status` text NOT NULL,
  `started_at` integer NOT NULL,
  `completed_at` integer,
  `input_tokens` integer,
  `output_tokens` integer,
  `reasoning_tokens` integer,
  `cache_creation_input_tokens` integer,
  `cache_read_input_tokens` integer
);
