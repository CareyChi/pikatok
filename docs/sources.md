# 内置插件清单与来源核实

本文件列出 pikatok 内置的全部插件，以及编写每个插件所依据的来源事实（日志位置、格式、字段、接口）。插件的写法见 [plugin-spec.md](plugin-spec.md)，任务见 [dev-core.md](dev-core.md) §7（G 任务）。

## 1. 核实状态

- 第三方客户端的日志格式与额度接口都不是公开契约，会随客户端版本变化。本文件的事实来自两类来源：本机真实数据与官方文档（一手），以及 cc-switch 4.0.49（提交 `def5f2a`，2026-12-06）的实现所反映的格式（二手，只作线索）。
- 每个条目标注状态：**待核实**（只有二手线索）或 **已核实（日期，客户端版本）**。G 任务开工第一步核实对应条目，把结论交主会话更新本文件后再写插件。
- 核实用的真实样本只在本机只读使用，不入库；入库的样本按 [plugin-spec.md](plugin-spec.md) §9.3 虚构化。
- 字段路径写成 JSON Pointer 形式，相对于一条记录。

## 2. 用量插件

| 插件 id | Agent 客户端 | 格式 | 被动额度 | 状态 |
| --- | --- | --- | --- | --- |
| `claude-code` | Claude Code | jsonl | — | 已核实（2026-12-07，2.1.316–2.1.337） |
| `codex` | Codex CLI | jsonl（含 zstd） | 有 | 已核实（2026-12-07，0.166.0–0.172.0） |
| `gemini-cli` | Gemini CLI | jsonl、json（旧版） | — | 部分核实（2026-12-07，无本机数据，依据上游源码） |
| `opencode` | OpenCode | sqlite | — | 已核实（2026-12-07，2.2.6，仅新版表结构） |
| `grok-build` | Grok Build | jsonl | — | 已核实（2026-12-08，官方仓库，无本机数据，仅样本验证） |
| `pi` | Pi | jsonl | — | 已核实（2026-12-07，本机会话数据，客户端版本未记录） |
| `oh-my-pi` | Oh My Pi | jsonl | — | 已核实（2026-12-08，官方仓库，无本机数据，仅样本验证） |
| `mcode` | MCode | sqlite | — | 已核实（2026-12-07，本机数据，客户端版本未记录） |
| `antigravity` | Antigravity（agy） | jsonl + SQLite（独立计时） | 本机官方额度查询（§3.1） | 用量：2026-12-07，agy 1.5.25，仅 `antigravity-cli` 目录；额度：2026-12-21，agy 1.6.1 |
| `kimi-code` | Kimi Code | jsonl | — | 已核实（2026-12-07，kimi-code 2.5.2） |
| `zcode` | ZCode | sqlite | — | 已核实（2026-12-08，官方仓库，无本机数据，仅样本验证） |
| `qoder-cn` | Qoder-CN CLI | jsonl | — | 已核实（2026-12-07，客户端 1.1.69–1.1.106） |
| `copilot-cli` | GitHub Copilot CLI | jsonl | — | 暂缓（[pending.md](pending.md) P11） |
| `workbuddy` | WorkBuddy | jsonl | — | 已核实（2026-12-07，客户端版本未核实） |
| `codebuddy` | CodeBuddy CLI | jsonl | — | 已核实（2026-12-07，CodeBuddy CLI 2.189.0） |
| `deepseek-harness` | DeepSeek Harness | jsonl（含 zstd） | — | 已核实（2026-12-07，客户端版本未核实） |
| `raccoon-work` | 商汤小浣熊 | jsonl | — | 已核实（2026-12-10，Windows 客户端 1.3.0） |
| `box-agent` | Box-Agent | jsonl | — | 已核实（2026-12-10，Windows CLI，版本未核实） |
| `command-code` | Command Code（CLI 与桌面共用） | jsonl、json（会话元数据） | — | 已核实（2026-12-26，Windows 本机字段结构，独立导入待 CI） |

### 2.0 耗时与首字时间

标准字段见 [plugin-spec.md](plugin-spec.md) §5。只取单次模型请求的数据；下表原有九个插件的计时除 `zcode` 外均于 2026-12-19 以本机日志抽样核对；新增来源按各自核实依据区分，不将源码核实当作实机验证。每个开始时间只用于一次请求，没有对应开始记录的请求不提供耗时。新增计时规则不得改变原用量规则的序号与 `delta` 基准。

| 插件 | `duration_ms` | `first_token_ms` | 核实 |
| --- | --- | --- | --- |
| `codebuddy`、`workbuddy` | `rawUsage/model_calls/0/duration_ms` | 同一元素的 `time_to_first_token_ms` | 较新的日志才有，旧日志不提供 |
| `box-agent`、`raccoon-work` | `data/timing/duration_ms` | `data/timing/first_content_ms` | 与用量同一条记录；少数记录没有首字键 |
| `pi` | `message/durationMs`（assistant 消息） | 无 | 与用量同一条记录 |
| `kimi-code` | 用量记录与前一条 `llm.request` 的时间差 | 后续同一调用 `step.end` 自记的 `/event/llmFirstTokenLatencyMs`（毫秒）；缺尾不补 | 与客户端自记的首字加输出时长相差中位 30 ms |
| `claude-code` | 用量记录与触发它的用户消息或工具结果的时间差 | 推算：首块时间减请求发出时间，再减首块自身的生成时长；普通文字无此时长则留空 | 同一请求（`message.id`）写成多行，开始时间取首行时的值，结束取最后一行；行间插入的工具结果不影响该请求 |
| `codex` | `token_usage_record` 与触发它的任务开始、用户消息或工具输出的时间差 | 无：只有整轮任务的数据 | `token_count` 写在对应的 `token_usage_record` 之后（抽样 112/112），其自身时间不用于计时；没有 `token_usage_record` 的旧日志不提供 |
| `deepseek-harness` | `step/start` 到带用量的 `assistant/message` | 同一步骤开始到首个文本、思考或具名工具块的 `time0` | 重试等待计入；不能用流块自身时长代替首字等待 |
| `zcode` | `completed_at` 与 `started_at` 的时间差 | 无 | 本机没有该客户端的数据，仅用样本核对 |

2026-12-26 核对全部 17 个用量插件：当时九个已有计时；另四个可通过独立计时流补录，原用量解析及计费不变。其余四个未发现可验证的完整单次请求计时来源，不用近似值代替。

| 新增插件 | 总耗时及首字时间 | 核实依据 |
| --- | --- | --- |
| `antigravity` | 独立 SQLite 元数据的首字等待与流式输出时长相加；首字单独记录 | 本机脱敏结构核对与关联，见 §2.8 |
| `mcode` | `usage.request_duration_ms` 含首字等待；仅可唯一关联且 `decode_duration_ms` 合法、不超过总耗时时，用两者之差作首字 | [MiniMax Code 消息类型](https://github.com/MiniMax-AI/minimax-code/blob/83d6ef8/packages/agent-core/src/protocol/agent-message.ts#L128-L140)，官方源码核实，未实机验证新增字段 |
| `opencode` | assistant 消息的 `time.streamed - time.created`，首字为 `time.firstToken - time.created`；不用含工具完成时间的 `time.completed` | [OpenCode 会话消息定义](https://github.com/anomalyco/opencode/blob/c75f361/packages/schema/src/session-message.ts#L245-L255)，官方源码核实，未实机验证新增字段 |
| `oh-my-pi` | assistant 消息的 `duration`、`ttft`（毫秒） | [Oh My Pi 消息类型](https://github.com/can1357/oh-my-pi/blob/b5d5c07/packages/ai/src/types.ts#L1927-L1929)、[会话持久化](https://github.com/can1357/oh-my-pi/blob/b5d5c07/packages/coding-agent/src/session/session-manager.ts#L4500-L4511)，官方源码核实，未实机验证新增字段 |

`gemini-cli`、`qoder-cn` 的已核实资料不足以关联同请求的开始时刻；`grok-build` 的 `turn_completed.modelUsage` 是按轮及模型汇总的用量。这三个插件不补录推测时长，旧格式或缺少可验证字段的记录同样保持无计时。后续新增的 `command-code` 未核实单请求计时字段，也不估算速率。

### 2.1 `claude-code`

- 根目录：`CLAUDE_CONFIG_DIR` 与 `{home}/.claude/settings.json` 的 `/env/CLAUDE_CONFIG_DIR` 按顺序选取第一个存在的目录（均独占）；均未命中时使用 `{home}/.claude`、`{home}/.config/claude`。已选配置目录没有凭据时不回退到旧默认目录；仅因目录重定向而移出当前根的用量历史保留。依据（2026-12-24）：Claude Code 官方设置文档的用户级 `env` 配置；改目录未实机验证。
- 文件：`projects/**/*.jsonl`（含 `<会话>/subagents/` 与其下 `workflows/` 中的子代理记录）。
- 记录：`/type` = `assistant`，`/message/id` 与 `/message/usage` 存在，`/message/model` ≠ `<synthetic>`。`<synthetic>` 记录没有 `/requestId` 且 token 全 0，必须由 `ne` 条件过滤，否则因去重键缺失计为解析失败。
- 映射：时间 `/timestamp`（rfc3339，毫秒，UTC）；模型 `/message/model`；会话 `/sessionId`；工作目录 `/cwd`；子代理 `/isSidechain`（子代理文件均为 `true`）；服务层级先看 `/message/usage/speed`（`fast` 映射为 `fast`），否则取 `/message/usage/service_tier`（实测只见 `standard`）。
- token（输入不含缓存）：`input` = `/message/usage/input_tokens`；`cache_read` = `cache_read_input_tokens`；`cache_write_1h` = `cache_creation/ephemeral_1h_input_tokens`；`cache_write_5m` = `cache_creation/ephemeral_5m_input_tokens`，没有细分时为 `cache_creation_input_tokens − 1h 部分`；`output` = `output_tokens`（含推理）；`reasoning` = `output_tokens_details/thinking_tokens`（可选，实测恒不大于 `output_tokens`）。
- 首字是推算值（`first_token_estimated = true`）：以最新 `api-request.timestamp` 为起点，取 `apiBlockIndex = 0` 的 assistant 行，用其 `timestamp` 减去起点，再减有效的非负 `thinkingDurationMs`（缺失时取 `toolInputStreamMs`）。新请求先清空旧起点与推算值，每条首块先清空旧推算值；请求或首块时间戳畸形、缺值、无法求差均不沿用旧值。普通文字缺少首块时长时不填。首块带用量且原算法的总耗时已知时，即以该总耗时判断首字候选；负值或超过首块总耗时的候选置空，不因同一消息后续行总耗时变长而重新生效。有效候选由同一消息的后续行沿用，各用量行仍执行通用计时校验。不改变原总耗时算法、不丢用量；子代理日志同口径。此法可能配到相邻请求，不当作实测。
- 不得使用：`usage/iterations` 数组，其元素与顶层用量相同，求和会重复计数。
- 去重：`/message/id` + `/requestId`；实测同一消息拆成多行时各行用量完全相同；流式中途写出的行可能偏小，故 `on_duplicate = "max"`（对相同值与 `ignore` 结果一致）。
- 备注：恢复与分叉会话会把旧记录复制进新文件，靠去重键合并。
- 核实记录（2026-12-07）：约 2 GB、1500 余个文件的本机数据，其中子代理文件占大多数；39237 个不同消息 id 对应 88999 行；同一 id 跨文件 15 个，用量全部相同；未见 `.zst` 文件与 `workflows/` 目录。

### 2.2 `codex`

- 根目录：会话日志、`session_index.jsonl` 和 `auth.json` 仍在 `CODEX_HOME`（独占）或 `{home}/.codex`。可单独移动的是 `state_*.sqlite`：`state` 组依次取 `{env:CODEX_HOME}/config.toml`、`{home}/.codex/config.toml` 中的 `/sqlite_home`（均独占，相对路径以相应配置目录为基准），最后取 `CODEX_SQLITE_HOME`。数据流在全部根下匹配，同一规范路径只枚举一次。`auth.json` 的 `root_file` 候选排除 `state` 组，不从独立状态库目录取账号；若主根与状态根是同一物理目录，仍从主根取凭据。依据（2026-12-24）：`openai/codex` `c38deaa`，`core/src/config/mod.rs:4775–4780`；源码核实，迁移未实机验证。
- 文件：明文流 `sessions/**/rollout-*.jsonl`，压缩流 `sessions/**/rollout-*.jsonl.zst` 与 `archived_sessions/*.zst`（两个数据流，两流规则相同；按压缩分流，便于显式声明 `compression`）。
- 记录结构：每行 `{timestamp, type, payload}`（另有 `ordinal`、`metadata`，不使用）。时间戳为 rfc3339，毫秒，UTC。
  - `type = session_meta`：只取文件内第一条（`ctx exists = false` 条件）。`set` 会话 `/payload/id`、工作目录 `/payload/cwd`、服务商 `/payload/model_provider`；子代理文件的 `/payload/source` 是含 `subagent` 的对象（普通会话为字符串），`/payload/parent_thread_id` 存在，据此 `set` 子代理标志，规则必须排在会话规则之前。分叉型子代理文件（实测 100 个）含第二条重放的父线程 `session_meta`，若取第二条，子代理用量会记到父会话名下且子代理标志变 `false`。子代理文件的 `id` 是子线程，`session_id` 是根会话。
  - `type = turn_context`：`set` 模型 `/payload/model`。
  - `type = event_msg` 且 `/payload/type = thread_settings_applied`：`set` 服务层级 `/payload/thread_settings/service_tier`（实测取值 `default`、`priority`；映射 `default`→`standard`、`priority`→`priority`、`fast`→`priority`、`flex`→`flex`，后两项来自官方源码，本机无样本；映射表外的值原样进入记录，按 [plugin-spec.md](plugin-spec.md) §5 处理）；该事件的 `/payload/thread_settings/model` 也有模型，与 `turn_context` 择一为准。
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

- 根目录：`OPENCODE_DB` 指向数据库文件（独占），相对值先按 `{env:XDG_DATA_HOME}/opencode`、再按 `{home}/.local/share/opencode` 解析。默认文件为这两个目录下的 `opencode.db`，前者独占。依据（2026-12-24）：`anomalyco/opencode` `c75f361`，`packages/cli/src/database-path.ts:4–12`；源码核实，相对覆盖未实测。
- 数据流：只接入新版表 `session_message`（列 `id`、`session_id`、`type`、`seq`、`time_created`、`time_updated`、`data`，`data` 为 JSON）；用 `session_id` 关联 `session_v2` 取工作目录列 `directory`。旧版表 `message` 本机不存在、字段未核实，本批不接入，取得样本后另行添加。
  - 记录：`type` = `assistant`，且 `/data/time/completed` 与 `/data/tokens` 同时存在（有完成时间但无 `tokens` 的中止记录不产出）；`type` = `compaction` 的记录，`tokens` 位于 `data` 根下；运行中的记录没有 `tokens`，失败的记录没有 `model`，二者都不产出（状态在 `data.status`，由有无 `tokens` 与 `model` 自然区分，规则不加状态条件）。查询在 SQL 层只取 `type IN ('assistant', 'compaction')`（`user` 行可能含附件数据），并 `LEFT JOIN session_v2`，会话行缺失时记录无工作目录。其余 `type`（`user`、`idle`、`synthetic`、`system`、`model-switched`）没有 `tokens`，不产出。
  - 游标：`session_message.time_updated`（unix 毫秒，行被更新时变大），条件 `>= :cursor`；该列没有索引，每次变化对 `session_message` 做一次全表扫描。库为 WAL 模式，读取方式见 decisions.md D36。
- token（输入不含缓存，输出不含推理）：`input` = `tokens/input`；`output` = `tokens/output + tokens/reasoning`；`reasoning` = `tokens/reasoning`；`cache_read` = `tokens/cache/read`；`cache_write_5m` = `tokens/cache/write`（本机恒为 0，未经非零样本验证）。
- 其他：模型 `/data/model/id`、服务商 `/data/model/providerID`；时间 `/data/time/completed`（unix_ms，已核实），`compaction` 固定取 `/data/time/created`；工作目录取关联查询的 `directory` 列。`cost` 本机全为 0 且单位未核实，不映射 `reported_cost`。
- 去重：会话 id + 消息 id（`session_message.id`），`replace`（行先插入、流式结束时再更新）。
- 核实记录（2026-12-07，v2.2.6）：`opencode.db` 为 WAL 模式，约 70 MB；`session_message` 1341 行，其中 `assistant` 1267 行。

- 独立计时：同库 `session_message` 的 assistant 行，原请求以 `session_id + id` 关联。必须有单请求 token 数据与合法整数的创建/流式结束时间、结束晚于创建；首字时间位于两者之间才补。旧日志缺字段时不取 `completed` 替代；来源依据见 §2.0，新增计时字段未经本机实测。

### 2.5 `grok-build`

- 状态：已核实（2026-12-08，官方仓库 xai-org/grok-build，客户端版本未核实，无本机数据，仅样本验证）。
- 根目录：`GROK_HOME`（非空，独占）；否则 `{home}/.grok`。
- 文件：`sessions/*/*/updates.jsonl`，不接入 `archived_sessions`。会话 id 取所在目录名（`rel` 正则）。
- 记录：`/method` = `_x.ai/session/update`，`/params/update/sessionUpdate` = `turn_completed`；`usage/modelUsage` 每个键一条，缺失时不产出。
- token：`input` = `inputTokens − cachedReadTokens − cacheCreationTokens`；`cache_read` = `cachedReadTokens`；`cache_write_5m` = `cacheCreationTokens`；`output` = `outputTokens`；`reasoning` = `reasoningTokens`。`reported_cost` = `costUsdTicks ÷ 10¹⁰`，`costIsPartial` 为真时不映射。
- 时间：顶层 `timestamp`（Unix 秒）。去重：（会话、`prompt_id`、模型），`replace`。
- 待核实：`outputTokens` 是否包含推理；`cacheCreationTokens` 的 TTL；工作目录（`summary.json` 的 `info.cwd`）与 `current_model_id` 为跨文件字段，无法取值（[pending.md](pending.md) P10）。

### 2.6 `pi`

- 状态：已核实（2026-12-07，本机会话数据，客户端版本未记录）。
- 根目录依次为 `PI_CODING_AGENT_SESSION_DIR`、`{env:PI_CODING_AGENT_DIR}/settings.json` 的 `/sessionDir`、`{env:PI_CODING_AGENT_DIR}/sessions`、`{home}/.pi/agent/settings.json` 的 `/sessionDir`、`{home}/.pi/agent/sessions`，前四项独占。客户端以启动时的工作目录解释相对 `sessionDir`，pikatok 无法得知该目录；请在设置页手动添加实际目录。依据（2026-12-24）：`pi-mono` `a6f957f`，`settings-manager.ts:195,729–732`、`main.ts:746–750`；源码核实，改目录未实机验证。
- 文件：相对会话根目录的 `**/*.jsonl`；其子目录按工作目录编码命名，无扩展名的维护文件不匹配。
- 记录：`/type` = `message` 且 `/message/role` = `assistant`；或 `/type` = `compaction` 且带 `usage`。`toolResult` 的 `usage` 是子代理汇总，与子会话文件中的助手消息重复，不计入。`branch_summary` 本机无样本，未经实测。
- 会话：首行 `type` = `session` 的 `/id` 与 `/cwd`。分叉会话文件的首行含 `parentSession`（路径字符串）。子代理标志在本机数据中没有对应字段，未映射。
- 时间：顶层 `timestamp`（rfc3339，毫秒，UTC）。`message.timestamp` 为毫秒数字，不使用。
- 模型：`/message/model`；服务商 `/message/provider`。`compaction` 行没有模型字段，取同文件中此前最近一次 `model_change` 的 `modelId` 与 `provider`；同文件没有 `model_change` 时记为解析失败。
- token（输入不含缓存）：`usage/input`、`output`、`cacheRead`、`cacheWrite`；`reported_cost` = `cost/total`。`totalTokens` = `input + output + cacheRead + cacheWrite` 对全部行成立，据此 `input` 不含缓存。`output` 映射 `usage/output`，含推理（据 `reasoning ≤ output` 推断，未经官方文档核对）；`reasoning` = `usage/reasoning`。
- 去重：条目 `id`（本机助手消息的 `id` 互不相同，含分叉文件）；没有时用 `raw_hash`。
- 核实记录（2026-12-07）：助手消息中 `usage` 全为 0 的有 106 行；`cost/total` 与 `cacheWrite` 本机全为 0。`toolResult` 中仅一行带 `usage`，其数值与一个子会话文件中两条助手消息的合计逐项相等。`plugin run --usage` 只读运行，解析失败 0 条，前 50 条与独立脚本重算一致。
- 待核实：`compaction` 所取模型是否与客户端压缩所用模型一致；`cacheWrite` 非零时的划分；非零 `cost` 的口径；`reasoning` 与 `output` 的包含关系未经非零样本确认；客户端自身统计未比对（无只读统计入口）。
- `oh-my-pi` 见 §2.16。

### 2.7 `mcode`

- 状态：已核实（2026-12-07，本机数据，客户端版本未记录）。
- 根目录：`MINIMAX_DATA_DIR`、`MAVIS_DATA_DIR`（各自独占）；否则依次为 `{home}/.minimax-{env:MINIMAX_PROFILE}`、`{home}/.minimax`。依据（2026-12-24）：`MiniMax-AI/minimax-code` `83d6ef8`，`packages/tui/src/runtime/data-dir.ts`、`packages/config/src/data-dir.ts:8,35–49`；源码核实，覆盖路径未实测。
- 文件：`v2/sqlite/runtime-state.sqlite`（WAL 模式，同目录有 `-wal`、`-shm`）。
- 查询：表 `local_runtime_token_usage`，游标 `id`（自增主键）。列：`id`、`session_id`、`agent_name`、`framework_type`（本机全为 `pi-agent`，不映射）、`turn_id`、`model`、`ts`、`input_tokens`、`output_tokens`、`reasoning_tokens`、`cache_read_tokens`、`cache_write_tokens`、`cost_usd`、`raw`。其他含用量列的表（`local_runtime_v2_*`、`local_runtime_thread_goals`）本机为空，未接入。
- token（输入不含缓存）：`input_tokens`；`output` = `output_tokens + reasoning_tokens`；`cache_read_tokens`；`cache_write_tokens`；`reported_cost` = `cost_usd`。`raw.totalTokens` = `input + output + cacheRead + cacheWrite` 对全部行成立，据此输入不含缓存。
- 模型：`model` 原样保留，形如 `minimax/MiniMax-M4`（带服务商前缀），不映射 `provider` 列。
- 时间：`ts`（unix 毫秒，13 位，已核实）。
- 去重：`id`（本机无重复）。
- 核实记录（2026-12-07）：`raw` 的键为 `input`、`output`、`cacheRead`、`cacheWrite`、`totalTokens`、`cost`，其中 `raw.input`、`raw.output` 与 `input_tokens`、`output_tokens` 逐行相等，`raw` 不含推理字段，`raw.cost` 与 `cost_usd` 为 0。`plugin run --usage` 只读运行，解析失败 0 条，前 50 条与独立脚本重算一致。
- 待核实：`reasoning_tokens`、`cache_write_tokens`、`cost_usd` 本机全为 0，无法验证其含义。若出现 `reasoning_tokens` 大于 0 且 `output_tokens` 已含推理，则 `output = output_tokens + reasoning_tokens` 会重复计数，需非零样本确认。客户端自身统计未比对（无只读统计入口）。

- 独立计时：`local_runtime_message_rows` 的 assistant 消息与 `local_runtime_token_usage` 在同一会话、非空同一轮次、相同输入/输出 token，且用量时刻与消息创建时刻相差不超过 5 秒的条件下建立候选；只有两侧互相唯一关联后，才按原用量 `id` 补录正整数的请求总耗时及合法的可选首字时间。同一候选关联有多个可能时不猜，来源依据见 §2.0，新增计时字段未经本机实测。

### 2.8 `antigravity`

- 用量核实：2026-12-07，agy 1.5.25，仅 `antigravity-cli` 目录。额度的独立来源与版本见 §3.1，不从用量日志推算订阅余量。
- 用量日志目录：`{home}/.gemini/antigravity-cli/brain`。单独的会话摘要数据库见 §2.19。截至 2026-12-24 未发现用户可修改该位置的客户端设置。`antigravity/brain` 与 `antigravity-ide/brain` 本机只有 `task.md` 等产物与 `overview.txt`，无 transcript；`antigravity-acp/brain` 本机不存在。三者未接入，待取得样本后核实。
- 文件：`*/.system_generated/logs/transcript_full.jsonl`，会话 id 取 brain 下的目录名。`transcript.jsonl` 与 `chunks/transcript_full/` 不接入：分块中的 token 行是 `transcript_full.jsonl` 的子集，`transcript.jsonl` 未逐行比对。
- 记录：`/type` = `PLANNER_RESPONSE` 且 `/status` 为 `DONE` 或 `ERROR`；或 `/type` = `CHECKPOINT` 且 `/status` = `DONE`。`ERROR` 与 `CHECKPOINT` 行的 token 与其他行均不重复，计为实际消耗。
- 字段：时间 `/created_at`（rfc3339，秒精度）；模型 `/model`。`CHECKPOINT` 没有模型字段，模型记 `unknown`（未定价）；`PLANNER_RESPONSE` 的模型缺失时记为解析失败。
- token：`input_tokens`（输入不含缓存）、`output_tokens`、`cache_read_tokens`。`cache_write_tokens` 本机未出现，不映射。
- 去重：会话 + `step_index`，本机同一会话内带 token 的 `step_index` 唯一。
- 工作目录：转录顶层没有工作目录字段，不接入 `cwd`。
- 模型名归一化：去掉末尾的思考强度后缀（`low`、`medium`、`high`、`xhigh`、`max`、`thinking`），与价格表对齐；后缀不在末尾时保留原名。例如 `gemini-4-hydrogen-high`、`gemini-4-hydrogen-low` 归一化为 `gemini-4-hydrogen`。`gemini-4-hydrogen-tiered-high` 归一化为 `gemini-4-hydrogen-tiered`：`tiered` 不是强度后缀，定价端在精确和前缀匹配失败后可按去发布标签的原厂规则匹配。归一化后 `claude-sonnet-5-5`、`claude-opus-5-5`、`gemini-4-argon`、`gemini-4-carbon`、`gemini-4-hydrogen`、`gemini-4-neon`、`gemini-3.8-flash` 与价格表一致。
- 核实记录（2026-12-08，只读运行）：`plugin run` 解析失败 0 条；token 合计与独立脚本对全部带 token 行的求和一致。汇总模式下未计价的为 `gemini-4-hydrogen-tiered` 与 `unknown`（`CHECKPOINT`），其余已计价。
- 待核实：`output_tokens` 是否含推理（本机无推理字段）；`antigravity/brain`、`antigravity-ide/brain` 的数据来源需样本；没有 transcript 的会话不因发现独立计时库而新增用量。

- 独立请求计时（2026-12-26，只读脱敏核实）：`{home}/.gemini/antigravity-cli/conversations/*.db`。每个库的文件名去扩展名与原 `brain/<会话 id>` 关联；`steps.step_type = 15` 对应已完成的模型步骤，`steps.idx` 对应 transcript 的 `step_index`。读取三份库与对应 transcript 的样本中，54 条已完成模型请求均成功按会话与步骤关联（54/54）；另一组 12 份 transcript 的 217 条记录没有可用单次请求时长。
- `steps.metadata` 的 Protobuf 字段路径 `20.3` 引用本库 `gen_metadata.idx`：字段 20 必须存在，合法缺省的内层字段 3 按 0，畸形值不采用。字段 `20.4` 的 `source_session` 只允许合法缺失、空值或等于当前库的 `:file_stem`，不跨会话取值。读取 `gen_metadata.data` 中 `1.11` 与 `1.12` 两个 Duration（秒和纳秒），分别表示首字等待、其后的流式输出时长。总时长为两者纳秒之和（防溢出，正值取 `max(1,total_ns/1000000)` 的整数毫秒），首字时间为前者整毫秒；速率仍按输出 token 除以总耗时。
- 计时流使用 [plugin-spec.md](plugin-spec.md) §5.3，以原用量的会话与步骤作为去重键；只补已有请求计时，不新增或重读原 JSONL 用量，不改金额及 token。仅取明确关联的数值与比较结果，不保存文本或原始 BLOB。使用新能力的内置清单声明 `api_version = 1`、`min_app = "0.1.1"`。

### 2.9 `kimi-code`

- 状态：已核实（2026-12-07，kimi-code 2.5.2，本机 8 个 `wire.jsonl`）。
- 根目录：`KIMI_CODE_HOME`（独占）；否则 `{home}/.kimi-code`。环境变量取值未核实。
- 文件：`sessions/*/*/agents/*/wire.jsonl`，会话 id 取会话目录名（`sessions/<工作目录>/<会话目录>`）。本机只有 `agents/main`；其他子代理目录无样本，未设 `subagent` 标志。
- 记录：`/type` = `usage.record` 且 `/usageScope` = `turn`，每行即一次模型调用的用量。`context.append_loop_event` 的 `step.end` 事件中的四项用量与配对的用量行相同，不作为第二份用量来源；中断的调用可能没有该事件。`token_counting.measured` 与 `token_counting.turn_recorded` 带 `tokens`，为上下文估算，不计费，未接入。旧版 `agent.message.appended` 的 `message/meta` 中本机均无 `usage`，未接入。
- 独立计时流 `wire-timing` 读取同一文件，以会话与最近一条 turn 用量行的原文哈希关联后续 `step.end`，补录 `/event/llmFirstTokenLatencyMs` 的首字毫秒数。总耗时取从 `llm.request` 至这条用量行的时间差，不取到 `step.end` 的时间差。新请求及每次步骤结束清掉待配对哈希，不把中断请求配给下一次。
- 字段：时间 `/time`（unix 毫秒）；token `/usage/inputOther`（不含缓存）、`/usage/inputCacheRead`、`/usage/output`；`/usage/inputCacheCreation` 映射到 `cache_write_5m`（本机全为 0，日志不区分时长，时长未核实）。
- 模型：`usage.record` 的 `/model` 是用户在客户端配置中定义的别名，形如 `<别名>/<模型名>`，别名不入库。插件使用同文件中对应的 `llm.request` 行的 `/model`（上游模型名）。二者经 `/modelAlias` 对应：每条 `usage.record` 之前都有对应的 `llm.request`，本机全部对应。找不到时保留 `usage.record` 的别名（本机不出现）。`llm.request` 的 `/provider` 为协议类型（本机为 `openai`），不用于服务商字段。
- 工作目录：`profile.bind` 行的 `/environmentDisclosure/cwd`，每个文件一条，早于该文件的第一条用量记录；增量续读时随上下文恢复。
- 去重：`usage.record` 无消息 id 与服务商字段，去重键为会话 + `raw_hash`。文件内与跨文件均无重复行。
- 口径：输入不含缓存已核实（`inputCacheRead` 大于 `inputOther` 的行占多数；同会话相邻调用的 `inputOther + inputCacheRead` 全部不减少）。输出含推理未核实（本机无推理字段），`output` 映射 `usage/output`。
- 核实记录（2026-12-08，只读运行）：`plugin run` 解析失败 0 条；token 合计与独立脚本的求和一致。模型为两种上游名（`deepseek-v4.1-flash-eco`、`deepseek-v4.1-flash`），当时价格表中无 DeepSeek 条目；现行表可为有依据的 Flash 型号计价，`deepseek-v4.1-flash-eco` 仍无公开报价。

### 2.10 `zcode`

- 状态：已核实（2026-12-08，官方仓库 zai-org/ZCode，无本机数据，仅样本验证；样本库表结构按官方列名构造）。
- 数据库文件候选：`ZCODE_SESSION_DB_PATH`、`ZCODE_SESSION_DB`（均独占），其次是 `{home}/.zcode/cli/config.json` 的 `/storage/sessionDbPath` 与默认 `{home}/.zcode/cli/db/db.sqlite`。依据（2026-12-24）：`zai-org/ZCode` `82a618d`，`env-config.adapter.ts:9,26–31`、`file-config.adapter.ts:62–63`；源码核实，覆盖路径未实测。
- 查询：表 `model_usage` 左连接 `session`，条件 `status <> 'running' AND completed_at >= :cursor`，游标为 `completed_at`（unix_ms）。运行中的行完成后会以新的 `completed_at` 再次被读到，并 `replace`。
- token：`input` = `input_tokens − cache_read_input_tokens − cache_creation_input_tokens`；`cache_read` = `cache_read_input_tokens`；`cache_write_5m` = `cache_creation_input_tokens`；`output` = `output_tokens`；`reasoning` = `reasoning_tokens`。
- 其他：模型 `model_id`，服务商 `provider_id`，会话 `session_id`，工作目录 `session.directory`。去重：`id`，`replace`。
- 待核实：`output_tokens` 是否包含推理（官方设计文档称视服务商而定）；`error`、`cancelled` 行是否带可计费 token（当前除 `running` 外均计入）；`completed_at` 为空的非运行行；游标依赖完成时间与提交顺序一致，多进程并发写入时理论上可能漏读。

### 2.11 `qoder-cn`

- 状态：已核实（2026-12-07，客户端 1.1.69–1.1.106）。
- 根目录：`QODERCN_CONFIG_DIR`（独占）；其次依次为 `{env:QODERCN_CLI_HOME}/{env:QODERCN_CONFIG_DIR_NAME}`、`{env:QODERCN_CLI_HOME}/.qoder-cn`、`{home}/{env:QODERCN_CONFIG_DIR_NAME}`、`{home}/.qoder-cn`。依据（2026-12-24）：本机 1.1.106 内嵌 JS；实现核实，变量组合未实机验证。
- 用量开关：用户级环境变量 `QODERCN_EXPOSE_TOKEN_USAGE` = `1` 时客户端才记录 token 用量，由清单的 `[[user_env]]` 声明。依据为用户在本机的使用结论（2026-12-09），客户端可执行文件中含 `EXPOSE_TOKEN_USAGE` 字样；开关前后的日志差异未单独对照。
- 特别提示（清单 `notice`）：“Qoder CLI官方默认不对外暴露用量信息，如果您此前未曾手动修改相关环境变量，则只能记录在本软件中开启开关后的用量数据”。关闭询问语（`clear_prompt`）：“是否同时关闭 Qoder-CN CLI 对外暴露用量信息的能力？”。文案由用户提供（2026-12-10）；显示名“Qoder-CN CLI”同样由用户指定。
- 文件：`projects/**/*.jsonl`，子代理文件位于 `projects/*/<会话>/subagents/`。同目录的 `.json` 文件（会话状态、子代理元数据）不含用量，不接入。
- 记录：`/type` = `assistant`，`/isApiErrorMessage` ≠ `true`，`/message/usage` 为对象，且 token 非零（全为 0 的用量行不产出）。错误消息的模型为 `<synthetic>`，无 `usage`。
- 时间：`timestamp`（ISO 字符串，毫秒，UTC，以 `Z` 结尾）。数值型时间戳只出现在非用量记录中。
- 子代理：`/isSidechain`（主会话文件为 `false`，子代理文件为 `true`，与 `claude-code` 一致）。子代理文件的用量行 token 全为 0，子代理 token 在本机日志中不可得。
- token（输入含缓存，据数值分布推断）：`input` = `/message/usage/input_tokens` − `cache_read_input_tokens` − `cache_creation_input_tokens`；`cache_read` = `cache_read_input_tokens`；`output` = `output_tokens`。非零行中 `input_tokens` 均不小于 `cache_read_input_tokens`，据此推断输入含缓存，未经客户端统计或官方文档直接核实。`cache_creation_input_tokens` 及其 `cache_creation/ephemeral_*` 子字段在全部数据中为 0，缓存写入的映射与扣减口径未经实测。
- 去重：`message/id`（全部用量行存在；顶层没有 `requestId` 字段，不设回退键），`max`。同一 id 重复出现的行用量全为 0，非零行中未见重复。
- 积分：`usage/credits` 不映射为费用，不映射为 `reported_cost`。积分不是 token；多数积分消耗对应的请求没有 token 记录，积分不能替代 token 统计。
- 模型：非零行的模型为客户端内部标识，按原样入库，由清单 `model_map` 对应到真实模型计价（2026-12-23 核对）。依据为本机 `.auth/dynamic-texts.json` 的 `modelSelector.item.*`、2026-12-05 会话日志中的显示名，第三方映射表（[qoder-model-map](https://github.com/Alzeros/qoder-model-map)、[tokens-qoder-model-rename](https://github.com/yulimfish/tokens-qoder-model-rename)）仅作旁证；Qoder 官方文档没有公布内部标识。
  - `dfmodel`：DeepSeek-Flash，描述为 DeepSeek-V4.1-Flash；自 DeepSeek V4.1 Flash 上线（2026-09-10）起计价，按其峰谷时段。
  - `mmodel_latest`：MiniMax-M4；该标识随版本换指模型，自本机日志确认的 2026-12-05（北京时间零点）起计价，更早的不推定。
  - `qmodel_latest`：Qwen4-Max；自正式发布日 2026-11-16 起计价。2026-12-05 的日志没有与显示名成对的记录，当日对应关系由缓存与第三方时间线推断。缓存读 0.075 取自[阿里云国际站公告](https://www.alibabacloud.com/blog/603783)（2026-11-16）的隐式缓存命中价，公告未写明地域；显式缓存写入价官方只给出约数，不录。
  - `qfmodel`：Qwen3.8-Flash；自发布日 2026-08-27 起计价。缓存读写取自[模型页](https://www.alibabacloud.com/help/en/model-studio/qwen3-8-flash)新加坡 International 表（2026-12-08 更新）。
  - 早于上述日期的记录为无生效价格；标识换指新模型时追加价格段，不改旧段。其他内部标识（如 `dmodel`、`gmodel_latest`、`kmodel_latest`）在带 token 的记录中未出现，不录价。
  - `qoder-custom-<标识>/<模型名>` 为用户自行接入的模型，按原样入库，计为未定价。
- 版本：`version` 字段，实测取值 1.1.69 至 1.1.106（含预发布后缀）。
- 核实记录（2026-12-07）：token 非零的用量行全部在主会话文件中。`plugin run --usage` 只读运行，解析失败 0 条，预览与独立复算一致。本机未发现客户端自身的 token 统计，无法比对。
- 待核实：使用自定义 OpenAI 协议服务商时，`input_tokens` 是否包含缓存，本次未核实。

### 2.12 `copilot-cli`

- 状态：暂缓（[pending.md](pending.md) P11）：逐请求用量不落盘，累计口径未核实。
- 根目录：`COPILOT_HOME`（独占）；否则 `{home}/.copilot`。文件：`session-state/*/events.jsonl`，会话 id 取目录名。
- 逐请求用量：SDK 类型中 `assistant.usage` 为 ephemeral 事件，不写入 `events.jsonl`。
- 可用于累计的候选：`session.shutdown` 的 `/data/modelMetrics/<模型>/usage`（`inputTokens`、`outputTokens`、`cacheReadTokens`、`cacheWriteTokens`、`reasoningTokens`）；`session.usage_checkpoint` 的 `providerModelMetrics`、`accountingSnapshot`，累计范围未文档化。
- 会话与模型：`session.start` 的 `/data/sessionId`、`/context/cwd`；`session.model_change` 的 `/data/newModel`。
- 待核实：`session.shutdown` 与 checkpoint 的累计范围（每会话还是每进程），直接相加或取最大值都可能重复计数；`outputTokens` 是否包含推理；`events.jsonl` 与 SDK 事件同 schema 为推断。需要真实样本：观察同一会话多次 resume 后 `session.shutdown` 数值的变化。

### 2.13 `workbuddy` 与 `codebuddy`

#### `workbuddy`

- 状态：已核实（2026-12-07，客户端版本未核实：本机未找到安装版本信息）。
- 根目录：`WORKBUDDY_CONFIG_DIR`（独占）；否则 `{home}/.workbuddy`。客户端在未设置 `WORKBUDDY_CONFIG_DIR` 时还会读取 `CODEBUDDY_CONFIG_DIR`；该目录由 `codebuddy` 插件接入，此处不重复统计（2026-12-24 核对，双客户端组合未实测）。
- 文件：`projects/*/*.jsonl` 与 `projects/*/*/subagents/*.jsonl`。
- 记录：带 `providerData/rawUsage` 的事件，实测类型为 `function_call`、`message`、`model-usage`。`providerData/usage` 与之逐条一致；`message/usage` 与之同时出现，不使用。
- token（`prompt_tokens` 含缓存）：缓存读取 `prompt_cache_hit_tokens`、`cache_read_input_tokens`、`cached_tokens`、`prompt_tokens_details/cached_tokens` 中的最大值（`max`）；缓存写 `prompt_cache_write_tokens` 或 `cache_creation_input_tokens`；`input` = `prompt − 缓存读 − 缓存写`；`output` = `completion_tokens`（已含思考）；`reasoning` = `completion_thinking_tokens` 或 `completion_tokens_details/reasoning_tokens`。`prompt_tokens` = `prompt_cache_hit_tokens` + `prompt_cache_miss_tokens` 对全部记录成立；`prompt_tokens_details/cached_tokens` 与 hit 一致；缓存写入相关字段本机全为 0。
- 模型：`providerData/model`，即计价模型名。`requestModelId` 与之常有差异，不使用。`custom-local:` 前缀按原样入库，计价时由 `model_map` 去掉；本机未见该前缀。
- 子代理：按文件位置区分（子代理文件与主会话文件为两个数据流）。`providerData/isSubAgent` 只在部分子代理记录中为 `true`，不完整，不用于判定。
- 会话：`type` = `model-usage` 的记录没有 `sessionId`，取同文件内此前记录的会话（本机每个文件只含一个会话）。
- 去重：会话 + 事件 `id`，本机用量记录中唯一，无重复。
- 时间：顶层 `timestamp`（unix 毫秒，UTC）。
- 额度相关（未接入）：`providerData/rawUsage/quota`（含模型、`percent`、`reset_at` 等），额度另行处理。
- 积分：`rawUsage/credit` 与 `original_credit` 为积分，不映射为费用。
- 核实记录（2026-12-07）：`plugin run` 解析失败 0 条，逐行比对与期望一致；合计与 `providerData/usage` 汇总的 `inputTokens`、`outputTokens`、`totalTokens` 一致。混元 hy3、hy4 系列与 step-5 等按内置价格表计价（2026-12-19）；DeepSeek 中有原厂报价的型号按 [pricing.md](pricing.md) 的时段与生效历史计算，未公布的型号不计价。

#### `codebuddy`

- 状态：已核实（2026-12-07，CodeBuddy CLI 2.189.0，取自本机 npm 全局包 `@tencent-ai/codebuddy-code` 的 `package.json`）。
- 根目录：`CODEBUDDY_CONFIG_DIR`（独占）；否则 `{home}/.codebuddy`。
- 文件：`projects/*/*.jsonl`（本机均为主会话文件）。`projects/*/*/subagents/*.jsonl` 本机不存在，插件保留该数据流，未实测。
- 记录：带 `providerData/rawUsage` 的事件。`type` = `message` 中有一条形状不同（只含 `inputTokens`、`outputTokens`、`totalTokens` 等，全为 0，无 `prompt_tokens`），插件跳过。
- 用量来源：以 `rawUsage` 为准，不回退 `providerData/usage`。本机所有用量记录均有 `rawUsage`；`providerData/usage` 有 13 条与之不一致，这些记录的 `model_calls` 输出之和与 `rawUsage` 的 `completion_tokens` 一致。
- token（`prompt_tokens` 含缓存）：缓存读取 `prompt_cache_hit_tokens`、`cache_read_input_tokens`、`cached_tokens`、`prompt_tokens_details/cached_tokens` 中的最大值（`max`，本机等于 `prompt_cache_hit_tokens`）；缓存写 `prompt_cache_write_tokens` 或 `cache_creation_input_tokens`（本机全为 0）；`input` = `prompt − 缓存读 − 缓存写`；`output` = `completion_tokens`（已含思考）；`reasoning` = `completion_thinking_tokens` 或 `completion_tokens_details/reasoning_tokens`。`prompt_tokens` = hit + miss 对全部记录成立。
- 模型：`providerData/model`，即计价模型名。`requestModelId` 与之有差异，不使用。本机未见 `custom-local:` 前缀，处理同上。
- 去重：会话 + `providerData/messageId` + `providerData/stepSeq`，`ignore`。`type` = `model-usage` 的记录没有会话，取同文件上文的会话。重复键的记录用量与模型完全相同（本机 3 组）。
- 时间：顶层 `timestamp`（unix 毫秒）。
- 额度相关（未接入）：`providerData/rawUsage/quota`（含 `model`、`percent`、`reset_at`）。
- 积分：`rawUsage/credit` 为积分，不映射为费用。
- 核实记录（2026-12-07）：`plugin run` 解析失败 0 条，逐行比对与期望一致；插件合计等于 `rawUsage.total_tokens` 之和。客户端 `providerData/usage` 汇总与之的差额，由 3 条无 `providerData/usage` 的记录与上述 13 条不一致记录完全解释。混元 hy3、hy4 系列与 step-5 等按内置价格表计价（2026-12-19）；DeepSeek 中有原厂报价的型号按 [pricing.md](pricing.md) 的时段与生效历史计算，未公布的型号不计价。

### 2.15 `deepseek-harness`

- 状态：已核实（2026-12-07，客户端版本未核实：本机未找到安装版本信息）。
- 根目录：`DSH_HOME`（独占）；否则 `{home}/.dsh`。
- 文件：`sessions/*/*/session.v4.jsonl` 与 `session.v4.jsonl.zstd`（多帧 zstd）。本机只有 `.zstd` 文件，未见明文 `session.v4.jsonl`。多帧文件须逐帧读取（单次解压只得首帧）。
- 会话：会话 id 与工作目录取自每个文件第一条记录（`type` = `session`）的顶层 `id` 与 `cwd`。该记录均为文件首条，用量记录均在其后。
- 子代理：会话头的 `delegationDepth` 大于 0 为子代理会话（本机与 `parentSession` 存在、`origin` = `subagent` 一致）。
- 记录：`type` = `assistant/message`，且带 `data/usage` 的记录。无 `data/usage` 的记录（带模型）跳过。
- token（互不重叠）：`data/usage/inputTokens`（不含缓存）、`outputTokens`、`cacheReadTokens`、`cacheWriteTokens`。`cacheReadTokens` 与 `cacheWriteTokens` 并非每条都有；`cacheWriteTokens` 出现的记录值全为 0。本机记录中没有推理 token 字段，未映射 `reasoning`。
- 模型：`data/message/source/model`；服务商：`data/message/source/provider`。
- 计时：同一步骤的 `step/start.time` 为起点，至用量行顶层 `time` 得总耗时；从 `/data/stream` 按原序找第一项类型为 `text-chunks`、`reasoning-chunks` 或存在 `name` 的块，其 `time0` 减起点得首字时间。无可用首块不猜，不从用户输入开始计时。
- 去重：`data/message/id`，本机唯一，未见跨文件重复。
- 时间：顶层 `time`（unix 毫秒）。
- 核实记录（2026-12-07）：`totalTokens` = `inputTokens + outputTokens + cacheReadTokens + cacheWriteTokens` 对全部带用量的记录成立。`plugin run` 解析失败 0 条，逐行比对与期望一致；合计与客户端 `data/usage/totalTokens` 之和一致。本机模型均未在价格表中，计为未定价。

### 2.16 `oh-my-pi`

- 状态：已核实（2026-12-08，官方仓库 can1357/oh-my-pi，无本机数据，仅样本验证）。
- 根目录：`PI_CONFIG_DIR` 非空时为 `{home}/<PI_CONFIG_DIR>/agent`（独占）；否则依次取 `{home}/.omp/agent`、`{home}/.omp/profiles` 及 Linux `{env:XDG_DATA_HOME}/omp`。为避免与 `pi` 插件重复计数，不接入 `PI_CODING_AGENT_DIR` 和 `PI_CODING_AGENT_SESSION_DIR`。依据（2026-12-24）：`can1357/oh-my-pi` `b5d5c07`，`packages/utils/src/dirs.ts`；源码核实，未实机验证。
- 文件：`sessions/*/*.jsonl`、命名 profile 的 `*/agent/sessions/*/*.jsonl`；不接入 `.jsonl.gz` 归档。
- 会话：首行 `type` = `session` 的 `id`、`cwd`。
- 记录：`type` = `message` 且 `message/role` = `assistant`；`type` = `model_usage` 且 `purpose` 不以 `compaction:`、`branch-summary` 开头；`type` = `compaction`、`branch_summary` 条目的 `usage`。`toolResult` 不接入；`totalTokens` 为 0 的不产出。
- token：`input`、`output`、`cacheRead`（→ `cache_read`）、`cacheWrite`（→ `cache_write_5m`）直接映射；`cost` 为 omp 自算值，不映射 `reported_cost`。
- 模型：`message/model`，服务商 `message/provider`。`compaction`、`branch_summary` 取同文件此前最近的 `model_change`（`modelId`、`provider`），没有则记为解析失败。
- 时间：`timestamp`（rfc3339）。去重：条目 `id`，`ignore`。
- 待核实：`model_usage` 与 `compaction`、`branch_summary` 的用量是否双计（官方代码称两者都会写入，插件以排除 `purpose` 规避，需样本核对）；`toolResult.usage` 是否同时写入 `model_usage`；OpenAI 路径的 `input` 是否包含缓存；分叉复制后条目 `id` 是否保留；`model_change` 的字段名沿用 pi，压缩条目是否自带模型未核实。

- 独立计时：普通根下未压缩会话 JSONL 的同一 assistant 消息，有正 token 用量及有效 `message.duration` 时按原记录 `id` 补录总耗时，可选 `message.ttft` 为首字；不凭相邻消息估算。来源依据见 §2.0，新增计时字段未经本机实测。

### 2.17 `raccoon-work`

- 状态：已核实（2026-12-10，Windows 客户端 1.3.0 本机会话数据）。[商汤小浣熊官方介绍](https://www.sensetime.com/cn/products/raccoon-work)与[客户端下载](https://www.xiaohuanxiong.com/download)确认桌面版产品及平台。日志路径在 Windows 核实。
- 根目录与文件：`{home}/.office-raccoon/agent/log/sessions` 下的 `*.jsonl`，格式版本为 `box-agent-session-trace/v1`。截至 2026-12-24 未发现用户可改的位置设置。
- 记录：`/event` 为 `llm.response`，从 `/data/model` 和 `/data/provider` 取模型与服务商。时间取 `/timestamp`（rfc3339），按 `/llm_call_id` 去重。
- token：`/data/usage/prompt_tokens` 包含 `cached_tokens`，输入扣除缓存命中，缓存命中与 `/data/usage/completion_tokens` 单独记录。缺省缓存命中字段的响应按 0 记录缓存命中。
- 模型：本机 `~/.office-raccoon/agent/config/model-profiles.json` 的 `profiles[*].raccoonThinkingModels` 列出 11 个模型 ID。8 个配置档的模型 ID 集合相同；模型项提供思考等级配置。Box-Agent 实测的 `sn-deepseek-v4-1-flash-1017`、`sn-minimax-m4` 均在此表中。
- 计价：`box-agent` 和 `raccoon-work` 采用相同的公开 API 等价价，不是客户端积分或实际账单。Qwen4-Max 取 [OpenRouter 的 Alibaba Cloud Int. 标价](https://openrouter.ai/qwen/qwen4-max/)，MiniMax-M4 取 [MiniMax API 价](https://www.minimax.io/blog/m4)，GLM-5.3 与 GLM-5.3-Flash 取 [Z.ai API 价](https://docs.z.ai/guides/overview/pricing)，Kimi K3.1 Pro 取 [Moonshot API 价](https://platform.kimi.ai/)。这些没有生效日依据的报价按约定从 2025-01-01 起，不把核对日当成调价日。
- 通过通用映射规则去掉前缀 `sn-` 与可选后缀 `-p` 后按标准名称匹配（新型号无需逐条登记）。`sn-deepseek-v4-1-flash-1017`、`…-1214` 自 2026-09-10 起按 [DeepSeek 官方](https://api-docs.deepseek.com/quick_start/pricing/) 两档及节假日选择单价，不用谷价代表全天；SenseNova 6.9 Flash 采用[商汤官方美元定价](https://www.sensetime.com/en/news/sensenova-6-9-flash-20261216-1725)，见 [price-notes.md](price-notes.md)。
- `sn-sensenova-6-8-flash` 没有已核实的公开美元单价，去壳后按同系列同档位的 `sensenova-6.9-flash` 估算并标明“估算”；`sn-sensenova-6-8-flash-lite` 与三个 `raccoon-*` ID 没有已核实的单价，为未定价。[商汤官方模型列表](https://token.sensetime.com/docs/guides/account/model-list)

### 2.18 `box-agent`

- 状态：已核实（2026-12-10，Windows CLI 本机会话数据）。[官方项目的 trace 说明](https://github.com/Raccoon-Office/Box-Agent#agent-trace-diagnostics)记录了会话 trace 的格式、目录与文件名。
- 根目录依次为 `BOX_AGENT_SESSION_TRACE_DIR`、`{env:BOX_AGENT_HOME}/log/sessions`、`{home}/.box-agent/log/sessions`，匹配 `*.jsonl`。依据（2026-12-24）：本机 Box-Agent 1.0.7 的 `session_trace.py`、`user_paths.py`；实现核实，变量覆盖未实测。格式为 `box-agent-session-trace/v1`；本机核实 CLI 的 `cli-*.jsonl`，ACP 的同格式 trace 由官方说明记录。
- 记录：`/event` 为 `llm.response`，从 `/data/model` 和 `/data/provider` 取模型与服务商。时间取 `/timestamp`（rfc3339），按 `/llm_call_id` 去重。
- token：`/data/usage/prompt_tokens` 包含 `cached_tokens`，输入扣除缓存命中，缓存命中与 `/data/usage/completion_tokens` 单独记录。缺省缓存命中字段的响应按 0 记录缓存命中。Box-Agent 可连接不同模型服务，等价费按实际模型与服务商匹配。
- 计价：清单使用与 §2.17 相同的 `sn-` / `-p` 通用去壳映射规则，按全局价格表计价。

#### 客户端安装证据（2026-12-19）

- Windows 只读核对：PATH 中存在 `claude`、`codex`、`pi`、`mcode`、`agy`、`antigravity`、`kimi`、`qoder-cn`、`codebuddy`、`box-agent` 的可执行入口。本机卸载项实际名称包括 `WorkBuddy 5.12.3`、`CodeBuddy CN (User)`、`商汤小浣熊`。当前用户 MSIX 包注册表命中 `OpenAI.Codex_*`；Box-Agent 和 Claude Code 的用户 bin 路径也命中。Qoder CN 桌面安装不代表 Qoder-CN CLI，故只查后者命令。
- 未在本机命中、按上游入口声明：[Gemini CLI](https://google-gemini.github.io/gemini-cli/)、[OpenCode](https://opencode.ai/docs/)、[Grok Build](https://github.com/xai-org/grok-build)、[DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness)、[Oh My Pi](https://github.com/can1357/oh-my-pi)、[ZCode](https://github.com/zai-org/ZCode)。CodeBuddy CLI 的 npm/脚本入口见[安装文档](https://www.codebuddy.cn/docs/cli/installation)；IDE 与桌面安装见[官方页面](https://www.codebuddy.cn/downloads/)。
- 每份声明只列可执行入口、安装载荷中的特征文件或系统登记。18 份内置 agent 清单的 `paths`（如有）都已指向具体安装文件，无需把目录迁移为文件；空目录或只剩日志、配置的目录不会命中。自定义盘符通过 PATH 或卸载注册项识别；不扫描磁盘，不把日志目录、用户数据目录或 npm 缓存当作安装。缺省 npm shim、用户 bin 和桌面入口为补充候选；没有 Linux 实机验证；除上述命中外未逐一验证其他安装器版本。卸载后仍遗留可执行入口或注册项时，仅据这些标志无法区分损坏安装。

### 2.19 会话名称来源

一次请求可以没有标题；后写的标题、单独的会话索引和状态库也可提供名称。名称按**插件标识与会话标识**关联，不按文件名猜测；使用父会话名称不会将子会话的用量并入父会话。下表只记字段结构。下列声明的输出格式与优先级见 [plugin-spec.md](plugin-spec.md) §5.2 和 [ui.md](ui.md) §4.3。

| 插件 | 真正标题 | 没有标题时的提示词／父会话来源 |
| --- | --- | --- |
| `codex` | `session_index.jsonl` 的 `id/thread_name`，或版本化 `state_*.sqlite` 中 `threads.id/name` | `threads.title` 存首条输入，只能作短名；rollout 的 `event_msg.user_message`、`response_item` 用户正文也可提供短名，跳过环境块。父关系取 `session_meta.payload` 的 `parent_thread_id` 或 `source.subagent.thread_spawn.parent_thread_id`，以及库表 `thread_spawn_edges`。 |
| `antigravity` | `antigravity-cli/conversation_summaries.db` 的 `conversation_summaries.title`，按 `conversation_id` 关联 | brain 日志的 `USER_INPUT.content`：包装格式只取 `<USER_REQUEST>` 内文本，普通用户文本也可用；父会话为摘要表 `parent_conversation_id`。 |
| `codebuddy`、`workbuddy` | `type = "ai-title"` 的 `aiTitle`，与首条用量的位置无关 | 用户 `message.content` 中类型为 `input_text` 的块，兼容 `text`；子代理文件在 `projects/<项目>/<父会话>/subagents/` 时，父标识取中间的会话目录，不取项目目录。该父路径以 WorkBuddy 本机结构核实；CodeBuddy 本机无子代理文件，不把同格式样本算作实机证据。 |
| `qoder-cn` | `ai-title.aiTitle`；仅在实际有该记录时使用 | 首条 `user.message.content`，排除系统注入、工具返回。 |
| `kimi-code` | 会话目录 `state.json` 中 `isCustomTitle = true` 的 `title` | 同字段在 `isCustomTitle = false` 时只作为短名；wire 的 `agent.message.appended` 中真实用户内容也可提供短名。 |
| `deepseek-harness` | `type = "session/title"` 的 `data.title`，不取 `session/title-llm-request` | `user/message` 的 `data.content`；父标识取会话头的 `parentSession`。明文、zstd 使用相同记录结构。 |
| `raccoon-work` | 不用 `session.start` 的固定 `data.title` | 只取 `turn.input` 的 `data.content`、`data.prompt` 或 `data.title` 作为提示词短名。 |
| `box-agent` | 不用 `llm.request` 的固定 `data.title` | 真实 `turn.input.data.content` 提供短名。 |
| `command-code` | JSONL `session_info.name`、独立会话元数据名称 | 真实用户角色且 `message.meta.source=user` 的文本块提供短名；父关系取 `parentSessionId`，不读桌面索引。核实日期 2026-12-26。 |
| `claude-code` | `ai-title.aiTitle`、`custom-title.customTitle`；不用 `agent-name`、`last-prompt`、`slug` | 首条 `user.message.content` 字符串或文本块；忽略工具返回与注入提醒。 |
| `pi` | `type = "session_info"` 的 `name`；不用 `compaction.summary` | `type = "message"` 且 `message.role = "user"` 的首条真实输入。 |
| `opencode` | `session_v2.title`，不取 `slug` | `session_message` 中用户消息的 `data.text`；父标识取 `session_v2.parent_id`。 |
| `mcode` | `local_runtime_sessions.title`，按 `session_id` 关联，不取 `agent_name` | `local_runtime_message_rows` 中用户角色的 `data_json.msg_content`；父标识取 `local_runtime_sessions.parent_session_id`。 |
| `gemini-cli`、`grok-build`、`oh-my-pi`、`zcode` | 无本机样本证明的新增来源 | 不凭同类客户端推测字段。 |

表中来源核实日期：2026-12-20；其中原有随用量保存的标题字段亦在 2026-12-12 核实。没有本机样本的来源已在对应行单列。提示词仅在读取时合并空白、去首尾空白，前 60 个 Unicode 标量之外以“…”代替；本文不列任何实际会话的字段值。
OpenCode 按 `session_message.time_updated`、`session_v2.time_updated` 分别保存增量水位；MCode 分别保存用量 `id`、会话 `updated_at_ms`、消息 `id`。每个库使用同一条只读查询，只有标题更新时不等待新的用量或消息，也不把名称记录当作用量。

### 2.20 按需会话内容

Windows 上只读核对下表的字段结构；测试用虚构记录，不复制真实对话、用户名、路径或工具参数。用量扫描和会话投影各自独立，不使用模型请求中重放的消息作为正文。

| 来源 | 正文结构 |
| --- | --- |
| Claude Code、Qoder CN、Pi | 消息的角色与内容块；工具使用 / 工具结果按各自的调用 id 配对。思考块只取可见字段，不显示签名或加密载荷 |
| Codex | 事件中的用户提交、response_item 的公开答复、工具和可见摘要；明文及多帧 zstd 共用，数据流区分压缩，密文不展开 |
| Box-Agent、Raccoon Work | turn.input/turn.output、tool.request/response；不抓取 llm.request 中的历史消息 |
| Antigravity | USER_INPUT、PLANNER_RESPONSE 及其 tool_calls、GENERIC；无调用 id 的工具按轮内顺序配对 |
| CodeBuddy、WorkBuddy | message、reasoning、function_call、function_call_result；主文件优先于 subagents |
| Kimi Code、DeepSeek Harness | 前者 agent.message.appended 中的完整消息；后者 user/message、assistant/message、tool/call、tool/result，不从上下文重放或请求快照重复取消息 |
| Command Code | 项目会话 JSONL 中的真实用户消息、助手文本及工具调用和结果；桌面索引不再重复读取同一会话。 |
| MCode、OpenCode | 分别从 local_runtime_message_rows 与 session_message 按 session_id 绑定参数，按记录序号稳定读取；只读，不把相邻会话放进结果 |
| Gemini CLI | 本机**未实机核实**。参考[官方 ChatRecordingTypes](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingTypes.ts)；按 user/gemini、content、thoughts 与 toolCalls 映射，JSONL 与旧版 messages 数组都有虚构样本。按[官方记录读取器](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingService.ts)的语义处理同标识替换、内容/工具结果补丁、批量删除、重排和撤回，并支持初始与新版消息数组快照，其他元数据不展示 |

### 推理强度与会话标识

用量路径依据本机日志字段核对（2026-12-19）。所有可选值按记录或文件内上下文读取；不根据模型、token 数或设置界面补猜强度。

| 插件 | 用量记录的强度 |
| --- | --- |
| `claude-code` | 助手记录顶层 `/effort` |
| `codex` | 同文件上一条 `turn_context` 的 `/payload/effort`，缺失时取 `/payload/collaboration_mode/settings/reasoning_effort`；普通和压缩日志一致 |
| `kimi-code` | `llm.request` 的 `/thinkingEffort` 优先，缺失时取当前 `profile.bind` 的同名字段 |
| `pi` | 助手的 `/message/thinkingLevel` 优先，缺失时取文件内最近 `thinking_level_change` 的 `/thinkingLevel` |
| `deepseek-harness` | `model/selection` 的 `/data/reasoningEffort` 优先，缺失时取 `request/header` 的 `/data/header/config/reasoningEffort` |
| `qoder-cn` | 文件内 `runtime-config` 的 `/reasoningEffort` |
| `antigravity` | 取原始模型名末尾的最后一个强度词（`minimal`、`low`、`medium`、`high`、`xhigh`、`max`、`thinking`），该客户端固定附加，只拆一个；`minimal`、`max`、`thinking` 未在本机日志中见到。没有强度词时不拆 |

后续新增的 `command-code` 直接取助手记录顶层 `/effort`（存在时）。其他插件不填强度。`box-agent`、`raccoon-work` 的会话标识取顶层 `/session_id`。记录内没有会话标识的 `antigravity`、`kimi-code` 从声明路径中的会话目录名取得标识，不取项目目录或请求 ID。

### 2.21 `command-code`

- 2026-12-26 本机 Windows 结构核实：桌面线程索引中 41/41 个 transcript 标识对应 CLI 的项目 JSONL 会话；桌面与 CLI 对这些会话共用记录，接入一个插件，不重复计量索引。
- 安装标志：PATH 的 `commandcode` 与 Windows 卸载登记 Command Code。数据根按 `HOME`、`USERPROFILE` 和系统用户主目录解析 `.commandcode/projects`，保留所有实际存在的候选，由本体去重相同物理根；按项目目录查找 UUID 命名的 `.jsonl` 及其 `.meta.json`，不扫描装有其他软件的盘符。
- JSONL `type=message`、`message.role=assistant` 且具有真正用量时才计入，模型、强度、请求完成时刻分别为顶层 `model`、`effort`、`timestamp`。会话头提供会话标识与工作目录；会话标题、父会话从同一日志及经过验证的元数据按 §5.2 取值。
- `usage.inputTokens` 是含缓存读写的总输入，扣去 `cacheReadTokens` 与 `cacheWriteTokens` 为未缓存输入；长时缓存写入为总写入的子集；`usage.outputTokens` 映射输出。缺失的可选缓存字段沿用标准用量口径。使用稳定的 `message.meta.messageId` 合并 fork/clone 的历史副本，旧格式回退为真实 entry id 和原始时间；不将整会话或工具汇总重复计入。
- 日志的 `costUsd` 是客户端估算，部分精度超出现有单位，不冒充实扣金额；价格按本体全局规则计算。没有可靠的请求时长及首字字段，不给出猜测速率。无账户额度接入，G39/P14 保留独立。
- 全部入库测试样本为虚构；仅核对实际来源结构，未运行本机导入或真正账户测试。

### 2.22 豆包工作桌面及 CLI（调查结论，不适配）

- 桌面 2.42.5 的本机日志根位于 `{local_data}/DoubaoWork/User Data/<profile>/.doubaowork/agent_mode/workspace/.sessions/<session>/agents/<agent>/system/trajectory.jsonl`；CLI 2.42.1 独立位于 `{local_data}/doubao_cli`，其中 `agent_mode/*/workspace/.sessions/*/agents/*/system/trajectory.jsonl` 同样是角色及工具轨迹。两套目录不同，不据此推断账户计量独立。
- 桌面的 IndexedDB `context_window_usage` 存在系统提示、消息、工具、技能等占用及窗口容量字段，但未找到逐请求实际输入、输出、缓存及可靠计费字段。CLI 的 `usedTokens` 同样表示上下文占用，不是实际用量；问答导出不含可靠计量。
- 社区实现 [token-monitor 的来源调查](https://github.com/Javis603/token-monitor/issues/586)、[loongsuite-pilot 的 Windows/macOS 实测](https://github.com/alibaba/loongsuite-pilot/blob/main/docs/doubao-work.md)、[token-watcher 的估算规则](https://github.com/luwill/token-watcher/blob/main/src/collectors/doubao.js) 也说明上下文占用不能直接作为逐请求账本；[CLI 日志结构调查](https://github.com/deepcoldy/botmux/blob/master/docs/doubao.en.md) 与 [ACP 集成调查](https://github.com/BytePioneer-AI/codex-host/blob/main/docs/harnesses/doubao/doubao-harness-integration.md) 未提供真实用量出口。账户额度是否可查与本地逐请求计量是不同问题。
- 用户于 2026-12-26 决定不适配豆包，不发布空插件，不把上下文占用伪作 token 消耗。本次结构调查不能代表其他版本不存在真实用量。没有读取或迁移凭据。

## 3. 额度插件

额度接入写在对应的 Agent 插件中（同一插件同时提供用量与额度），或作为独立的服务插件（`kind = "service"`）。

| 插件 id | 内容 | 账户 | 状态 |
| --- | --- | --- | --- |
| `claude-code` | Claude 订阅窗口 | auto | 待核实（第三方实现为据，仅样本验证，不做真实查询） |
| `codex` | ChatGPT 订阅窗口（补充被动额度） | auto | 已核实（2026-12-07，官方客户端源码与真实账户查询） |
| `antigravity` | 按模型组展示 5 小时、每周窗口 | auto | 已核实（2026-12-21，官方 CLI 1.6.1 的本机输出结构，见 §3.1） |
| `gemini-cli` | Gemini Code Assist 配额 | auto | 已核实（2026-12-07，官方客户端源码；未经真实账户验证） |
| `deepseek` | DeepSeek 余额 | manual | 已核实（2026-12-07，官方文档；未经真实账户验证） |
| `openrouter` | OpenRouter 余额 | manual | 已核实（2026-12-07，官方文档；未经真实账户验证） |
| `siliconflow` | 硅基流动余额（国内、国际站） | manual | 暂缓（[pending.md](pending.md) P01） |
| `zhipu-coding` | 智谱 GLM 编程套餐 | manual | 已核实（2026-12-07，官方客户端源码；未经真实账户验证） |
| `kimi-coding` | Kimi 编程套餐 | manual | 暂缓（[pending.md](pending.md) P02） |
| `minimax-coding` | MiniMax 编程套餐 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `newapi` | New API 兼容中转站 | manual | 已核实（2026-12-07，官方服务端源码；未经真实账户验证） |
| `sub2api` | Sub2API 兼容中转站 | manual | 已核实（2026-12-07，官方服务端源码；未经真实账户验证） |
| `relay-balance` | 通用 `/user/balance` 中转站 | manual | 暂缓（[pending.md](pending.md) P04） |
| `copilot-cli` | Copilot 配额 | 待调研 | 暂缓（[pending.md](pending.md) P12）：无官方额度接口 |
| `codebuddy` | CodeBuddy 套餐用量 | 待调研 | 不做：没有额度接口 |
| `deepseek-harness` | DeepSeek 平台账户 | 待调研 | 不另做插件：额度由 `deepseek` 插件覆盖 |
| `stepfun` | 阶跃星辰余额 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `novita` | Novita 余额 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `xiaomi-mimo` | 小米 MiMo 按量余额 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `xiaomi-mimo-token-plan` | 小米 MiMo Token 套餐 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `zhipu-balance` | 智谱账户余额 | manual | 暂缓（[pending.md](pending.md) P05）：官方文档没有账户余额接口 |
| `zenmux` | ZenMux 订阅窗口 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `opencode-go` | OpenCode Go 用量窗口 | manual | 暂缓（[pending.md](pending.md) P13） |
| `ollama-cloud` | Ollama Cloud 余额与窗口 | manual | 已核实（2026-12-07，官方文档与样本；未经真实账户验证） |
| `command-code` | Command Code 额度 | manual | 暂缓（[pending.md](pending.md) P14） |

### 3.1 订阅（使用客户端登录态）

**`antigravity`**

- 来源：[官方 CLI usage 文档](https://antigravity.google/docs/cli/commands/usage)。2026-12-21 本机 agy 1.6.1 核实 `agy usage --json`，程序使用自己的登录状态，不需要插件读取令牌；本体每 300 秒查询一次。
- 映射：成功响应的 `status` 为 `SUCCESS`。`command.data.groups[]` 的 `name` 为行标题；在各组的 `buckets[]` 中按 `window` 取 `5h` 和 `weekly`，不依赖返回顺序。`id` 标识窗口，`remaining_fraction` 是 0–1 的剩余比例。`reset_time` 为 RFC 3339 UTC；原始剩余比例恰好为 1 时不显示倒计时，保留额度窗口；比例未满且有重置时间时显示倒计时，即便显示精度下看起来已满。
- 组名精确匹配：`Gemini Models` 默认显示并排在首行；`Claude and GPT models` 默认隐藏，开启后在次行显示 Claude 角标。5 小时窗口满额时，前者返回的 `reset_time` 为查询时刻加 5 小时，后者没有该字段；两种情况均不显示倒计时。公开样本保留协议组名，窗口标识、比例和时刻均为虚构，不含真实账户输出。

**`claude-code`**

- 凭据：根目录下 `.credentials.json`（Windows、Linux），macOS 钥匙串服务 `Claude Code-credentials`（取不到时读该文件）；字段 `/claudeAiOauth/accessToken`，过期 `/claudeAiOauth/expiresAt`（unix_ms）。
- 请求：`GET https://api.anthropic.com/api/oauth/usage`，头 `Authorization: Bearer <令牌>`、`anthropic-beta: oauth-2025-04-20`。
- 映射：窗口对象 `five_hour`、`seven_day`、`seven_day_sonnet`、`seven_day_opus` 的 `utilization`（0–100 的百分比）与 `resets_at`（RFC 3339 字符串，可为 null）；缺失或为 null 的窗口省略。`extra_usage` 等其他键不映射。
- 非官方接口，无官方文档。依据第三方实现的源码与测试样本（[cship](https://docs.rs/crate/cship/1.7.1/source/src/usage_limits.rs)、[clauth](https://docs.rs/crate/clauth/0.5.4/source/src/usage/fetch.rs)、[burnrate](https://docs.rs/crate/burnrate/0.1.8/source/src/providers/claude.rs)），未经真实账户验证。

**`codex`**

- 凭据：根目录下 `auth.json` 的 `/tokens/access_token` 与 `/tokens/account_id`，两者缺一即报 `credential_missing`；不取刷新令牌。
- 请求：`GET https://chatgpt.com/backend-api/wham/usage`，头 `Authorization: Bearer`、`chatgpt-account-id`。
- 映射：`rate_limit/primary_window`、`secondary_window` 的 `used_percent`、`limit_window_seconds`（÷60 为分钟，非整分钟报 `bad_response`）、`reset_at`（Unix 秒）；`plan_type` 为套餐名。空的副窗口省略，不映射积分余额。窗口 `id` 与被动额度一致（`primary`、`secondary`）。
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
| `stepfun` | `GET https://api.stepfun.com/v1/accounts`（[官方文档](https://platform.stepfun.com/docs/zh/api-reference/accounts/get)） | `balance`（JSON 浮点数），CNY |
| `novita` | `GET https://api.novita.ai/openapi/v1/billing/balance/detail`（[官方文档](https://docs.novita.ai/api-reference/basic-get-user-balance)） | `availableBalance`（字符串，单位 1/10000 美元）÷ 10000，USD |
| `xiaomi-mimo` | `GET https://api.xiaomimimo.com/v1/platform/balance`（[官方文档](https://mimo.mi.com/docs/en-US/api/asset/balance-get.md)） | `balance_infos[]` 每项一个余额：`total_available`（字符串）为金额，`currency` 为币种；币种非 USD、CNY 时报 `bad_response` |
| `zhipu-balance` | 暂缓：官方文档没有账户余额接口（[pending.md](pending.md) P05） | — |

### 3.3 编程套餐

| 插件 | 请求 | 映射 |
| --- | --- | --- |
| `zhipu-coding` | `GET https://<站点>/api/monitor/usage/quota/limit`，站点 `open.bigmodel.cn`、`bigmodel.cn`、`api.z.ai`；`Authorization` 直接填套餐密钥，不加 `Bearer`。团队版：组织、项目为可选输入，填写时发送请求头 `bigmodel-organization`、`bigmodel-project`，填写组织时另带查询参数 `type=2`。依据 [接口说明](https://github.com/zai-org/ZCode/blob/main/docs/bigmodel-coding-plan-usage-quota.md)、[查询实现](https://github.com/zai-org/ZCode/blob/main/packages/services/src/usage-stats/providers/bigmodelUsageQuotaProvider.ts) | `data/limits[]` 按 `type`、`unit`、`number` 识别窗口；MCP 月窗口显示为“MCP”（[展示实现](https://github.com/zai-org/ZCode/blob/main/packages/ui/src/lib/codingPlanQuotaPresentation.ts)）：`percentage` 为已用百分比，`nextResetTime`（unix_ms）可缺；`data/level` 为套餐名 |
| `kimi-coding` | `GET https://api.kimi.com/coding/v1/usages`，`Authorization: Bearer`。暂缓：[旧版 CLI](https://github.com/MoonshotAI/kimi-cli/blob/main/src/kimi_cli/ui/shell/usage.py) 与[新版 CLI](https://github.com/MoonshotAI/kimi-code/blob/main/packages/oauth/src/managed-usage.ts) 读取的字段不同，计数值与 `used_ratio` 可能矛盾（[问题记录](https://github.com/MoonshotAI/kimi-code/issues/3951)） | 未定 |
| `minimax-coding` | `GET https://www.minimax.io/v1/token_plan/remains`，`Authorization: Bearer`（M Plan 密钥）（[官方说明](https://platform.minimax.io/docs/m-plan/faq.md)、[类型](https://github.com/MiniMax-AI/cli/blob/main/src/types/api.ts)、[换算](https://github.com/MiniMax-AI/cli/blob/main/src/utils/quota.ts)） | `model_remains[]` 每项两个窗口：`current_interval_remaining_percent`、`current_weekly_remaining_percent` 为剩余百分比（0–100），已用 = 100 − 剩余；缺失的窗口不产出；`status` 未映射 |
| `zenmux` | `GET https://zenmux.ai/api/v1/management/subscription/detail`，`Authorization: Bearer`（Management 密钥）（[官方文档](https://zenmux.ai/docs/api/platform/subscription-detail.html)） | `data/quota_5_hour`、`data/quota_7_day`：`used_flows` 为已用，`max_flows` 为上限（单位未经官方确认，暂按 credits），`resets_at` 为 ISO 8601，为 null 时省略；已用超过上限按 100% 计；`max_flows` ≤ 0 报 `bad_response` |
| `opencode-go` | `GET https://opencode.ai/zen/go/v1/usage` | 暂缓：返回字段无法确认（[pending.md](pending.md) P13） |
| `ollama-cloud` | `GET https://ollama.com/api/balance`，`Authorization: Bearer`（[官方文档](https://docs.ollama.com/api/balance)） | `included/balance_usd` 为余额，`included/allowance_usd` 为总额，标签固定为“包含额度”，`purchased/balance_usd` 为余额（必填），USD；不产出窗口 |
| `xiaomi-mimo-token-plan` | `GET https://token-plan-cn.xiaomimimo.com/v1/platform/token_plan`，`Authorization: Bearer`，密钥以 `tp-` 开头（[官方文档](https://mimo.mi.com/docs/en-US/api/asset/credits-get.md)） | `plan_code` 为套餐名；窗口 `quota/used_credits`（已用）与 `quota/total_credits`（总量），单位 `credits`；`period/end_at` 未映射（[pending.md](pending.md) P15） |
| `command-code` | `GET https://api.commandcode.ai/alpha/billing/credits` 等多个请求，长期 apiKey | 暂缓：`credits`、`windowLimits` 结构未知（[pending.md](pending.md) P14） |

### 3.4 中转站

| 插件 | 输入 | 请求 | 映射 |
| --- | --- | --- | --- |
| `newapi` | 站点地址、访问令牌（`profile:read` 权限）、用户 id（可选，旧版实例需要）、额度单位（缺省 500000 = 1 美元） | `GET {{input.base_url}}/api/user/self`，头 `Authorization: Bearer`；填写用户 id 时另带 `New-Api-User` | 余额 = `data/quota ÷ 单位`，总额 = `(data/quota + data/used_quota) ÷ 单位`；200 且 `success = false` 时 `rejected` |
| `sub2api` | 站点地址、API 密钥 | `GET {{input.base_url}}/v1/usage`，`Authorization: Bearer` | USD。按密钥限额时窗口显示为“总额度”，读取 `remaining`、`quota/limit`、`quota/used` 与 `rate_limits`；钱包模式 `balance`（可为负）；订阅模式 `remaining = -1` 表示不限，省略余额；200 且 `isValid = false` 时 `rejected` |
| `relay-balance` | 站点地址、API 密钥 | `GET {{input.base_url}}/user/balance` | 暂缓：认证头格式、币种与换算没有官方来源 |

`newapi` 依据服务端源码固定提交 `6e40d9a`（[路由](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/router/api-router.go)、[访问令牌权限](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/middleware/access_token_routes.go)、[响应](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/controller/user.go)、[额度单位](https://github.com/QuantumNous/new-api/blob/6e40d9a639ff048ac4e0ac6634b724a8c16215cb/common/constants.go)）；该提交用访问令牌调用时不要求 `New-Api-User`。

`sub2api` 依据服务端源码固定提交 `aa5d53f`（[路由](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/server/routes/gateway.go)、[认证](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/server/middleware/api_key_auth.go)、[响应](https://github.com/Wei-Shaw/sub2api/blob/aa5d53fe81509314f371d53e3b3aa6495ac88b00/backend/internal/handler/gateway_handler.go)）。

### 3.5 不支持的来源

以下接入方式与插件规范的安全约束冲突，不提供：

| 来源 | 原因 |
| --- | --- |
| Grok 订阅额度 | 响应为无公开定义的 protobuf，不是 JSON |
| WorkBuddy 套餐 | 通过本机进程间通信代发请求 |
| 用任意本机程序或插件脚本采集用量或执行其他操作 | 用量采集仍只读本机数据；只允许额度查询使用受支持、已声明的固定程序与参数并读取 JSON（[plugin-spec.md](plugin-spec.md) §6.2.1） |
| 火山方舟编程套餐 | 需要 AK/SK 签名算法，属于为单一平台定制的代码 |
| 任何需要刷新 OAuth 令牌的查询 | 刷新会使客户端登录失效（[plugin-spec.md](plugin-spec.md) §3.4） |

## 4. 图标来源

内置插件 `icon` 取自下表官方来源，统一导出为 128×128 px 透明底 PNG（无白色底板，图形等比铺满画布）。标为“单色”的插件在清单中设置 `icon_monochrome = true`，运行时以当前主题文字色着色并保留透明像素；标为“彩色”的保留原色。图标的商标归各自所有者，仅用于识别对应软件，不在本仓库的 MIT 许可范围内。

| 插件 id | 来源链接 | 尺寸与底色 | 类型 | 处理方式 | 核对日期 |
| --- | --- | --- | --- | --- | --- |
| `antigravity` | [直链](https://antigravity.google/assets/image/antigravity-logo.png) | 128 px、透明底 | 彩色 | 裁掉透明留白，保留原渐变 | 2026-12-22 |
| `box-agent` | [直链](https://avatars.githubusercontent.com/u/5978574?s=512) | 128 px、透明底 | 单色 | 浅灰底按亮度抠除，黑色线稿转为纯黑加 alpha | 2026-12-22 |
| `claude-code` | [来源页](https://code.claude.com/docs/en/overview)（`site-logo-dark.svg` 字标中的星芒路径） | 128 px、透明底 | 彩色 | 取官方 SVG 星芒矢量渲染，`#d97757`，去深色底板 | 2026-12-22 |
| `codebuddy` | [直链](https://download.codebuddy.cn/web/website/d14c01b13d4f1e11154cda61d6d103b1ffa0c01e/assets/logo.svg) | 128 px、透明底 | 彩色 | 官方圆形标志原样渲染，四角透明，满幅 | 2026-12-22 |
| `codex` | [直链](https://openai.com/favicon.svg) | 128 px、透明底 | 单色 | 只保留花结路径，去圆底，纯黑 | 2026-12-22 |
| `deepseek` | [直链](https://www.deepseek.com/favicon.ico) | 128 px、透明底 | 彩色 | 裁掉透明留白，保留品牌蓝 | 2026-12-22 |
| `deepseek-harness` | [直链](https://raw.githubusercontent.com/deepseek-ai/deepseek-harness/master/apps/web/public/favicon.svg) | 128 px、透明底 | 单色 | 官方黑色鲸矢量渲染 | 2026-12-22 |
| `gemini-cli` | [直链](https://raw.githubusercontent.com/google-gemini/gemini-cli/main/packages/vscode-ide-companion/assets/icon.png) | 128 px、透明底 | 彩色 | 只保留渐变 `>` 符号，去深色底板与渐变边框 | 2026-12-22 |
| `grok-build` | [直链](https://avatars.githubusercontent.com/u/130314967?v=4) | 128 px、透明底 | 单色 | 黑底按亮度抠除，白色图形转纯黑 | 2026-12-22 |
| `kimi-code` | [来源页](https://www.kimi.com/resources/kimi-brand)（`kimi-logo-assets.zip` 内 `Logomark_Light.svg`） | 128 px、透明底 | 单色 | 去黑底板，K 与圆点转纯黑（圆点原为蓝色） | 2026-12-22 |
| `mcode` | [直链](https://agent.minimaxi.com/assets/logo/apple-touch_v2.png) | 128 px、透明底 | 彩色 | 从四角漫水去白底，内缩去白边，保留原渐变 | 2026-12-22 |
| `minimax-coding` | [来源页](https://github.com/MiniMax-AI/MiniMax-M1)（`repo-minimax-M1-logo-dark.png`，素材清单备选文件） | 128 px、透明底 | 彩色 | 取官方字标中的渐变波形，去掉 MINIMAX 文字 | 2026-12-22 |
| `newapi` | [直链](https://raw.githubusercontent.com/QuantumNous/new-api/main/web/public/logo.png) | 128 px、透明底 | 彩色 | 裁掉透明留白，保留原色 | 2026-12-22 |
| `novita` | [直链](https://novita.ai/logo/logo_small.svg) | 128 px、透明底 | 单色 | 官方黑色矢量渲染 | 2026-12-22 |
| `oh-my-pi` | [直链](https://raw.githubusercontent.com/can1357/oh-my-pi/main/packages/browser-relay/extension/icons/omp-128.png) | 128 px、透明底 | 彩色 | 按官方扩展图标几何重绘矢量，保留紫色渐变 | 2026-12-22 |
| `ollama-cloud` | [直链](https://raw.githubusercontent.com/ollama/ollama/main/docs/favicon.svg) | 128 px、透明底 | 单色 | 官方羊驼矢量改纯黑渲染 | 2026-12-22 |
| `opencode` | [直链](https://opencode.ai/apple-touch-icon-v3.png) | 128 px、透明底 | 单色 | 按官方图标几何重绘方框，去黑底，内块用 42% alpha | 2026-12-22 |
| `openrouter` | [直链](https://openrouter.ai/favicon/glyph.png) | 128 px、透明底 | 单色 | 黑色圆角底板按亮度抠除，白色图形转纯黑 | 2026-12-22 |
| `command-code` | [直链](https://raw.githubusercontent.com/CommandCodeAI/command-code/main/.github/commandcode/symbols/symbol.svg) | 128 px、透明底 | 单色 | 去除黑色底板与白色外框，取标志图形转为纯黑，裁切后铺满 | 2026-12-27 |
| `pi` | [直链](https://pi.dev/favicon.svg) | 128 px、透明底 | 单色 | 官方矢量纯黑渲染 | 2026-12-22 |
| `qoder-cn` | [直链](https://qoder.com/favIcon.svg) | 128 px、透明底 | 单色 | 去浅灰底板，图形矢量纯黑渲染 | 2026-12-22 |
| `raccoon-work` | [直链](https://sta-volc.xiaohuanxiong.com/raccoon-website/prod/mime-v1/favicon.svg) | 128 px、透明底 | 单色 | 只渲染藏青路径并改纯黑，白色部分镂空 | 2026-12-22 |
| `stepfun` | [直链](https://www.stepfun.com/step_favicon.svg) | 128 px、透明底 | 单色 | 去白色圆盘，保留阶梯方块，纯黑 | 2026-12-22 |
| `sub2api` | [直链](https://raw.githubusercontent.com/Wei-Shaw/sub2api/main/assets/logo.svg) | 128 px、透明底 | 彩色 | 去深蓝底板与阴影，S 保留渐变并将浅端加深以在白底可见 | 2026-12-22 |
| `workbuddy` | [直链](https://assets.workbuddy.cn/web/workbuddy/d14c01b13d4f1e11154cda61d6d103b1ffa0c01e/assets/logo.svg) | 128 px、透明底 | 彩色 | 官方圆形标志原样渲染，四角透明，满幅 | 2026-12-22 |
| `xiaomi-mimo` | [来源页](https://mimo.mi.com/)（官网 static 资源 `site-mimo-code.svg`） | 128 px、透明底 | 单色 | 取官方 MIMO 字母字形，重排为 MI/MO 两行，去黑底与 Xiaomi 字样 | 2026-12-22 |
| `xiaomi-mimo-token-plan` | [来源页](https://mimo.mi.com/)（官网 static 资源 `site-mimo-code.svg`） | 128 px、透明底 | 单色 | 同 `xiaomi-mimo` | 2026-12-22 |
| `zcode` | [直链](https://raw.githubusercontent.com/zai-org/ZCode/main/packages/desktop/build/icons/512x512.png) | 128 px、透明底 | 单色 | 黑色底板按亮度抠除，白色 Z 转纯黑 | 2026-12-22 |
| `zenmux` | [直链](https://cdn.marmot-cloud.com/storage/tbox-router/2025/08/18/mplTJpZ/big-logo.svg) | 128 px、透明底 | 单色 | 官方章鱼矢量纯黑渲染 | 2026-12-22 |
| `zhipu-coding` | [直链](https://raw.githubusercontent.com/zai-org/ZCode/main/packages/desktop/build/icons/512x512.png) | 128 px、透明底 | 单色 | 官方组织头像与 `zcode` 图形相同，用同一张 | 2026-12-22 |

## 5. 按量定价来源

登记单位是插件而不是客户端安装。官方来源须能不登录地稳定读出模型和按量单价；订阅价、免费额度、积分倍率或客户端支持某厂商均不等同于该厂商的 token 单价。中转和网关公布的售价只属于自己的命名空间。相同 URL 和规则可由多个清单共用一次请求。没有可核对的公开按量来源就不声明，保留逐插件原因；实测核对日、官方页面、单位、厂商归属以及模型抽查随对应声明维护。不把示例 URL、页面文本或未经验证的推测当作有效来源。

内置第三方依次为 [LiteLLM](https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json)、[models.dev](https://models.dev/api.json) 和 [OpenRouter](https://openrouter.ai/api/v1/models)。第三方字段的单位要用相同模型的官方价核对，不能由字段名推定。第三方表与官方价不一致时按 [定价优先级](pricing.md) 选择，不能取平均。

### 5.1 内置插件登记（2026-12-22 核对）

这里的原厂与网关描述只用于定价命名空间；不代表这些客户端只支持对应厂商。网关只匹配自身前缀，Use Your Own Key（自带密钥，绕过网关）的用量不按网关收费。线上声明仅纳入能辨认模型、档位、用量单位的行，未录行继续按较低层来源或保持未定价；曾成功抓取过的模型后来未再出现或被过滤时，保留上次成功的价格。

| 插件 | 类型和公开来源 | 已声明范围与限制 |
| --- | --- | --- |
| `antigravity`、`gemini-cli` | 原厂，[Google AI Studio](https://ai.google.dev/gemini-api/docs/pricing) | 首页重定向只允许到 `aistudio.google.com`；按结构自动抽取全部按 token 计价文本模型的 Standard 价（USD/百万，含文本/音频同格时仅取文本价、按提示长度分档如 `≤ 200k` / `> 200k` 逐档提取，不枚举型号）；单元格写有未来生效日或限时价（如 `gemini-3.8-flash`、`gemini-3.6-flash`）、纯音频/图像/视频/嵌入模型与未上页模型不抽取，已核价行由快照提供；Antigravity 的 Claude 路由不算 Google 自营 |
| `claude-code` | 原厂，[Anthropic](https://platform.claude.com/docs/en/about-claude/pricing.md) | 标准文本输入、输出、缓存读及按 TTL 的写入；Haiku 5.5 保留输入档位，未抽取的 Fast 走快照 |
| `codex` | 原厂，[OpenAI](https://developers.openai.com/api/docs/pricing.md) | 标准与 Fast；只在确有对应报价时录短/长档与缓存，不套用 Batch 等价 |
| `deepseek`、`deepseek-harness` | 原厂，[DeepSeek](https://api-docs.deepseek.com/quick_start/pricing.md) | V4 Pro 与 V4.1 Flash 同时取高峰、空闲价；UTC+8 周一至五 09–12、14–18 为高峰，`cn` 放假日期全天空闲。Flash/Pro 按当前服务版本映射，历史分段见 [price-notes.md](price-notes.md) |
| `grok-build` | 原厂，[xAI](https://docs.x.ai/developers/models.md) | 重定向只允许到 `docs.grok.com`；文本标准价和严格小于 200,000 的整单档，其他层级走快照 |
| `kimi-code` | 原厂，[Moonshot](https://platform.kimi.ai/docs/pricing/chat) | 匿名页面内嵌静态行，分别取不同型号及缓存时长，不运行页面脚本 |
| `mcode`、`minimax-coding` | 原厂，[MiniMax](https://platform.minimax.io/docs/pricing/overview.md) | 国际自营实时推理；不把 US Hosting (by partners) 或同表第三方当原厂；另取 MiniMax 转售 DeepSeek-V4.1-Flash-1214 两档，限 `minimax/` 命名空间，时窗及节假日同 DeepSeek，已核对的历史 M3 标准/优先价留在快照 |
| `qoder-cn` | 母公司的原厂来源，[阿里云国际百炼](https://www.alibabacloud.com/help/en/model-studio/model-pricing.md) | 只取新加坡表明确标为 International 的通义千问等价价，不是 Qoder Credits 或自有账单；不套给其他原厂模型。内部标识由 `model_map` 对应到标准模型（§2.11） |
| `codebuddy`、`workbuddy` | 母公司的原厂来源，[腾讯混元](https://www.tencentcloud.com/document/product/1300/78937) | 仅自有 Hy 文本模型国际目录价，包含缓存读；其他厂商和套餐折扣不从此表带入 |
| `raccoon-work` | 原厂，[SenseTime](https://www.sensetime.com/en/news/sensenova-6-9-flash-20261216-1725) | 6.9 Flash 英文官方每百万 USD 报价；自营模型不与转售模型或账户积分混为一谈 |
| `stepfun` | 原厂，[阶跃星辰](https://platform.stepfun.ai/docs/en/guides/pricing/details) | 英文页明示按百万 token 的推理模型；TTS/分钟/字符价不录 |
| `xiaomi-mimo`、`xiaomi-mimo-token-plan` | 原厂，[小米 MiMo](https://mimo.mi.com/docs/en-US/price/pay-as-you-go) | Overseas → Real-time API，不匹配 Batch、中国区、音频或套餐配额 |
| `zcode`、`zhipu-coding` | 原厂，[Z.AI](https://docs.z.ai/guides/overview/pricing.md) | 国际纯文本按量报价；存储小时费不是写入单价 |
| `novita` | 网关，[Novita 模型接口](https://api.novita.ai/v3/openai/models) | 取 `price_per_m_decimal` 上的每百万 USD，不把内部缩放整数当美元 |
| `openrouter` | 网关，[OpenRouter 模型接口](https://openrouter.ai/api/v1/models) | 输入、输出、缓存读字段为每 token USD，相同解析规则和内置后备共用请求。仅 `deepseek/deepseek-v4-pro-0813` 与 `~deepseek/deepseek-pro-latest` 用 UTC 工作日 01–04、06–10；基础字段为谷价，高峰取 overrides，不套用中国节假日 |
| `zenmux` | 网关，[ZenMux 模型接口](https://zenmux.ai/api/v1/models) | 只收能无歧义合并的每百万 token USD 价，含分档、峰谷或未标条件相异价格的行不擅自取最便宜值 |
| `ollama-cloud` | 网关，[Ollama Cloud](https://ollama.com/pricing) | 只取常规 PAYG，非本地 Ollama 或套餐，仅 V4.1 Flash 和 V4 Pro 用 UTC 周一至五 12–18 峰价，其余为谷价，不套用中国节假日；其他只有一侧价格的错峰条目不混入 |
| `opencode` | 网关，[OpenCode Console Models](https://opencode.ai/docs/console/models/) | 用同页官方模型 ID 对照付费行；促销与原价混在一个单元格时不自动猜，也不适用于自带密钥 |
| `box-agent` | 无自家公开按量价 | 多供应商 CLI；原有嵌入价仅对本插件补充，不推广成其他来源的正式价 |
| `newapi`、`sub2api` | 无统一公开按量价 | 自建网关；各运营实例独立配渠道/倍率，不能认定任一网站报价适用于所有部署 |
| `pi`、`oh-my-pi` | 无自家公开按量价 | 通用自带密钥客户端，不运营一个覆盖所有支持模型的统一售价 |
| `command-code` | 网关，[Command Code Pricing](https://commandcode.ai/docs/resources/pricing-limits) | 取文档页内嵌的公开模型价格表（2026-12-28 核对），含分档与峰谷；属转售平台报价，仅在没有官方价和固定第三方来源报价时采用；限时折扣与免费条目不采用 |
| `lang-en` | 不适用 | 界面语言包，不承载用量或价格 |

内置通用官方来源另有 [BytePlus ModelArk](https://docs.byteplus.com/en/docs/modelark/model-pricing?redirect=1)。没有对应的内置客户端插件，不冒用别家清单。报价来自内嵌 JSON 中的 Markdown，限定 ByteDance、文本 Standard、128K/256K；不视其他厂商为 BytePlus 原厂。原官网按量来源、后备映射和抓取规则由声明数据控制，不按用户账户或设备来选。

### 5.2 第三方单位和归属

- LiteLLM 的 `input_cost_per_token` 等按 USD/token 原始十进制读取；以 Claude Sonnet 5.5 的输入 `0.000002` 为例，即 USD 2/百万，和官方页一致。发现价格带条件但缺失对应输入或输出、或出现未映射的价格阈值时跳过该行，不按无上限基础价替代；明确按缓存时长的字段不是上下文档位。
- models.dev 的 `cost.input` 等已经按 USD/百万；Claude Sonnet 5.5 的 `cost.input = 2` 与同一官方价格一致。只读有明确厂商映射和格式可判定的字段，不能把账户方案或同名转售模型当成原厂。
- OpenRouter 的 `pricing.prompt`、`completion`、`input_cache_read` 同为 USD/token。自身的 `openrouter/厂商/模型` 命名确保不会越权覆盖裸模型。
- 源数据出现与当前结构不可表示的组合、非 token 计量或不能判定的多档时，不回落到便宜档或填零。定价页所列来源状态反映最近一次获取和解析是否成功，并保留该来源上一次成功记录。
