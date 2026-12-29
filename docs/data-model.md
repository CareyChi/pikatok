# 数据模型

本文件规定数据库表、设置文件与迁移规则。文件位置见 [architecture.md](architecture.md) §5，价格表格式见 [pricing.md](pricing.md) §8，插件清单格式见 [plugin-spec.md](plugin-spec.md)。

## 1. 迁移

- 版本记在 `PRAGMA user_version`。迁移按序号内嵌在 store crate，每个迁移在一个事务中执行。
- 只有升级迁移，没有降级迁移。执行迁移前用 `VACUUM INTO` 把数据库备份到 `backups/pikatok-v<旧版本>.db`（WAL 模式下不直接复制文件），只保留最近一次升级前的备份；回退依靠该备份。
- 程序遇到高于自身的数据库版本时拒绝打开并提示，不尝试读写。
- 连接参数：`journal_mode=WAL`、`synchronous=NORMAL`、`foreign_keys=ON`、`busy_timeout=5000`、`journal_size_limit=16777216`（16 MiB）。
- 预写日志（`pikatok.db-wal`）写回主库后收缩：打开写连接并完成迁移后执行一次 `wal_checkpoint(TRUNCATE)`；写线程空闲 1 秒且该文件超过 16 MiB 时再执行一次。收缩不等待读取方：有读取方占用时放弃本次，下一次空闲再试。单个大事务进行期间该文件仍会临时增大。
- 新增的表以新迁移加入，不修改已发布的迁移。
- 迁移 12 在 `migration_12.sql` 中登记独立的会话短名回填待办 `prompt_backfill_v12`，并为待办保存失败尝试的文件标识、大小和修改时间。该回填不另设迁移。回填不重放账本；用量行、费用、请求数、日汇总、来源游标和插件摘要（`usage_digest`、`dedup_digest`）均逐项不变。

- 迁移 14 仅建立账户额度组可见性，原有组按声明默认值显示；不对 v13 的快照作回填。
- 迁移 15 建立分批重算进度表和同步期间的写入日志，并将重算枚举索引补足为四列。迁移可重复执行，不回填请求、不修改既有金额和日汇总。

- 迁移 16 创建 `model_hours`，由现有请求一次回填；不修改明细、定价、插件启停值或授权摘要。
- 迁移 17 增加 `request_timing_sources` 与 `usage_events.timing_filled_mask`；既有计时字段视为原生值，不重算或回填旧请求。独立计时补录随正常扫描进行，不改变既有用量与价格。
- 迁移 18 为 `daily_rollup`、`session_hours` 与 `model_hours` 增加首字合计和计数，从 `usage_events.first_token_ms` 回填，使存量汇总与全量重建一致。仅补这两列，不改 token、金额或请求数。当前数据库版本为 18；额度项目顺序与观测时间仍使用 `app_state`。

## 2. 数据表

事件时间存 UTC Unix 毫秒（`INTEGER`）。价格组生效边界 `price_from` 单独用文本保存，见下表。金额存纳元（`INTEGER`），附币种。token 计数存 `INTEGER`。例外：额度来源返回的数值（`quota_snapshots` 的 `used`、`limit`、`amount`、`total` 与提醒阈值 `alerts_sent.threshold`）单位与精度由来源决定，存十进制字符串（`TEXT`）。插件 id、数据流 id 为插件清单中的字符串。

### `plugins`

每个已发现插件（内置或用户）一行，记录用户侧状态。

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | TEXT PK | 插件 id |
| `enabled` | INTEGER | 0 / 1；有安装声明的内置 agent 首次按检测结果，其余内置缺省 1；用户插件仍须批准。仅额度插件不以此列决定可用性，保留旧值，不做启停迁移（[plugin-spec.md](plugin-spec.md) §2） |
| `enabled_origin` | TEXT | auto 跟随安装，或由运行期间可核实的新用量活动自动启用；user 保留手动选择。迁移时原 0 → user、原 1 → auto |
| `last_detected` | INTEGER NULL | 最近一次已确认的安装状态。命中立即确认，连续两个周期缺失才确认未安装；无法判定和首次缺失不落库。NULL 表示尚无确认或没有声明；0 → 1 时无论来源，均重新启用 |
| `approved_digest` | TEXT NULL | 用户批准时的访问声明摘要；内置插件为空 |
| `approved_access` | TEXT NULL | 用户批准时的访问声明内容（JSON：读取路径、访问主机、`url` 输入及缺省值），只用于授权对话框标出新增项；内置插件为空 |
| `extra_roots` | TEXT | 用户手动添加的根目录，JSON 数组 `[{ "id": 根目录 id 或 null, "path": 路径 }]` |
| `usage_digest` | TEXT NULL | 插件用量部分（`[[root]]`、`[[stream]]`，不含独立请求计时流及按其推导的专属根）的摘要；为空或与当前插件不同时按 I06 重读，重读完成后写入；仅重置仍存在且位于当前根目录内的来源。旧目录中的文件与已消失文件一样保留历史，去重摘要变化时除外 |
| `dedup_digest` | TEXT NULL | 决定去重键取值的部分的摘要：各数据流的 `dedup`、`on_duplicate`、`document_context` 与规则的 `set`（不含仅用于推理强度、计时或独立会话信息的上下文；纯会话信息流、独立计时流及其专属根也不改变用量去重摘要，规则见 [plugin-spec.md](plugin-spec.md) §11）；与当前插件不同时，重读同时删除该插件来自已消失文件的记录（这些记录的去重键无法按新组成重算，保留会与重读产生的记录重复计数） |

插件版本、来源（内置或用户）、加载错误只在内存中，不入库。

### `files`

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | — |
| `plugin_id` | TEXT | 插件 id |
| `stream_id` | TEXT | 数据流 id |
| `path` | TEXT | 绝对路径 |
| `file_key` | TEXT | 文件标识（Windows 文件索引号 / Unix inode） |
| `size`、`mtime` | INTEGER | 上次处理时的大小与修改时间 |
| `offset` | INTEGER | `jsonl` 已处理字节偏移；其他格式为 0 |
| `cursor` | TEXT NULL | `sqlite` 游标值 |
| `context` | TEXT NULL | 该位置处的上下文变量与 `delta` 基准 JSON |
| `bad_records` | INTEGER | 解析失败记录数 |
| `last_error` | TEXT NULL | 最近一次失败的原因（不含记录原文） |
| `inapplicable` | INTEGER | 1 表示 `sqlite` 数据流查询失败、记为“不适用” |
| `read_at` | INTEGER | 最近一次读取时间 |

`UNIQUE(plugin_id, stream_id, path)`。插件被删除后其行保留，重新出现时继续使用。

### `projects`

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | — |
| `path` | TEXT UNIQUE | 工作目录 |

项目名缺省取路径最后一级，同名时界面附上级目录区分。

### `usage_events`

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | — |
| `plugin_id` | TEXT | 产出该记录的插件 |
| `file_id` | INTEGER | → `files.id`，最近一次写入该记录的文件；用于按数据流统计与插件重读 |
| `dedup` | BLOB | 去重键摘要（SHA-256，32 字节） |
| `ts` | INTEGER | 请求时间 |
| `model` | TEXT | 原始模型名 |
| `provider` | TEXT NULL | — |
| `service_tier` | TEXT | 缺省 `standard` |
| `session` | TEXT NULL | — |
| `effort` | TEXT NULL | 推理强度（迁移 8）；旧记录初始为空，存在的源日志在用量摘要变化时重读。请求明细展示原值。按模型原名和非空强度分组统计 token，依次按模型升序、用量降序、最近请求时间降序、强度升序展示；不改变去重、计价和总用量 |
| `duration_ms`、`first_token_ms` | INTEGER NULL | 单次请求的耗时与首字时间，毫秒（迁移 10 新增，[plugin-spec.md](plugin-spec.md) §5）；没有数据为空。合并重复记录时与推理强度等元数据一同取自保留的那一条；独立计时来源按 §2 的 `request_timing_sources` 补录缺失值 |
| `timing_filled_mask` | INTEGER | 缺省 0；位值 1 表示总耗时来自独立计时来源，位值 2 表示首字时间来自独立计时来源，未置位的字段不按补录值清除或覆盖 |
| `session_title` | TEXT NULL | 会话标题（迁移 6 新增，[plugin-spec.md](plugin-spec.md) §5）；不参与去重键 |
| `project_id` | INTEGER NULL | → `projects.id` |
| `subagent` | INTEGER | 0 / 1 |
| `granularity` | INTEGER | 0 请求、1 汇总 |
| `input`、`cache_read`、`cache_write_5m`、`cache_write_1h`、`output`、`reasoning` | INTEGER | 标准记录 token 字段 |
| `reported_cost` | INTEGER NULL | 客户端自报费用，纳元 |
| `reported_currency` | TEXT NULL | — |
| `status` | INTEGER | 计价状态（[pricing.md](pricing.md) §6），枚举值在 model crate 固定，只增不改；6 = `NoEffectivePrice`，请求早于所有生效组，与层级缺价不同 |
| `price_model` | TEXT NULL | 命中的价格表模型 `id` |
| `price_from` | TEXT NULL | 命中价格组的绝对生效时刻：UTC 零点存 `YYYY-MM-DD`，其余存规范化的 UTC RFC 3339 文本（以 `Z` 结尾）。保存完整时刻及小数秒，不保留原始偏移写法。原有纯日期仍按 UTC 零点读取，无须改写行或重算旧金额 |
| `tier` | INTEGER NULL | 档位序号，从 0 起 |
| `currency` | TEXT NULL | — |
| `cost` | INTEGER NULL | 金额，纳元；仅 `priced` 时非空 |

约束与索引：`UNIQUE(plugin_id, dedup)`；`(ts)`；`(plugin_id, ts)`；`(model, ts)`；`(project_id, ts)`；`(session, ts)`；`(file_id)`；`(provider, model, price_model, plugin_id)`；部分索引 `(status) WHERE status <> 0`、`(ts) WHERE tier >= 1`。

峰谷不另设账本列：详情按请求时间、插件的有效价格表及同一峰谷策略重建，结果给出 `peak` / `off_peak` 和实际分项单价；无时段则不显示时段标签。早于全部生效组时详情给出模型与最早生效边界：UTC 零点仅显示日期，其他时刻按本机时区显示年、月、日、时、分。未计价筛选按 `status <> 0`，包含状态 6。

批量导入与增量写入期间均保留界面查询依赖的二级索引，读取线程并行并不改变单写线程的事务顺序。写线程可将连续的用量批次合并为单个事务，并在事务内聚合 `daily_rollup` 增减量；用量行、汇总与持久进度在同一事务原子提交，重新启动不从已完成文件的开头重复扫描。

### `request_timing_sources`

迁移 17 的独立计时来源表。每个 `file_id`（外键 `files.id`，删除时级联）和 `dedup` 构成复合主键，字段包括 `plugin_id`（TEXT）、`dedup`（BLOB）、`duration_ms`（INTEGER，正整数；NULL 表示同来源内有冲突，不能补录）、`first_token_ms`（INTEGER NULL，0 至总耗时；总耗时为 NULL 时亦为 NULL）；索引为 `(plugin_id, dedup)`。此表不保存来源 BLOB、原始文本或用量。

来源文件按（插件、数据流、路径）识别，同一个文件的普通流和计时流有各自文件状态。成功且稳定的完整 SQLite 或未压缩 JSONL 文件计时快照在单一写事务中替换该计时流的文件来源，并重新判定受影响的请求；失败、锁定、末行不完整或文件变化时不替换、不推进计时进度。已有原生总耗时优先，不覆盖；该值已存在而原生首字缺失时，只有一致的独立候选总耗时严格相等才补首字时间，来源撤回时保留原生总耗时。原生首字时间单独存在且不超过补录总耗时时保留，只补合法总耗时；无原生计时则补入合法计时。多个来源的计时值一致时可合并，冲突时不猜。来源可先于用量到达，保留等待匹配的候选；后到的匹配请求在写入事务中补录。自然消失的来源保留历史，成功快照删除键或显式重置文件时仅撤销该来源并重新判定。失败读取不得清除旧来源。写线程更新请求计时与各计时汇总的统计量，但不插入用量行、不重新计价、不改变 token、金额、请求数及其他非计时汇总。

### `session_hours`

迁移 9 的 UTC 整小时会话摘要按小时、插件、会话、模型、计价状态与币种区分，保存请求数、各 token、费用、最近时间、有耗时请求的输出 token 与耗时合计（迁移 10），以及首字合计与计数（迁移 18，同 `daily_rollup`）；更新、删除或替换请求时与原始行在同一事务增减。会话查询合并范围内的完整小时，两端不满一小时的部分仍从原始行读取；分组的标题与独立会话信息一起解析。此表不保存对话、工具参数或程序日志。

### `model_hours`

迁移 16 的模型小时汇总为 `WITHOUT ROWID` 表。主键依次为 `bucket, plugin_id, provider_known, provider, model, effort, unpriced, currency`。`bucket` 是 UTC 整点的 Unix 毫秒，与 `session_hours` 一致；`provider_known` 记录 provider 是否非 NULL，使缺失与真实空串分开。provider、effort、currency 的 NULL 在键中写为空串；`unpriced` 取 `status <> 0`。

每组保存请求数、input、cache_read、cache_write_5m、cache_write_1h、output、reasoning、整数费用（NULL 计零）、最近请求时间、有耗时请求的输出和耗时合计，以及首字合计与计数（同 `daily_rollup`）。插入、更新与删除明细时由触发器在同一事务维护；删除最近记录时通过索引重算该组最近时间。

模型列表及其思考等级合并查询范围内的完整 UTC 小时；不满一小时的首尾仍取明细，跨时区及不足一小时的区间不重复计数。带项目、会话或模型身份的下钻仍查明细。计价和显示口径不变，不存会话正文。

### `session_info`

迁移 11 新建本地会话信息表。复合主键 `(plugin_id, session)`：相同标识在不同插件中是不同会话。`title` 为真实标题，`title_ts` 为其来源时间（可空）；`prompt` 仅存 [plugin-spec.md](plugin-spec.md) §5.2 折叠空白后的首条提示词短名（最多 60 个 Unicode 标量，超出另加 `…`），`parent` 为同插件的父标识。不另存原始提示词。命名元数据不构成请求，不写入小时/日计数，不改变 token 或金额。

会话信息、用量与文件进度交给同一写线程，在同一事务内合并。`session_info_sources` 按 `(file_id, session)` 唯一保存各文件的候选，用读取顺序区分无时间的标题、首条提示词与父标识。重读一个文件只移除该来源，再以 `session_info_sources_key(plugin_id, session)` 重选仍存在的其他来源；清除插件数据与重建同样处理两表。
会话列表成批读取名称与父关系，不按行发起查询。独立名称使用 `session_info` 复合主键；用量内的非空标题另有部分索引 `usage_plugin_session_title(plugin_id, session, ts DESC, id DESC)`，不索引无标题明细。显示顺序见 [ui.md](ui.md) §4.3。

迁移 12 的回填只处理已登记的来源。坏记录跳过，继续读取其余记录；末尾半行不当作有效记录，但算作读到末尾。完整读到末尾且文件身份一致时，消费该来源的待办：只在同一会话确有首条真实用户提示词、其旧规则前缀与原 12 字短名匹配、且新短名更长时补长；候选不存在、前缀不符或不更长时保留原短名。

因占用、权限或来源消失而未完成读取时，保留旧短名与待办，将失败时文件的大小和修改时间随待办持久化。待办登记的文件标识仍与来源一致、且大小与修改时间均不变时不重复读取，任一实际变化后才再试一次；来源消失本身不算变化。此规则在进程重启或插件重载后仍适用。回填只在确有待办时运行，待办为空时不打开数据库；待办在内存中缓存，插件重载后重新读取。

### `daily_rollup`

概览与图表读这张表，不扫描请求表。插件列表的“有数据”标记在后台读取本表去重后的 `plugin_id`，不按安装状态或界面筛选缩小范围。

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `day` | TEXT | 本地日期 `YYYY-MM-DD`，按写入时的系统时区 |
| `plugin_id`、`model`、`project_id`、`status`、`tier`、`currency` | — | 维度；`project_id` 空记 0，`tier` 空记 -1，`currency` 空记空串 |
| `requests` | INTEGER | 请求数 |
| `input` … `reasoning` | INTEGER | 各 token 字段之和 |
| `timed_output`、`timed_duration_ms` | INTEGER | 有耗时的请求的输出 token 合计与耗时合计（迁移 10），供计算平均速率 |
| `timed_first_token_ms`、`first_token_requests` | INTEGER NOT NULL DEFAULT 0 | 有首字时间的请求的首字毫秒合计与请求数（迁移 18）；0 ms 计入分母，NULL 不计 |
| `cost` | INTEGER | 金额之和 |

主键为全部维度列。写线程在写入、替换、合并、重算请求的同一事务内增减；系统时区变化后按日期重建。模型（含思考等级）、项目与会话的平均首字时间均为所选范围内首字毫秒合计除以有首字的请求数，不平均各组的平均值；计数为零无值。只有实际计入的请求所属插件在推算来源集合中时，结果才标记为推算。独立计时补录与撤回同样增减相应汇总。

### `pricing_state`

`model_id` TEXT PK、`digest` TEXT：上次完成重算的有效价格摘要，按受影响的（插件、provider、模型）组合跟踪，含有效时段、节假日及适用开关/插件规则，不含来源核对时间（[pricing.md](pricing.md) §9）。

### `reprice_run`、`reprice_work`

仅在分批重算未完成时保留。`reprice_run` 最多一行：`id = 1`，`target` 为本次目标计价策略的摘要指纹。`reprice_work` 以 `(plugin_id, provider, has_provider, model)` 为主键；`has_provider` 区分无服务商与空名称。`applied` 为 NULL 表示该组尚未改写，非空表示最近一次实际应用的目标指纹。每批与请求金额、日汇总同一事务更新进度；最后一批提交完整摘要时清空两表。

### `reprice_ingest`

`(plugin_id, dedup)` 为主键，也是指向 `usage_events` 同名唯一键的外键；请求删除时同步清理该条日志。`target` 记录计价同步期间该请求最近一次实际写入使用的策略指纹。新增、替换或合并确有写入时，日志与请求、日汇总和来源游标同事务落盘；无变化重发不登记。补跑只从日志中取与目标不同的记录，按请求复合键查找，不为该日志额外扫描全表或重算整组。同步完成时清空；离线且价格缓存不可用或来源未经核验时不消费中断日志。已计价请求失去全部匹配时仍按原规则保留其财务快照（见 [pricing.md](pricing.md) §9）。

### `app_state`

`key` TEXT PK、`value` TEXT。键 `rollup_tz`：`daily_rollup` 所依据的系统时区（IANA 名），由 `RebuildRollup` 在同一事务写入。键 `purge_before`（数据清理时写入）：数据清理的截止日期（本地日期 `YYYY-MM-DD`，与 `daily_rollup.day` 同口径），此后入库的早于该日期的记录直接丢弃，避免整体重读的文件把已清理的记录恢复（K09）。键 `update_notice_version`：静默更新成功后待提示的版本号（与标题栏显示的版本字符串相同），开始显示提示时删除；与当前版本不一致时只删除不显示，手动更新交接时清除（[ui.md](ui.md) §4.9）。

额度观测状态按账户分别存储，键为 `quota_observation:<account_id>`。JSON 值的 `active_items` 为主动报告项目 ID 的有序数组（窗口在前、余额在后，未接收主动报告时为 null，已接收空报告时为空数组），`passive_items` 为已知被动窗口 ID 的有序数组，`passive_order_at` 为最近一次含有效项目的被动报告排序水位（UTC Unix 毫秒，无记录时为 null），独立于各项值的时间；`observed_at` 为项目 ID 到最近一次有效观测 UTC Unix 毫秒的对象。项目 ID 口径与 `quota_snapshots.item` 相同。状态和该报告的额度快照在同一写事务中落盘；删除账户时在账户删除事务中同时删除其键。

### `quota_accounts`

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | `AUTOINCREMENT`，删除后不复用，使迟到的写入不会落到新账户上 |
| `plugin_id` | TEXT | 提供该账户的插件 |
| `auto` | INTEGER | 1 为插件自动生成的账户（`account = "auto"` 或被动额度） |
| `label` | TEXT | 显示名；自动账户缺省为插件名 |
| `inputs` | TEXT | 非密钥输入值 JSON |
| `secret_refs` | TEXT | `{ 输入 id: 凭据管理器条目名 }` JSON；不存密钥本身。条目的服务名为 `pikatok`，条目名为 `<插件 id>/<输入 id>/<纳秒时间>-<序号>`，每次改密钥写新条目，账户提交后删旧条目 |
| `refresh_secs` | INTEGER NULL | NULL 跟随插件建议值或设置缺省（[dev-core.md](dev-core.md) Q05）；0 表示仅手动 |
| `enabled`、`sort` | INTEGER | — |

自动账户每个插件至多一个：`UNIQUE(plugin_id) WHERE auto = 1`。

### `quota_group_visibility`

迁移 14 新建 `quota_group_visibility(account_id INTEGER NOT NULL, group_name TEXT NOT NULL, visible INTEGER NOT NULL CHECK(visible IN (0,1)))`，主键为 `(account_id, group_name)`；`account_id` 引用 `quota_accounts.id` 并级联删除。只写用户实际选择；无行时取声明默认值，未声明组仍显示。不改既有账户、快照、账本或分组名。拖动依旧写 `quota_accounts.sort`，按拖动前显示顺序整组挪位，选用 `quota.order = "manual"`；不为额度组另存顺序。

### `quota_snapshots`

迁移 13 只新增可空的 `window_group` 列；不改已有额度项目标识、历史数据或用量账本。

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | — |
| `account_id` | INTEGER | → `quota_accounts.id`，级联删除 |
| `item` | TEXT | 窗口或余额的 `id`；余额加前缀 `balance:` |
| `window_group` | TEXT NULL | 来源提供的窗口分组名；余额和旧窗口为空，不替代 `item` 或 `label` |
| `label` | TEXT NULL | — |
| `ts` | INTEGER | 获取时间（被动额度为日志记录时间） |
| `used_ppm` | INTEGER NULL | 已用比例，百万分比 |
| `used`、`limit` | TEXT NULL | 来源给出绝对量时记录（十进制字符串） |
| `unit` | TEXT | `percent`、`tokens`、`requests`、`credits`、`money` |
| `window_minutes` | INTEGER NULL | — |
| `resets_at` | INTEGER NULL | 回满时间 |
| `amount`、`total` | TEXT NULL | 余额与总量（十进制字符串） |
| `currency` | TEXT NULL | — |

索引 `(account_id, item, ts)`。只在与同账户同项目的上一条不同时插入；主动和被动来源共用同账户同项目的最近有效观测时间。按 JSON 水位与通过账户、项目索引查询的最新历史快照时间中较新者裁决，不重扫历史；较早数据不覆盖当前值，较新的同值观测仅推进观测时间，不增加快照。等时刻的数据按提交顺序裁决。回退到旧版本后再次升级，即使旧版未更新 JSON，也不会用早于它所写最新快照的值覆盖当前值或评估提醒；旧版本未记录的同值观测和项目顺序变化不能重建。保留 180 天，每日清理一次。

### `quota_state`

每个账户一行：`account_id` PK（→ `quota_accounts.id`，级联删除）、`plan`、`fetched_at`、`error_kind`、`error_message`、`error_at`。

没有该账户观测状态键时，从既有快照推导当前项目及时间；无法区分来源的自动账户旧窗口按项目 ID 顺序保留，旧余额不补入被动顺序。首次有效报告即写入推导与报告合并后的状态，即使顺序与数值均未变化；后续按键读取，无须重复扫描历史。没有 `passive_order_at` 字段的旧 JSON，从已知被动项目的观测时间取最大值作为排序水位；没有状态键的旧账户则从推导出的被动窗口历史时间取最大值。主动顺序为 null 时仍按旧库口径读取既有窗口与余额；主动顺序已初始化后，当前列表先按最近成功主动报告顺序，再补入其余已知被动窗口。早于被动报告排序水位或含被拒绝的旧观测的报告不能重排已知项目，报告中不在现有被动顺序内且通过时间校验的新项目可追加；有有效项目时排序水位取原值与报告时间中较新者，同毫秒报告按提交顺序处理；新的有效报告可只改变顺序而不新增历史值。主动报告移除且不属于被动项目的项不再显示，历史仍保留。托盘、概览、提醒使用同一有效观测。

`error_kind` 存 [plugin-spec.md](plugin-spec.md) §7.3 的错误种类标识。主动查询成功时更新报告顺序、套餐与获取时间，清除三个错误列；失败时只写错误列，保留上次成功的数据与顺序。被动额度写快照及被动顺序，不写主动成功或错误状态；仅有被动报告的账户不视为已主动查询，不改变主动查询计划。

### `alerts_sent`

`account_id`、`item`、`threshold`、`period` 为主键；`account_id` → `quota_accounts.id`，级联删除。`item` 与 `quota_snapshots.item` 取值相同。`period` 是通知时窗口的 `resets_at`；窗口没有回满时间、以及余额阈值，记 0。同一周期内同一阈值只通知一次：存在 `period = 0` 或 `period` 尚未到达的记录时不通知（回满时间的小幅漂移不会造成重复通知）。主动报告在存储事务提交后，才对其中通过观测时间校验的项目评估提醒；较旧的主动观测不触发也不解除提醒。记录在以下情况删除，阈值重新生效：`period` 非 0 且已到达；已用比例回落到阈值以下（余额回升到阈值以上），且 `period = 0` 或当前 `resets_at` 与 `period` 不同。

### `profiles`

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `id` | INTEGER PK | — |
| `target` | TEXT | `claude_code`、`codex` |
| `name` | TEXT | — |
| `base_url` | TEXT NULL | 空表示官方登录 |
| `secret_ref` | TEXT NULL | 凭据管理器条目名（服务名 `pikatok`，条目名 `profile/<target>/<纳秒时间>-<序号>`）；改密钥写新条目，配置提交后删旧条目 |
| `models` | TEXT | 模型映射 JSON。键：Claude Code 为 `default`、`opus`、`sonnet`、`haiku`、`fable`，Codex 只有 `default` |
| `extra` | TEXT | 额外环境变量或配置键 JSON；与固定键同名时以 `extra` 为准。Claude Code 的值须为字符串 |
| `multiplier_ppm` | INTEGER | 计价倍率，百万分比；1 000 000 为原价 |
| `sort` | INTEGER | — |

### `switch_log`

`id`、`target`、`profile_id`（NULL 为“外部修改，配置未知”）、`ts`、`hash_before`、`hash_after`、`written_keys`（本次切换写入的键路径，JSON 数组，见 [dev-core.md](dev-core.md) §8.1）。请求按时间归属配置依据此表。

## 3. 设置文件 `settings.toml`

人可读写；程序写回时保留未知键。插件启停与根目录在数据库 `plugins` 表，不在此文件。

```toml
[general]
language = "zh-CN"          # zh-CN（内置）或语言插件 id；所选插件不可用时界面用简体中文，设置值保留
theme = "system"            # system | light | dark
usage_refresh_secs = 5      # 手动刷新间隔（本机用量，秒）：2 | 5 | 10 | 30 | 60
autostart = false
show_first_token = false    # 显示明细表首字列；不影响计时数据与抽屉

[money]
display = "USD"             # 展示币种（全体金额统一）：USD | CNY | EUR | JPY | GBP | HKD | TWD | KRW | SGD
# 汇率不在设置文件中：由程序联网取得，缓存在数据目录的 `rates.json`（`fetched_at` 与以 USD 为基准的各币种汇率），无手填项。

[pricing]
peak_pricing = true         # 按请求时间区分峰谷；关闭即按峰价
refresh_minutes = 30        # 定价自动获取间隔（分钟）：5 | 10 | 30 | 60，与版本检查无关

[overview]
range = "7d"                # today | 24h | 7d | 30d | month | all | custom；24h 恢复“24 小时”，锚点取刷新时的当前分钟
# custom_start = "2026-11-10T00:00"   # 本地时间，精确到分钟
# custom_end = "2026-12-09T02:14"
# custom_end_now = false    # 为 true 时终点随当前时刻，忽略 custom_end

[quota]
default_refresh_secs = 300  # 插件、账户与下一项都未设置刷新间隔时使用，最小 60
# quota_refresh_secs = 900  # 额度查询间隔；缺省按插件建议值；0 仅手动，其他值最小 60；账户自己的设置优先
order = "remaining"         # 账户排序：remaining（剩余比例升序）| manual（按 quota_accounts.sort）
# last_refresh_at = "2026-12-12T11:30:05+08:00"  # 程序写入：最近一轮额度查询开始的本地时间（RFC 3339，带本机 UTC 偏移）；启动时距此不足 60 秒则首轮推迟到此后 60 秒

[plugins]
order = []                # 软件顺序（插件 id 数组），设置的插件列表与概览客户端按钮共用；未列出的插件排在最后，按 id 排序

[update]
check_minutes = 5           # 更新检测频率（分钟）：5 | 10 | 30 | 60
automatic = false           # Windows 正式版自动安装偏好；每日构建强制有效但不改此值。检查与提示不受此项控制
# channel = "release"       # 仅用户主动选后写入 release 或 nightly；未写按实际构建（含 +提交号为 nightly，否则 release），保留原显式值

[developer]
unlocked = false            # 开发者设置已解锁（ui.md §4.6）
tab_focus = false           # Tab 键切换焦点
enhanced_readability = true # 增强可读性；关闭恢复原字色与字重
simulate_update = false     # 模拟更新：把当前通道最新的发行版视为新版本
tray_icon = "app"           # 托盘图标样式：app（应用图标）、battery（额度电池）
log_days = 7                # 日志保留天数（含当天）：1 | 3 | 7 | 14 | 30
log_max_mb = 10             # 全部日志合计大小上限（MB，1 MB = 1048576 字节）：5 | 10 | 20 | 50

[alerts]
thresholds = [80, 95]       # 窗口已用百分比
balance_below = []          # 余额阈值，如 [{ currency = "USD", amount = "5" }]
```

程序日志按系统本地日期每天一个文件。启动时、两项日志设置改变时、写入时跨日或合计超出上限时清理：先删超出保留天数的文件，合计仍超出则从最早日期起整个删除；只剩当天文件仍超出时，按行丢弃其较早内容，保留不超过上限的一半。只处理 `logs/` 下以日期命名的日志文件。

设置文件解析失败时程序以缺省值启动、不覆盖原文件，并在设置页显示错误位置。
