# 内置插件清单与来源核实

本文件列出 pikatok 内置的全部插件，以及编写每个插件所依据的来源事实（日志位置、格式、字段、接口）。插件的写法见 [plugin-spec.md](plugin-spec.md)，任务见 [dev-core.md](dev-core.md) §7（G 任务）。

## 1. 核实状态

- 第三方客户端的日志格式与额度接口都不是公开契约，会随客户端版本变化。本文件的事实来自两类来源：本机真实数据与官方文档（一手），以及 cc-switch 4.0.49（提交 `def5f2a`，2026-12-06）的实现所反映的格式（二手，只作线索）。
- 每个条目标注状态：**待核实**（只有二手线索）或 **已核实（日期，客户端版本）**。G 任务开工第一步核实对应条目，把结论交主会话更新本文件后再写插件。
- 核实用的真实样本只在本机只读使用，不入库；入库的样本按 [plugin-spec.md](plugin-spec.md) §9.3 虚构化。
- 字段路径写成 JSON Pointer 形式，相对于一条记录。

## 2. 用量插件

| 插件 id | Agent 客户端 | 格式 | 被动额度 | 批次 | 状态 |
| --- | --- | --- | --- | --- | --- |
| `claude-code` | Claude Code | jsonl | — | P1 | 已核实（2026-12-07，2.1.316–2.1.337） |
| `codex` | Codex CLI | jsonl（含 zstd） | 有 | P1 | 已核实（2026-12-07，0.166.0–0.172.0） |
| `gemini-cli` | Gemini CLI | jsonl、json（旧版） | — | P1 | 部分核实（2026-12-07，无本机数据，依据上游源码） |
| `opencode` | OpenCode | sqlite | — | P1 | 已核实（2026-12-07，2.2.6，仅新版表结构） |
| `grok-build` | Grok Build | jsonl | — | P4 | 待核实 |
| `pi` | Pi | jsonl | — | P4 | 待核实 |
| `oh-my-pi` | Oh My Pi | jsonl | — | P4 | 待核实（目录未知） |
| `mcode` | MCode | sqlite | — | P4 | 待核实 |
| `antigravity` | Antigravity（agy） | jsonl | — | P4 | 待核实 |
| `kimi-code` | Kimi Code | jsonl | — | P4 | 待核实 |
| `zcode` | ZCode | sqlite | — | P4 | 待核实 |
| `qoder` | Qoder CLI（国际版） | jsonl | — | P4 | 待核实 |
| `qoder-cn` | Qoder CLI（国内版） | jsonl | — | P4 | 待核实 |
| `copilot-cli` | GitHub Copilot CLI | jsonl | — | P4 | 待核实 |
| `workbuddy` | WorkBuddy | jsonl | — | P4 | 待核实 |
| `codebuddy` | CodeBuddy CLI | jsonl | — | P4 | 待核实 |
| `codebuddy-ide` | CodeBuddy IDE 插件 | json | — | P4 | 待核实 |
| `deepseek-harness` | DeepSeek Harness | jsonl（含 zstd） | — | P4 | 待核实 |

### 2.1 `claude-code`

- 根目录：`CLAUDE_CONFIG_DIR`（独占）；否则 `{home}/.claude`、`{home}/.config/claude`。
- 文件：`projects/**/*.jsonl`（含 `<会话>/subagents/` 与其下 `workflows/` 中的子代理记录）。
- 记录：`/type` = `assistant`，`/message/id` 与 `/message/usage` 存在，`/message/model` ≠ `<synthetic>`。`<synthetic>` 记录没有 `/requestId` 且 token 全 0，必须由 `ne` 条件过滤，否则因去重键缺失计为解析失败。
- 映射：时间 `/timestamp`（rfc3339，毫秒，UTC）；模型 `/message/model`；会话 `/sessionId`；工作目录 `/cwd`；子代理 `/isSidechain`（子代理文件均为 `true`）；服务层级先看 `/message/usage/speed`（`fast` 映射为 `fast`），否则取 `/message/usage/service_tier`（实测只见 `standard`）。
- token（输入不含缓存）：`input` = `/message/usage/input_tokens`；`cache_read` = `cache_read_input_tokens`；`cache_write_1h` = `cache_creation/ephemeral_1h_input_tokens`；`cache_write_5m` = `cache_creation/ephemeral_5m_input_tokens`，没有细分时为 `cache_creation_input_tokens − 1h 部分`；`output` = `output_tokens`（含推理）；`reasoning` = `output_tokens_details/thinking_tokens`（可选，实测恒不大于 `output_tokens`）。
- 不得使用：`usage/iterations` 数组，其元素与顶层用量相同，求和会重复计数。
- 去重：`/message/id` + `/requestId`；实测同一消息拆成多行时各行用量完全相同；流式中途写出的行可能偏小，故 `on_duplicate = "max"`（对相同值与 `ignore` 结果一致）。
- 备注：恢复与分叉会话会把旧记录复制进新文件，靠去重键合并。
- 核实记录（2026-12-07）：约 2 GB、1500 余个文件的本机数据，其中子代理文件占大多数；39237 个不同消息 id 对应 88999 行；同一 id 跨文件 15 个，用量全部相同；未见 `.zst` 文件与 `workflows/` 目录。

### 2.2 `codex`

- 根目录：`CODEX_HOME`（独占）；否则 `{home}/.codex`。
- 文件：明文流 `sessions/**/rollout-*.jsonl`，压缩流 `sessions/**/rollout-*.jsonl.zst` 与 `archived_sessions/*.zst`（两个数据流，两流规则相同；按压缩分流，便于显式声明 `compression`）。
- 记录结构：每行 `{timestamp, type, payload}`（另有 `ordinal`、`metadata`，不使用）。时间戳为 rfc3339，毫秒，UTC。
  - `type = session_meta`：只取文件内第一条（`ctx exists = false` 条件）。`set` 会话 `/payload/id`、工作目录 `/payload/cwd`、服务商 `/payload/model_provider`；子代理文件的 `/payload/source` 是含 `subagent` 的对象（普通会话为字符串），`/payload/parent_thread_id` 存在，据此 `set` 子代理标志，规则必须排在会话规则之前。分叉型子代理文件（实测 100 个）含第二条重放的父线程 `session_meta`，若取第二条，子代理用量会记到父会话名下且子代理标志变 `false`。子代理文件的 `id` 是子线程，`session_id` 是根会话。
  - `type = turn_context`：`set` 模型 `/payload/model`。
  - `type = event_msg` 且 `/payload/type = thread_settings_applied`：`set` 服务层级 `/payload/thread_settings/service_tier`（实测取值 `default`、`priority`；映射 `default`→`standard`、`priority`→`priority`、`fast`→`priority`、`flex`→`flex`，后两项来自官方源码，本机无样本）；该事件的 `/payload/thread_settings/model` 也有模型，与 `turn_context` 择一为准。
  - `type = event_msg` 且 `/payload/type = token_count` 且 `/payload/info` 非空：`emit`。
  - `type = token_usage_record` 与 token_count 同源，不得产出记录，否则重复计数。
- token（输入**含**缓存）：优先单次值 `/payload/info/last_token_usage`，没有时对 `/payload/info/total_token_usage` 求 `delta`（实测 `last_token_usage` 恒存在，`delta` 只是备用路径）。必须以单次值为准：7 个带 `history_base` 的延续文件继承了前文累计值，对累计值求 `delta` 会多算约 4000 万 input。单次值 `input` 与 `output` 都为 0 的记录（上下文快照，累计值不变）不产出。`input` = `input_tokens − cached_input_tokens`；`cache_read` = 缓存命中；`output` = `output_tokens`（已含推理，`total_tokens` = `input_tokens + output_tokens`）；`reasoning` = `reasoning_output_tokens`。`cache_write_input_tokens` 字段存在但实测恒为 0，不映射。
- 去重：会话 id + `total_token_usage/total_tokens`（文件内单调不降）；同值重复写出 `ignore`。同一会话 id 出现在多个文件，主要原因是分叉文件内重放的第二条 `session_meta`，另有 7 个延续文件（`history_base`）；按第一条 `session_meta` 取会话后，跨文件的（会话，累计值）重复为 0，文件内同值重复写出靠去重键合并。
- 已知口径：约 0.1% 的条目累计值相同而单次值不同，按去重键只保留第一条；累计值是权威计数（核对 83 个文件均与累计增量一致）。
- 被动额度：只取 `/payload/rate_limits/limit_id` = `codex` 的记录（另有 `premium` 桶，窗口全为 `null`，不得与 `primary` 混用）；`quota_time` 取行 `/timestamp`；`/payload/rate_limits/primary` 与 `secondary`（`optional`，可能为 `null`）的 `used_percent`、`window_minutes`（实测 300 与 10080）、`resets_at`（unix 秒整数）。`rate_limits` 本身也可为 `null`，`info` 为空时 `rate_limits` 仍可能有值。
- 核实记录（2026-12-07，0.166.0–0.173.0，官方最新发布 0.174.0）：本机 697 个文件（398 个 `.jsonl`、298 个 `.jsonl.zst`，`archived_sessions` 1 个 `.zst`）；去重后 25950 条请求，与独立脚本按（第一条 `session_meta` 的 id，`total_tokens`）去重求和的总数及「服务层级 × 是否子代理」四个分组全部一致；按线程取累计最大值求和的另一路核对，input、output、cache 差异分别约 0.05%、0.01%、0（分叉后被放弃的分支）。`last_usage_includes_reasoning` 在真、假、缺三种值下 `total_tokens` 都等于 `input + output`，输出已含推理。官方依据：`developers.openai.com/codex/config-advanced`（`CODEX_HOME`）与 `openai/codex` 仓库 `codex-rs/protocol/src/protocol.rs`（`TokenUsage`、`RateLimitWindow`，`used_percent` 为浮点且可超过 100）、`config_types.rs`（服务层级）。未验证：`flex`、`fast` 层级与小数或超 100 的 `used_percent` 只在虚构样本中验证；主动额度（G06）未核实。

### 2.3 `gemini-cli`

- 根目录：`GEMINI_CLI_HOME`（独占，实际目录为 `{env:GEMINI_CLI_HOME}/.gemini`）；否则 `{home}/.gemini`。
- 核实范围：本机没有该客户端的会话数据，以下依据上游源码与官方文档（2026-12-07），未经真实样本验证；G03 的样本由此推断后虚构，汇报写“仅样本验证”。
- 文件：当前版本写 `tmp/*/chats/session-*.jsonl`（只追加，首行是会话头，之后每条消息一行，同一消息有更新时整条重写一行；子代理会话在 `chats/<父会话 id>/` 下，本批不接入；`*.jsonl.tmp-*` 与 `logs.json` 不匹配）；旧版 `tmp/*/chats/session-*.json`（`json`，`records = "/messages"`，`document_context` 取会话 `/sessionId`）保留为第二个数据流。
- 记录：`/type` = `gemini`，且四项 token（`input`、`output`、`cached`、`thoughts`）不全为 0（`when` 中写 `any` 加四个 `gt = 0`）。`jsonl` 中以 `$set`、`$patch`、`$rewindTo` 为键的控制行不带 `/type`，不产出记录。会话头行含 `/sessionId` 与 `/projectHash`，只用于 `set` 会话。
- 映射：时间 `/timestamp`（rfc3339，毫秒，UTC）；模型 `/model`；消息 id `/id`；`jsonl` 的会话 id 取文件内记录的 `/sessionId`（`set` 到上下文，位置由虚构样本推断，待真实样本确认）；缺 `/model` 的行与 `cached` 大于 `input` 的行不产出，计为解析失败。
- token（输入**含**缓存）：`input` = `tokens/input − tokens/cached`；`cache_read` = `tokens/cached`；`output` = `tokens/output + tokens/thoughts`；`reasoning` = `tokens/thoughts`。`tokens/tool` 与 `tokens/total` 不映射。
- 去重：会话 id + 消息 id，`on_duplicate = "replace"`。
- 已知限制：上游把 token 附到“最后一条消息”，持久化形式是否经 `$patch` 控制行完成未核实；若如此，本插件对这类记录取不到 token。有样本后重新核实并补规则。
- 备注：日志中没有工作目录，目录名是项目路径的哈希，项目归属为“未知项目”；上游默认只保留最近 30 天的会话文件。

### 2.4 `opencode`

- 根目录：`OPENCODE_DB`（独占，`file = true`）；否则 `{env:XDG_DATA_HOME}/opencode/opencode.db`（独占，`file = true`），再否则 `{home}/.local/share/opencode/opencode.db`（全平台）。
- 数据流：只接入新版表 `session_message`（列 `id`、`session_id`、`type`、`seq`、`time_created`、`time_updated`、`data`，`data` 为 JSON）；用 `session_id` 关联 `session_v2` 取工作目录列 `directory`。旧版表 `message` 本机不存在、字段未核实，本批不接入，取得样本后另行添加。
  - 记录：`type` = `assistant`，且 `/data/time/completed` 与 `/data/tokens` 同时存在（有完成时间但无 `tokens` 的中止记录不产出）；`type` = `compaction` 的记录，`tokens` 位于 `data` 根下；运行中的记录没有 `tokens`，失败的记录没有 `model`，二者都不产出（状态在 `data.status`，由有无 `tokens` 与 `model` 自然区分，规则不加状态条件）。查询在 SQL 层只取 `type IN ('assistant', 'compaction')`（`user` 行可能含附件数据），并 `LEFT JOIN session_v2`，会话行缺失时记录无工作目录。其余 `type`（`user`、`idle`、`synthetic`、`system`、`model-switched`）没有 `tokens`，不产出。
  - 游标：`session_message.time_updated`（unix 毫秒，行被更新时变大），条件 `>= :cursor`；该列没有索引，每次变化对 `session_message` 做一次全表扫描。库为 WAL 模式，读取方式见 decisions.md D36。
- token（输入不含缓存，输出不含推理）：`input` = `tokens/input`；`output` = `tokens/output + tokens/reasoning`；`reasoning` = `tokens/reasoning`；`cache_read` = `tokens/cache/read`；`cache_write_5m` = `tokens/cache/write`（本机恒为 0，未经非零样本验证）。
- 其他：模型 `/data/model/id`、服务商 `/data/model/providerID`；时间 `/data/time/completed`（unix_ms，已核实），`compaction` 固定取 `/data/time/created`；工作目录取关联查询的 `directory` 列。`cost` 本机全为 0 且单位未核实，不映射 `reported_cost`。
- 去重：会话 id + 消息 id（`session_message.id`），`replace`（行先插入、流式结束时再更新）。
- 核实记录（2026-12-07，v2.2.6）：`opencode.db` 为 WAL 模式，约 70 MB；`session_message` 1341 行，其中 `assistant` 1267 行。

### 2.5 `grok-build`

- 根目录：`{home}/.grok`。文件：`{sessions,archived_sessions}/*/*/updates.jsonl`，会话 id 取所在目录名（`{ file = "parent" }`）。
- 记录：`/method` = `_x.ai/session/update`，`/params/update/sessionUpdate` = `turn_completed`，`usage` 为对象。
- 每个模型一条：`each = { path = "…/usage/modelUsage" }`，模型为键名；`input` = `inputTokens − cachedReadTokens`（输入含缓存读）；`cache_read` = `cachedReadTokens`；`output` = `outputTokens`（推理已含在内）；`reported_cost` = `costUsdTicks ÷ 10¹⁰`。
- 去重：会话 + `prompt_id` + 模型，`replace`。
- 待核实：记录完整路径；`modelUsage` 缺失时的顶层 `usage` 结构；是否需要等文件写完再读。

### 2.6 `pi` 与 `oh-my-pi`

- `pi` 根目录：`PI_CODING_AGENT_SESSION_DIR`（独占）；否则 `{home}/.pi/agent/settings.json` 的 `/sessionDir`（独占，`json_file`）；否则 `{env:PI_CODING_AGENT_DIR}/sessions`（独占）；否则 `{home}/.pi/agent/sessions`。`oh-my-pi` 目录待调研，格式与 Pi 相同。
- 记录：`/type` = `message` 且 `/message/role` 为 `assistant` 或 `toolResult` 且带 `usage`；或 `/type` 为 `compaction`、`branch_summary` 且带 `usage`；Oh My Pi 另有 `model_usage`。
- token（输入不含缓存）：`usage/input`、`output`、`cacheRead`、`cacheWrite`；`reported_cost` = `cost/total`；服务商 `provider`。
- 去重：条目 `id`；没有时用 `raw_hash`。

### 2.7 `mcode`

- 根目录：`MINIMAX_DATA_DIR`、`MAVIS_DATA_DIR`（独占）；否则 `{home}/.minimax`。文件：`v2/sqlite/runtime-state.sqlite`。
- 查询：表 `local_runtime_token_usage`，游标 `id`。
- token（输入不含缓存）：`input_tokens`；`output` = `output_tokens + reasoning_tokens`；`cache_read_tokens`；`cache_write_tokens`；`reported_cost` = `cost_usd`；时间 `ts`（格式待核实）。
- 去重：`id`。

### 2.8 `antigravity`

- 根目录：`{home}/.gemini` 下的 `antigravity-cli/brain`、`antigravity/brain`、`antigravity-ide/brain`、`antigravity-acp/brain`。文件：`*/.system_generated/logs/transcript_full.jsonl`，会话 id 取目录名。
- 记录：`/type` = `PLANNER_RESPONSE` 且 `/status` = `DONE`。
- token（输入不含缓存，输出含思考）：`input_tokens`、`output_tokens`、`cache_read_tokens`、`cache_write_tokens`。
- 去重：会话 + `step_index`。
- 待核实：没有 transcript 时数据在 `conversations/*.db`，表结构未知；模型字段可能缺失（缺失时模型记 `unknown`，计为未定价）。

### 2.9 `kimi-code`

- 根目录：`KIMI_CODE_HOME`（独占）；否则 `{home}/.kimi-code`。文件：`sessions/*/*/agents/*/wire.jsonl`。
- 记录（两种格式两条规则）：新版 `/type` = `context.append_loop_event` 且 `/event/type` = `step.end` 且带 `event/usage`；旧版 `agent.message.appended` 类事件中 `message/meta/usage`。
- token（输入不含缓存）：`inputOther`、`output`、`inputCacheRead`、`inputCacheCreation`；模型与服务商在 `meta/model`。
- 去重：服务商 + 消息 id；没有时 `raw_hash`。

### 2.10 `zcode`

- 根目录：`{home}/.zcode`。文件：`cli/db/db.sqlite`（WAL）。
- 查询：表 `model_usage`，游标用行的更新时间列（列名待核实），条件 `>= :cursor`，不过滤 `running`：运行中的行先入库，完成后更新时间变化被再次读到并 `replace`。表中没有更新时间列时只读已完成的行，以完成时间作游标。
- token：`input_tokens`、`output_tokens`（已含推理）、`reasoning_tokens`、`cache_read_input_tokens`、`cache_creation_input_tokens`；模型 `model_id`、服务商 `provider_id`；时间 `started_at`（unix_ms）；会话 `session_id`。
- 去重：`id`，`replace`（运行中的行完成后会更新）。

### 2.11 `qoder` 与 `qoder-cn`

- 根目录：国际版 `QODER_CONFIG_DIR`（独占）或 `{home}/.qoder`；国内版 `QODERCN_CONFIG_DIR`（独占）或 `{home}/.qoder-cn`。文件：`projects/**/*.jsonl`。
- 记录：`/type` = `assistant`，`/isApiErrorMessage` ≠ `true`，`/message/usage` 为对象。
- token：Anthropic 风格字段（同 `claude-code`）。
- 去重：`message/id`，没有时依次 `requestId`、`uuid`；同一消息多块是流式快照，`max`。
- 待核实：使用自定义 OpenAI 协议服务商时，`input_tokens` 是否包含缓存（是则需减去）。账户“积分”不是费用，不映射为 `reported_cost`。

### 2.12 `copilot-cli`

- 根目录：`COPILOT_HOME`（独占）；否则 `{home}/.copilot`。文件：`session-state/*/events.jsonl`，会话 id 取目录名。
- 记录：`/type` = `session.usage_record`。
- token（`inputTokens` 含缓存读写）：`input` 优先取 `copilotUsage/tokenDetails` 中 `tokenType = input` 的数（`find`），否则 `inputTokens − cacheReadTokens − cacheWriteTokens`；`cache_read`、`cache_write_5m`、`output` 对应字段；模型 `data/model`。
- 去重：会话 + 事件 `id`（没有时 `accounting/sequence`）。

### 2.13 `workbuddy` 与 `codebuddy`

- 根目录：`WORKBUDDY_CONFIG_DIR` / `CODEBUDDY_CONFIG_DIR`（独占）；否则 `{home}/.workbuddy` / `{home}/.codebuddy`。文件：`projects/*/*.jsonl` 与 `projects/*/*/subagents/*.jsonl`。
- 记录：带 `providerData/rawUsage` 的事件（CodeBuddy 另可回退 `providerData/usage`）。
- token（`prompt_tokens` 含缓存）：缓存读取 `prompt_cache_hit_tokens`、`cache_read_input_tokens`、`cached_tokens`、`prompt_tokens_details/cached_tokens` 中的最大值（`max`）；缓存写 `prompt_cache_write_tokens` 或 `cache_creation_input_tokens`；`input` = `prompt − 缓存读 − 缓存写`；`output` = `completion_tokens`（已含思考）；`reasoning` = `completion_thinking_tokens` 或 `completion_tokens_details/reasoning_tokens`。
- 模型：`providerData/model` 或 `requestModelId`，去掉 `custom-local:` 前缀（`regex`）。
- 去重：WorkBuddy 为会话 + 事件 `id`；CodeBuddy 为会话 + `messageId` + `stepSeq`。
- 备注：`credit` 是积分，不映射为费用。

### 2.14 `codebuddy-ide`

- 根目录：Windows `{local_data}`、macOS `{config}`、Linux `{data}` 下的 `CodeBuddyExtension`。文件：`Data/**/history/*/*/index.json`（`json`，`records = "/requests"`）。
- 记录：`/state` = `complete` 且 `/usage` 为对象。
- token：`input` = `inputTokens − cacheTokens − cachedWriteTokens`；`cache_read` = `cacheTokens`；`cache_write_5m` = `cachedWriteTokens`；`output` = `outputTokens`。
- 去重：请求 `id`，`replace`。
- 限制：模型名在同目录的其他消息文件中，插件规范不支持跨文件取值；模型取本文件中可得的字段，取不到时记 `unknown`。待核实本文件是否含模型。

### 2.15 `deepseek-harness`

- 根目录：`DSH_HOME`（独占）；否则 `{home}/.dsh`。文件：`sessions/*/*/session.v4.jsonl` 与 `session.v4.jsonl.zstd`（多帧 zstd）。
- 记录：`/type` = `assistant/message`。
- token（互不重叠）：`data/usage/inputTokens`、`outputTokens`、`cacheReadTokens`、`cacheWriteTokens`；模型 `data/message/source/model`、服务商 `…/provider`；时间 `time`（unix_ms）。
- 去重：`data/message/id`。

## 3. 额度插件

额度接入写在对应的 Agent 插件中（同一插件同时提供用量与额度），或作为独立的服务插件（`kind = "service"`）。

| 插件 id | 内容 | 账户 | 批次 | 状态 |
| --- | --- | --- | --- | --- |
| `claude-code` | Claude 订阅窗口 | auto | P3 | 待核实（第三方实现为据；2026-12-07 本机凭据过期，真实查询未完成） |
| `codex` | ChatGPT 订阅窗口与额度点数（补充被动额度） | auto | P3 | 已核实（2026-12-07，官方客户端源码与真实账户查询；点数余额非空的情形未实测） |
| `gemini-cli` | Gemini Code Assist 配额 | auto | P3 | 已核实（2026-12-07，官方客户端源码；未经真实账户验证） |
| `deepseek` | DeepSeek 余额 | manual | P3 | 已核实（2026-12-07，官方文档；未经真实账户验证） |
| `openrouter` | OpenRouter 余额 | manual | P3 | 已核实（2026-12-07，官方文档；未经真实账户验证） |
| `siliconflow` | 硅基流动余额（国内、国际站） | manual | P3 | 暂缓（[pending.md](pending.md) P01） |
| `zhipu-coding` | 智谱 GLM 编程套餐 | manual | P3 | 已核实（2026-12-07，官方客户端源码；未经真实账户验证） |
| `kimi-coding` | Kimi 编程套餐 | manual | P3 | 暂缓（[pending.md](pending.md) P02） |
| `minimax-coding` | MiniMax 编程套餐 | manual | P3 | 暂缓（[pending.md](pending.md) P03） |
| `newapi` | New API 兼容中转站 | manual | P3 | 已核实（2026-12-07，官方服务端源码；未经真实账户验证） |
| `sub2api` | Sub2API 兼容中转站 | manual | P3 | 已核实（2026-12-07，官方服务端源码；未经真实账户验证） |
| `relay-balance` | 通用 `/user/balance` 中转站 | manual | P3 | 暂缓（[pending.md](pending.md) P04） |
| `copilot-cli` | Copilot 配额 | 待调研 | P4 | 待调研（令牌来源未知） |
| `codebuddy` | CodeBuddy 套餐用量 | 待调研 | P4 | 待调研 |
| `deepseek-harness` | DeepSeek 平台账户 | 待调研 | P4 | 待调研 |
| `stepfun` | 阶跃星辰余额 | manual | P4 | 待核实 |
| `novita` | Novita 余额 | manual | P4 | 待核实 |
| `xiaomi-mimo` | 小米 MiMo 按量余额 | manual | P4 | 待核实 |
| `xiaomi-mimo-token-plan` | 小米 MiMo Token 套餐 | manual | P4 | 待核实 |
| `zhipu-balance` | 智谱账户余额 | manual | P4 | 待核实 |
| `zenmux` | ZenMux 订阅窗口 | manual | P4 | 待核实 |
| `opencode-go` | OpenCode Go 用量窗口 | manual | P4 | 待核实 |
| `ollama-cloud` | Ollama Cloud 余额与窗口 | manual | P4 | 待核实 |
| `command-code` | Command Code 额度 | manual | P4 | 待核实 |

### 3.1 订阅（复用客户端登录凭据）

**`claude-code`**

- 凭据：根目录下 `.credentials.json`（Windows、Linux），macOS 钥匙串服务 `Claude Code-credentials`（取不到时读该文件）；字段 `/claudeAiOauth/accessToken`，过期 `/claudeAiOauth/expiresAt`（unix_ms）。
- 请求：`GET https://api.anthropic.com/api/oauth/usage`，头 `Authorization: Bearer <令牌>`、`anthropic-beta: oauth-2025-04-20`。
- 映射：窗口对象 `five_hour`、`seven_day`、`seven_day_sonnet`、`seven_day_opus` 的 `utilization`（0–100 的百分比）与 `resets_at`（RFC 3339 字符串，可为 null）；缺失或为 null 的窗口省略。`extra_usage` 等其他键不映射。
- 非官方接口，无官方文档。依据第三方实现的源码与测试样本（[cship](https://docs.rs/crate/cship/1.7.1/source/src/usage_limits.rs)、[clauth](https://docs.rs/crate/clauth/0.5.4/source/src/usage/fetch.rs)、[burnrate](https://docs.rs/crate/burnrate/0.1.8/source/src/providers/claude.rs)），未经真实账户验证。

**`codex`**

- 凭据：根目录下 `auth.json` 的 `/tokens/access_token` 与 `/tokens/account_id`，两者缺一即报 `credential_missing`；不取刷新令牌。
- 请求：`GET https://chatgpt.com/backend-api/wham/usage`，头 `Authorization: Bearer`、`chatgpt-account-id`。
- 映射：`rate_limit/primary_window`、`secondary_window` 的 `used_percent`、`limit_window_seconds`（÷60 为分钟，非整分钟报 `bad_response`）、`reset_at`（Unix 秒）；`credits/balance` 为点数余额；`plan_type` 为套餐名。空的副窗口与余额省略。窗口 `id` 与被动额度一致（`primary`、`secondary`）。
- 非官方接口。依据为官方客户端源码固定提交 `7abbad4`（[请求](https://github.com/openai/codex/blob/7abbad450424bcafeb70af1a0f4664dda42b90c6/codex-rs/backend-client/src/client/rate_limit_resets.rs)、[映射](https://github.com/openai/codex/blob/7abbad450424bcafeb70af1a0f4664dda42b90c6/codex-rs/backend-client/src/client.rs)）。

**`gemini-cli`**

- 凭据：根目录（支持 `GEMINI_CLI_HOME`）下 `oauth_creds.json` 的 `access_token` 与 `expiry_date`（Unix 毫秒）。访问令牌约一小时过期，CLI 未运行时会显示“凭据已过期”，属预期行为。
- 请求：先 `POST https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist` 取 `cloudaicompanionProject`，再 `POST …/v1internal:retrieveUserQuota`（请求体引用前者，§6.2 的响应引用）。
- 映射：`buckets[]` 每项一个窗口：`modelId` 为标签，`remainingFraction` 换算为已用百分比 `(1 − x) × 100`，`resetTime`（RFC 3339）；缺模型名或剩余比例的项省略。
- 非官方接口。依据为官方客户端源码固定提交 `8ba1fdb`（[项目发现](https://github.com/google-gemini/gemini-cli/blob/8ba1fdb293b6647f5f66a0a2fe91cb590d16b6f6/packages/core/src/code_assist/setup.ts)、[额度调用](https://github.com/google-gemini/gemini-cli/blob/8ba1fdb293b6647f5f66a0a2fe91cb590d16b6f6/packages/core/src/config/config.ts)）。需外部指定项目的账户未覆盖。

### 3.2 平台余额

均为用户填写 API 密钥（`secret` 输入），`Authorization: Bearer <密钥>`。

| 插件 | 请求 | 映射 |
| --- | --- | --- |
| `deepseek` | `GET https://api.deepseek.com/user/balance`（[官方文档](https://api-docs.deepseek.com/api/get-user-balance/)） | `balance_infos[]` 每项一个余额：`currency`（CNY、USD）、`total_balance`（十进制字符串）；`is_available = false` 时照常展示 |
| `openrouter` | `GET https://openrouter.ai/api/v1/credits`（[官方文档](https://openrouter.ai/docs/api/api-reference/credits/get-credits)），须用管理密钥，推理密钥返回 403 | 余额 = `data/total_credits − data/total_usage`，总额 `total_credits`，USD |
| `siliconflow` | 国内站 `/v1/user/info` 已于 2026-08-14 停用（[公告](https://docs.siliconflow.cn/docs/release-notes/overview?release=api-service-adjustment-userinfo-endpoint-deprecation)），未查到替代接口；国际站 `GET https://api.siliconflow.com/v1/user/info`（[文档](https://docs.siliconflow.com/en/api-reference/userinfo/get-user-info)） | `data/totalBalance`，文档未注明单位与币种 |
| `stepfun` | `GET https://api.stepfun.com/v1/accounts` | `balance`，CNY |
| `novita` | `GET https://api.novita.ai/v3/user/balance` | `availableBalance ÷ 10000`，USD |
| `xiaomi-mimo` | `GET https://api.xiaomimimo.com/v1/platform/balance` | `balance_infos[]`：`total_available`、`currency` |
| `zhipu-balance` | `GET https://<站点>/api/biz/account/query-customer-account-report`，站点 `open.bigmodel.cn` 或 `api.z.ai`；认证头**不加** `Bearer` | `data/availableBalance` 或 `balance` |

### 3.3 编程套餐

| 插件 | 请求 | 映射 |
| --- | --- | --- |
| `zhipu-coding` | `GET https://<站点>/api/monitor/usage/quota/limit`，站点 `open.bigmodel.cn`、`bigmodel.cn`、`api.z.ai`；`Authorization` 直接填套餐密钥，不加 `Bearer`。团队版：组织、项目为可选输入，填写时发送请求头 `bigmodel-organization`、`bigmodel-project`，填写组织时另带查询参数 `type=2`。依据 [接口说明](https://github.com/zai-org/ZCode/blob/main/docs/bigmodel-coding-plan-usage-quota.md)、[查询实现](https://github.com/zai-org/ZCode/blob/main/packages/services/src/usage-stats/providers/bigmodelUsageQuotaProvider.ts) | `data/limits[]` 按 `type`、`unit`、`number` 识别窗口（[展示实现](https://github.com/zai-org/ZCode/blob/main/packages/ui/src/lib/codingPlanQuotaPresentation.ts)）：`percentage` 为已用百分比，`nextResetTime`（unix_ms）可缺；`data/level` 为套餐名 |
| `kimi-coding` | `GET https://api.kimi.com/coding/v1/usages`，`Authorization: Bearer`。暂缓：[旧版 CLI](https://github.com/MoonshotAI/kimi-cli/blob/main/src/kimi_cli/ui/shell/usage.py) 与[新版 CLI](https://github.com/MoonshotAI/kimi-code/blob/main/packages/oauth/src/managed-usage.ts) 读取的字段不同，计数值与 `used_ratio` 可能矛盾（[问题记录](https://github.com/MoonshotAI/kimi-code/issues/3951)） | 未定 |
| `minimax-coding` | `GET https://<站点>/v1/token_plan/remains`，`Authorization: Bearer`（[官方说明](https://platform.minimax.io/docs/m-plan/faq.md)、[官方 CLI 改动](https://github.com/MiniMax-AI/cli/pull/175)）。暂缓：站点主机名在来源间不一致（`www.minimax.io` 与 `api.minimax.io`、`api.minimaxi.com`） | `model_remains[]`；`*_usage_count` 表示剩余还是已用不明确（[类型](https://github.com/MiniMax-AI/cli/blob/main/src/types/api.ts)、[换算](https://github.com/MiniMax-AI/cli/blob/main/src/utils/quota.ts)） |
| `zenmux` | `GET <用户填写的地址>` | `data/quota_5_hour`、`quota_7_day` 的 `usage_percentage`、`resets_at` |
| `opencode-go` | `GET https://opencode.ai/zen/go/v1/usage` | `usage` 对象每个键一个窗口（`each`）：`percent`、`resetsAt` |
| `ollama-cloud` | `GET https://ollama.com/api/balance` | 余额 `included/balance_usd`、总额 `allowance_usd`；各窗口 `remaining_percent` |
| `xiaomi-mimo-token-plan` | `GET https://token-plan-cn.xiaomimimo.com/v1/platform/token_plan` | 窗口：`quota/used_credits`、`total_credits`，单位 `credits` |
| `command-code` | `GET https://api.commandcode.ai/alpha/billing/credits` 等多个请求 | `credits`、`windowLimits` 结构待核实 |

### 3.4 中转站

| 插件 | 输入 | 请求 | 映射 |
| --- | --- | --- | --- |
| `newapi` | 站点地址、访问令牌（`profile:read` 权限）、用户 id（可选，旧版实例需要）、额度单位（缺省 500000 = 1 美元） | `GET {{input.base_url}}/api/user/self`，头 `Authorization: Bearer`；填写用户 id 时另带 `New-Api-User` | 余额 = `data/quota ÷ 单位`，总额 = `(data/quota + data/used_quota) ÷ 单位`；200 且 `success = false` 时 `rejected` |
| `sub2api` | 站点地址、API 密钥 | `GET {{input.base_url}}/v1/usage`，`Authorization: Bearer` | USD。按密钥限额时 `remaining`、`quota/limit`、`quota/used` 与 `rate_limits`；钱包模式 `balance`（可为负）；订阅模式 `remaining = -1` 表示不限，省略余额；200 且 `isValid = false` 时 `rejected` |
| `relay-balance` | 站点地址、API 密钥 | `GET {{input.base_url}}/user/balance` | 暂缓：认证头格式、币种与换算没有官方来源 |

`newapi` 依据服务端源码固定提交 `6e40d9a`（[路由](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/router/api-router.go)、[访问令牌权限](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/middleware/access_token_routes.go)、[响应](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/controller/user.go)、[额度单位](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/common/constants.go)）；该提交用访问令牌调用时不要求 `New-Api-User`。

`sub2api` 依据服务端源码固定提交 `aa5d53f`（[路由](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/server/routes/gateway.go)、[认证](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/server/middleware/api_key_auth.go)、[响应](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/handler/gateway_handler.go)）。

### 3.5 不支持的来源

以下接入方式与插件规范的安全约束冲突，不提供：

| 来源 | 原因 |
| --- | --- |
| Grok 订阅额度 | 响应为无公开定义的 protobuf，不是 JSON |
| WorkBuddy 套餐 | 通过本机进程间通信代发请求 |
| 通过子进程运行 `agy`、`claude` 读取用量 | 插件不能执行程序 |
| 火山方舟编程套餐 | 需要 AK/SK 签名算法，属于为单一平台定制的代码 |
| 任何需要刷新 OAuth 令牌的查询 | 刷新会使客户端登录失效（[plugin-spec.md](plugin-spec.md) §3.4） |
