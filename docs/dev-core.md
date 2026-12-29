# 核心开发文档

本文件规定 model、plugin、pricing、store、ingest、quota、switch 各 crate 与内置插件的任务和实现规则；app crate 中线程编排、设置与开发工具的部分，以及构建与 CI（§9）也在这里。界面任务见 [dev-ui.md](dev-ui.md)。

## 1. 实现规则

### 1.1 通用

- crate 划分与依赖方向按 [architecture.md](architecture.md) §4，不新增 crate，不反向依赖。
- 库 crate 用 `thiserror` 定义各自的错误枚举；`anyhow` 只用于 app crate 的顶层。
- 外部输入（日志、数据库、HTTP 响应、插件清单、设置文件、价格表、CLI 配置文件）一律当作不可信：解析失败返回错误，不 `unwrap`，不 panic。
- 不吞错、不用默认值伪造成功；兜底只在文档明确规定处（如设置文件解析失败用缺省值启动并提示）。
- 金额与单价全程整数（[pricing.md](pricing.md) §5），十进制值用定点整数表示，禁止 `f32`/`f64` 参与计价与额度换算；界面展示时再格式化。
- 时间用 `jiff::Timestamp` 存储与比较；只有日汇总与界面展示转换为本地时间。

### 1.2 插件解耦

- 本体代码（`crates/`）中不得出现任何具体客户端或平台的名称、路径、字段名、接口地址与特判分支；这些只存在于 `plugins/`。例外：switch crate（§8）配置切换要改写 Claude Code 与 Codex 的配置文件，属于本体功能；`crates/pricing/data/` 下的价格数据文件含平台与模型名，但计价代码中不得出现具体模型名或平台名；校验这些数据文件的测试（`crates/pricing/tests/builtin_*.rs`）随数据文件算在此例外内。
- 某个插件需要规范没有的能力时，先按 [plugin-spec.md](plugin-spec.md) §11 扩展规范（通用能力），再实现；不为单个插件加特例。
- 标准用量记录、标准额度报告、清单结构、表达式、文件格式、错误种类任何一项变更，必须在同一次改动中同步：[plugin-spec.md](plugin-spec.md)、model 与 plugin crate 的类型、`plugins/plugin.schema.json`、全部受影响的内置插件及其样本与期望结果、[sources.md](sources.md) 中受影响的条目；不兼容变更按 plugin-spec.md §11 递增 `api_version`。

### 1.3 性能

- 日志按行流式读取（`BufRead`，缓冲 64 KiB）。加载插件时从各规则 `when` 中的字符串等值条件提取必需字面量，行内不含任何规则所需字面量时跳过 JSON 解析；任一规则没有字符串等值条件时，该数据流不做预过滤。
- 生产扫描（含首次导入）在每 1,000 条或文件末尾提交，文件检查点与相应标准记录同事务写入；扫描时保留查询索引。显式存储压力基准的批次上限为 64,000，不用于生产首次加载，也不将其重建索引的耗时作为本机真实导入成绩。
- 界面查询走 `daily_rollup` 或带时间范围的索引查询，不做全表扫描；账本分页用键集分页（`ts`、`id`），不用 `OFFSET`。
- 不轮询文件；额度按刷新计划查询；用户点击概览刷新图标时立即单次刷新全部账户。

### 1.4 测试

- 用量引擎与额度引擎的单元测试用 `crates/*/tests/` 下专为引擎编写的虚构插件与样本，不依赖内置插件。
- 内置插件的正确性由各自 `fixtures/` 保证：ingest 与 quota crate 各有一个测试遍历 `plugins/*`，运行全部样本（[plugin-spec.md](plugin-spec.md) §9），CI 必跑。
- 计价测试覆盖：档位边界（等于阈值、阈值 + 1）、输出条件、缺失单价、多生效期、服务层级缺失、`provider/model` 匹配、取整。
- store 测试用内存数据库或临时目录。
- 不写照抄实现的测试；测试不访问网络：额度引擎测试替换 `HttpClient`，主机、HTTPS 与重定向校验在调用 `HttpClient` 之前完成，由单测直接覆盖。
- 单个测试目标在本机运行超过 2 分钟时，按场景拆成可同时运行的多个目标。

### 1.5 公开仓库

示例与测试中的域名用 `example.com`，密钥用明显虚构的值；不提交真实路径、账户名、令牌与日志。内置插件的样本按 [plugin-spec.md](plugin-spec.md) §9.3 虚构化。

## 2. 共享层（model、store）

### 2.1 主要类型（model crate）

字段与 [plugin-spec.md](plugin-spec.md) §5、§7 一一对应，规范是唯一依据。

```rust
pub struct TokenCounts {
    pub input: u64, pub cache_read: u64,
    pub cache_write_5m: u64, pub cache_write_1h: u64,
    pub output: u64, pub reasoning: u64,
}

pub enum Granularity { Request, Aggregate }
pub enum ServiceTier { Standard, Priority, Flex, Batch, Fast }   // pricing.md §4.1

pub struct UsageRecord {               // 标准用量记录 v1，插件产出、未计价
    pub plugin_id: String,
    pub stream_id: String,
    pub dedup: [u8; 32],               // 去重键摘要（plugin-spec.md §4.5）
    pub dedup_parts: Vec<serde_json::Value>, // 去重键原文，供样本比对与开发工具，不入库
    pub ts: jiff::Timestamp,
    pub model: String,
    pub effort: Option<String>,        // 客户端原始推理强度，不影响计价或去重
    pub provider: Option<String>,
    pub service_tier: ServiceTier,
    pub session: Option<String>,
    pub cwd: Option<String>,
    pub subagent: bool,
    pub granularity: Granularity,
    pub tokens: TokenCounts,
    pub reported_cost: Option<Money>,
}

pub enum DuplicatePolicy { Ignore, Replace, Max }

#[repr(u8)]
pub enum PricingStatus {               // 数值写库，只增不改
    Priced = 0, UnpricedModel = 1, UnpricedVariant = 2,
    UnpricedComponent = 3, TierUnmatched = 4, TierUnknown = 5, NoEffectivePrice = 6,
}

pub enum Currency { Usd, Cny }
pub struct Money { pub nano: i64, pub currency: Currency }
pub struct Decimal(i128);              // 定点，9 位小数

pub struct Priced {
    pub status: PricingStatus,
    pub price_model: Option<String>,
    pub price_from: Option<jiff::civil::Date>,
    pub tier: Option<u8>,
    pub cost: Option<Money>,
}

pub struct Explanation {               // 账本抽屉的算式（ui.md §4.3）
    pub priced: Priced,
    pub basis_tokens: Option<u64>,     // 计档量
    pub tier_rule: Option<String>,     // 所落档位的条件，如 "计档量 > 200000"
    pub lines: Vec<ExplainLine>,
}
pub struct ExplainLine {
    pub field: &'static str,           // input、cache_read …
    pub tokens: u64,
    pub unit_price_micro: Option<i64>, // 微元/百万 token；None 为缺单价
    pub amount_nano: Option<i64>,
}

pub struct FileState {                 // files 表一行（data-model.md §2）
    pub plugin_id: String, pub stream_id: String, pub path: PathBuf,
    pub file_key: String, pub size: u64, pub mtime: jiff::Timestamp,
    pub offset: u64,
    pub cursor: Option<serde_json::Value>,
    pub context: serde_json::Map<String, serde_json::Value>,  // 上下文变量与 delta 基准
    pub bad_records: u64, pub last_error: Option<String>,
    pub inapplicable: bool, pub read_at: jiff::Timestamp,
}

pub enum Unit { Percent, Tokens, Requests, Credits, Money(Currency) }

pub struct QuotaWindow {               // plugin-spec.md §7.2
    pub group: Option<String>,         // 主动窗口可按组展示；未分组时不序列化该字段
    pub id: String, pub label: Option<String>,
    pub used_ppm: u32,                 // 已用比例，百万分比；由 used_percent 或 used/limit 得出
    pub used: Option<Decimal>, pub limit: Option<Decimal>,
    pub unit: Unit,
    pub window_minutes: Option<u32>,
    pub resets_at: Option<jiff::Timestamp>,
}
pub struct Balance {
    pub id: String, pub label: Option<String>,
    pub amount: Decimal, pub total: Option<Decimal>,
    pub unit: Unit,
}
pub struct QuotaReport {               // 标准额度报告 v1
    pub plan: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub balances: Vec<Balance>,
    pub fetched_at: jiff::Timestamp,
}
pub enum QuotaErrorKind {              // plugin-spec.md §7.3
    CredentialMissing, CredentialExpired, CredentialRejected, RateLimited,
    HostNotAllowed, Network, HttpStatus, Rejected, BadInput, BadResponse,
    ProgramMissing, ProgramFailed,
}

pub struct Account {                   // quota_accounts 一行
    pub id: i64,                                // 0 表示新建
    pub plugin_id: String, pub auto: bool, pub label: String,
    pub inputs: BTreeMap<String, String>,       // 非密钥输入
    pub secret_refs: BTreeMap<String, String>,  // 输入 id → 凭据管理器条目名
    pub refresh_secs: Option<u32>,              // None 跟随插件或设置；Some(0) 仅手动
    pub enabled: bool, pub sort: i32,
}

pub struct ExtraRoot { pub id: Option<String>, pub path: PathBuf }  // 用户手动添加的根目录

pub struct PluginPatch {               // plugins 表一行的部分更新；None 的字段不改；行不存在时插入，未指定的 enabled 为 0
    pub enabled: Option<bool>,
    pub approved_digest: Option<Option<String>>,
    pub approved_access: Option<Option<String>>, // 批准时的访问声明 JSON，与 approved_digest 一起写
    pub extra_roots: Option<Vec<ExtraRoot>>,
    pub usage_digest: Option<Option<String>>,    // Some(None) 写入 NULL
    pub dedup_digest: Option<Option<String>>,
}

pub struct Profile {                   // profiles 一行；id 0 表示新建
    pub id: i64, pub target: String, pub name: String,
    pub base_url: Option<String>, pub secret_ref: Option<String>,
    pub models: serde_json::Value, pub extra: serde_json::Value,
    pub multiplier_ppm: u32, pub sort: i32,
}
pub struct SwitchLogEntry {            // switch_log 一行
    pub target: String, pub profile_id: Option<i64>, pub ts: jiff::Timestamp,
    pub hash_before: String, pub hash_after: String,
    pub written_keys: Vec<String>,     // 本次写入的受管理键，下次切换时清除
}

pub type Pricer = Arc<dyn Fn(&UsageRecord) -> Priced + Send + Sync>;

pub enum WriteRequest {                // 写线程的输入，覆盖全部写库操作；各任务只实现所需变体的处理
    // 用量
    Usage { records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState },  // 同一事务
    UsageRanked { records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState }, // 首扫按稳定来源次序判定跨文件重复项
    RequestTiming { timings: Vec<RequestTiming>, file: FileState },        // 完整稳定的独立计时来源，事务替换与补录
    ImportFence(Sender<()>),           // 前序写请求全部提交后回执，随后才撤下导入提示
    ResetFile { plugin_id: String, stream_id: String, path: PathBuf },        // 删除该文件的请求、回减汇总、删除文件状态（I06）
    RebuildRollup,                                                           // 系统时区变化后重建日汇总（K04）
    DropIndexes,                                                             // 兼容旧请求；导入期间不删除界面索引（K04、I06、I08）
    EnsureIndexes,                                                           // 确认索引存在；写线程启动时同样执行；两者都不发变更信号，失败经 `join()` 返回
    // 插件
    PluginState { id: String, patch: PluginPatch },                           // E05、I06、U08
    // 计价
    SetPricer(Pricer),
    Reprice { groups: Vec<(Option<String>, String)>,                          // （provider, model）
              digests: Option<BTreeMap<String, String>> },                    // 最后一批携带，同一事务写入 pricing_state（R06）
    RepriceScoped { plan: Option<RepricePlan>, groups: Vec<RepriceGroup>,     // 按插件、provider、原始模型；多批计划首批带目标与范围
                    legacy_before: Vec<(RepriceGroup, PriceFrom)>,
                    digests: Option<BTreeMap<String, String>> },              // 各批进度、账目、日汇总同事务；末批保存完整摘要并清进度
    Purge { before: jiff::civil::Date },                                     // K09
    // 额度
    PassiveQuota { plugin_id: String, reports: Vec<(Vec<QuotaWindow>, jiff::Timestamp)> },  // 写入该插件的自动账户；不存在时 app 先发 AccountSave（label 为插件名）
    QuotaResult { account_id: i64, result: Result<QuotaReport, (QuotaErrorKind, String)> },
    AccountSave(Account),                                                    // 新建或更新（Q01、U12）
    AccountDelete { id: i64 },
    AlertSet { account_id: i64, item: String, threshold: String, period: i64 },  // Q06；threshold 为设置中阈值的原文
    AlertClear { account_id: i64, item: String, threshold: String, period: i64 },  // 按主键删除一条
    PruneSnapshots { before: jiff::Timestamp },                              // Q05，每日一次
    // 配置切换
    ProfileSave(Profile),
    ProfileDelete { id: i64 },
    SwitchLog(SwitchLogEntry),
}
```

十进制值一律用 `Decimal`；金额用 `Money`。上述类型（含额度与配置切换才用到的）都在 K02 中定义，后续任务不新增或修改变体与字段；需要时停下报告。

独立计时记录 `RequestTiming` 仅含 `plugin_id: String`、`dedup: [u8; 32]`、`duration_ms: u64`（1 至 `i64::MAX`）、`first_token_ms: Option<u64>`（0 至总耗时）。写入按 [data-model.md](data-model.md) §2 的独立来源表与补录位掩码裁决，保持所有非计时用量与计费字段不变。

### 2.2 任务

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| K01 | workspace 骨架 | 按 [architecture.md](architecture.md) §4 建 workspace 与各 crate 空壳（根 `Cargo.toml` 写 `[workspace.package] version`，各成员 `version.workspace = true`；app 的包名 `app`，bin 为 `pikatok` 与 `pikatok-report`；提交 `Cargo.lock`）、`plugins/` 目录、app 的 `platform/` 模块（Windows、Linux 各一个文件）；Linux 打包素材 `crates/app/assets/linux/pikatok.desktop` 与 `pikatok.png`（图标先用简单占位图，U01 替换）；app 能启动并退出；统一 lint 配置（`clippy::pedantic` 中选定的子集写在根 `Cargo.toml`）；§9.1 发布构建配置与 Windows 清单（DPI 感知） | `cargo fmt --all --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --locked --workspace` 通过；推送后 CI 四个目标全部通过 | ✔ 完成 |
| K02 | 领域类型 | §2.1 全部类型；计档量方法（按 `basis`）；`PricingStatus`、`ServiceTier` 与存储值互转；`Decimal` 解析与运算；去重键计算（[plugin-spec.md](plugin-spec.md) §4.5） | 单测：互转、计档量、十进制精度、去重键区分 `["ab","c"]` 与 `["a","bc"]`、`1` 与 `"1"` | ✔ 完成 |
| K03 | 数据库连接与迁移 | [data-model.md](data-model.md) §1 的迁移机制与基础表（含 `app_state`）；写连接与只读连接；迁移前以 `VACUUM INTO` 备份 | 单测：空库迁移、重复打开、高版本拒绝 | ✔ 完成 |
| K04 | 请求写入与日汇总 | 批量写入请求，并在同一事务维护 `daily_rollup` 与文件读取状态；写入时调用计价函数计价；去重：`ignore` 丢弃，`replace` 替换，`max` 逐字段取大合并，替换与合并后的记录重新计价（[pricing.md](pricing.md) §9）；按（provider, model）组合重算；按文件删除请求（插件重读）；按日期重建汇总；项目归属（`cwd` → `projects`）；批量导入模式（[data-model.md](data-model.md) §2：导入中保留索引，打开库时补齐索引）；单批写入吞吐 100 万条 ≤ 30 s（release、含二级索引已删的批量模式） | 单测：重复不重复计数；替换与合并后汇总一致；跨档合并（两行计档量各自 ≤ 200000、合并后 238412）按高档计价；重算后汇总一致；文件状态与记录同事务 | ✔ 完成 |
| K05 | 写线程与变更信号 | 写线程持有唯一写连接与计价函数（由 app 注入，`SetPricer` 更换）；`WriteRequest` 通道、批处理、变更信号（插件、受影响日期；`SetPricer` 已生效；信号类型由 K05 在 store crate 定义并公开，不增加 `WriteRequest` 变体）；全部发送端关闭后写线程处理完已入队请求再退出，另提供等待退出的句柄；写线程启动时比对 `app_state.rollup_tz` 与当前系统时区，不同（含未记录）则先执行 `RebuildRollup` | 单测：提交顺序、信号内容、更换计价函数后新写入按新价、时区变化后重建汇总 | ✔ 完成 |
| K06 | 设置文件与数据目录 | `settings.toml` 读取、写回（保留未知键）、解析失败处理（[data-model.md](data-model.md) §3）；数据目录解析（[architecture.md](architecture.md) §5）；程序日志写入 `logs/`，按系统本地日期轮转，保留天数与大小上限见 [data-model.md](data-model.md) §3，不含令牌、密钥与请求内容；解析数据目录所需的环境变量缺失（Windows 无 `APPDATA`；Linux 同时无 `XDG_DATA_HOME` 与 `HOME`）时返回错误，不猜测路径 | 单测 | ✔ 完成 |
| K07 | 界面查询 | 范围尺日序列、概览读数与分布（客户端、模型、项目）、高档位统计（档位序号 ≥ 1）、账本键集分页与筛选、会话分组、未计价计数；电量面板读数：今日按小时费用、今日与前 7 个完整日日均的比较；插件设置页的各数据流请求数 | C07 填充的百万条数据下每个查询 ≤ 100 ms（发布构建） | ✔ 完成 |
| K08 | 单实例 | [architecture.md](architecture.md) §6.2，Windows 与 Linux 两种实现 | 手动：Windows 上二次启动唤起已运行实例；Linux 实现单测（套接字收发） | ✔ 完成 |
| K09 | 数据清理 | 按日期删除请求并重建受影响汇总；写入 `app_state.purge_before`，此后入库的早于该日期的记录丢弃（[data-model.md](data-model.md) §2） | 单测：清理后整体重读 `json` 文件不恢复已清理记录 | ✔ 完成 |
| K10 | 开发工具 `pikatok-report` | app crate 的第二个 bin（控制台，不进发行包）：一次性导入并按日、插件、模型、档位、计价状态输出汇总（可指定范围与数据目录）；`plugin check`、`plugin test`、`plugin run --usage` 子命令（[plugin-spec.md](plugin-spec.md) §9.4）；`plugin run --quota` 由 Q07 补上 | 手动：对本机日志输出合理结果；对示例插件运行三个子命令 | ✔ 完成 |
| K11 | 插件内嵌价格表 | 清单的 `prices_json` 复用 [pricing.md](pricing.md) §8 的 JSON 格式，按请求的插件选择价格表。价格同步和报表采用相同的匹配顺序，嵌入价变化后重算相关历史请求 | 单测：同名模型按插件隔离，全局匹配与非适用档位。实测：`plugin run --usage` 对日志匹配价格并输出金额 | ✔ 完成 |
| K12 | 会话标题字段 | [plugin-spec.md](plugin-spec.md) §5 `session_title`：model `UsageRecord`、plugin `Emit` 与校验、`plugins/plugin.schema.json`、ingest 映射（空串视为未提供，超过 200 字符截取）、store 迁移 6（`usage_events.session_title`）与写入读回、会话维度分组查询带出组内时间最新且非空的标题；新增可选字段属向后兼容扩展，不改 `api_version` | 单测：映射（空串、超长、缺失）、迁移 6、写入读回、会话分组取最新非空标题；`cargo test -p model -p plugin -p ingest -p store` | ✔ 完成 |
| K13 | 推理强度与会话标识 | 标准记录可选 `effort`（api_version 仍为 1），迁移 8；按客户端记录或会话目录归组，按用量摘要重读保留去重键和金额 | 虚构样本覆盖有无强度、优先级、压缩与会话目录；迁移、重读与汇总对照 | ✔ 完成 |
| K14 | 会话读取器 | 从已计量请求找到已授权本机文件，优先主文件；后台批次、取消与代际隔离、变更失效、按位置取全文、文件增长及无映射回退；正文不入库 | 1/20/150 MiB 虚构负载、根目录隔离和重读；生产 Reader 集成 | 进行中 |
| K15 | 耗时与首字时间存储 | [data-model.md](data-model.md)：model 两个可选字段与速率函数，迁移 10，明细写入读回，`daily_rollup` 与 `session_hours` 的合计列 | `cargo test -p model -p store`：升级、更新、删除、重建后合计与明细一致 | ✔ 完成 |
| K16 | 会话信息存储与查询 | [data-model.md](data-model.md) §2；按插件与会话保存命名元数据，分组一次取得，不逐条查库 | 迁移、重复写、跨文件先后、同标识插件隔离；百万条请求首屏分组及命名查询 ≤ 100 ms（不含界面绘制） | ✔ 完成 |
| K17 | 小时用量序列 | 依 `usage_events_ts` 索引一次范围查询 `usage_events`，按整数 `(ts - 起点) / 3600000` 分桶；滚动范围的锚点分钟并入第 24 桶。字段与日序列一致，可按插件过滤；沿用整数计价，不新增表、迁移或汇总 | 各小时可加总字段等于同范围总量；比例由分子分母求得。验证边界、插件筛选与百万条请求下的查询耗时和计划 | ✔ 完成 |
| K18 | 概览列可见性与插件用量标记 | 列表后台按当前范围和单一插件取概览总量，不受状态筛选影响；和列表结果一次应用。插件列表后台从 `daily_rollup` 取有用量的不同插件，首次加载及用量更新时刷新 | 单插件低于、等于及超过 5%，全零、全部客户端；插件历史用量与安装状态无关 | ✔ 完成 |
| K19 | 会话短名与迁移 12 | [data-model.md](data-model.md) §1、§2；首条提示词折叠空白，以 60 个 Unicode 标量为界，超长另加省略号；升级只登记独立的回填待办。按文件回填，启动先处理已排队的暂停命令，文件之间处理已排队的命令；暂停时不开始下一个文件，恢复后续作，不改变正常扫描的顺序或结果 | 核对 60 字边界、迁移登记；跳过坏记录与末尾半行，读到末尾且文件身份一致即消费待办，候选按前缀和长度决定补长与否；失败后同大小、同修改时间零读取，文件变化才重试；待办为空时不打开数据库，插件重载后重新读取待办；核对暂停与恢复，以及用量行、费用、请求数、日汇总、来源游标和插件摘要逐项不变。零读取用读取次数或等价指标断言，不以耗时判断 | ✔ 完成 |
| K20 | 按账户保存额度组选择 | [data-model.md](data-model.md) §2；迁移 14 的新表及复合主键、级联；沿用账户排序列 | v13 升级不动旧快照和账本；双账户互不影响，关闭并重开可恢复 | 进行中 |
| K21 | 模型小时汇总与范围查询 | [data-model.md](data-model.md) §2：迁移 16 回填并由明细触发器维护，完整小时查汇总，边缘和其他下钻条件查明细 | 合成库对照、查询计划及 13 万条 release 中位数 ≤50 ms；测量元数据读取后决定是否缓存 | ✔ 完成 |
| K22 | 数据目录不用标志文件 | [architecture.md](architecture.md) §5：缺省为程序旁 `data/`，仅该处无库而系统目录有库时沿用系统目录；打包与产物核对去掉 `portable.flag`；D236 | 单测：两处各自有无数据库的四种组合、无环境变量 | ✔ 完成 |
| K23 | 预写日志收缩 | [data-model.md](data-model.md) §1：大小上限、打开时与写线程空闲时收缩，不等待读取方 | 单测：大事务后空闲收缩到上限内；读取方占用时不阻塞写入，释放后收缩；打开遗留大日志的库后收缩 | ✔ 完成 |
| K24 | 独立请求计时存储 | [data-model.md](data-model.md) §1、§2；迁移 17、完整来源快照与计时补录，保持计费不变 | 先后到达、缺值、来源冲突与撤销、原生优先、失败保留、汇总一致及非计时数据逐项不变 | 进行中 |
| K25 | 会话汇总来源 | [ui.md](ui.md) §4.3；批量传递已查询的会话插件身份，区别于模型按 token 聚合的来源 | 各会话来源独立，筛选不重复查询 | 进行中 |
| K26 | 日志保留天数与大小上限 | [data-model.md](data-model.md) §3 `log_days`、`log_max_mb`；启动、设置改变、跨日与超出上限时清理 | 单测：各选项读写与无效值、按天数清理、按大小从最早删除、只剩当天时按行截断、改设置立即生效、不碰其他文件 | 进行中 |
| K27 | 首字时间汇总与迁移备份 | [data-model.md](data-model.md) §1–§2：迁移 18 为日与两种小时汇总增加首字合计、计数；迁移备份只保留最近 1 份 | 历史回填、增删改、补录和重建一致；平均排除缺失值，推算仅标记实际参与的来源 | 进行中 |

## 3. 插件框架（plugin crate）

接口：

```rust
pub struct PluginSet { /* 已加载的插件，含来源（内置 / 用户）与错误 */ }

impl PluginSet {
    pub fn load(builtin: &[(&str, &str)], user_dir: Option<&Path>) -> PluginSet;
    pub fn get(&self, id: &str) -> Option<&Plugin>;
    pub fn errors(&self) -> &[LoadError];          // 文件、行、原因
}

impl Plugin {
    pub fn manifest(&self) -> &Manifest;
    pub fn access(&self) -> AccessDeclaration;     // 路径与主机清单
    pub fn access_digest(&self) -> String;
    pub fn usage_digest(&self) -> String;          // 用量摘要（排除独立计时流及其专属根）
    pub fn dedup_digest(&self) -> String;          // 决定去重键取值的部分的摘要（data-model.md §2 plugins 表）
    pub fn reread_needed(&self, usage_digest: Option<&str>, dedup_digest: Option<&str>) -> Option<bool>;
                                                   // 入参为 plugins 表旧值；None 不需重读，Some(drop_vanished)
    pub fn resolve_roots(&self, env: &Env, extra: &[ExtraRoot]) -> Vec<Root>;
}

pub fn eval(expr: &Expr, scope: &Scope) -> Result<Value, EvalError>;
pub fn first_token_estimated(plugins: &[LoadedPlugin], plugin_id: &str) -> bool; // 只查询已校验清单的展示标记
```

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| E01 | 清单类型与解析 | [plugin-spec.md](plugin-spec.md) §3、§4、§6、§7 全部结构的类型；未知字段报错并给出行号 | 单测：示例插件（§10）全部可解析；未知字段报错 | ✔ 完成 |
| E02 | 清单校验 | `api_version` 与 `min_app`、`id` 格式与唯一、`badge` 格式、根目录候选互斥规则、glob 与正则可编译、SQL 为单条只读 `SELECT` 且含 `:cursor`、条件写法（含 `any`、`not`、数值比较）、`delta` 不在 `each` 内、凭据指针非空且任一段不含 `refresh`、`hosts` 格式（有 `url` 输入时允许为空）、静态 `url` 模板为 `https://`、模板引用存在、`url` 输入只在 URL 开头、`url` 与 `body` 不引用可选输入、写 `quota` 的规则有 `quota_time`、`emit` 必填字段齐全 | 单测：每条校验规则一个失败用例 | ✔ 完成 |
| E03 | 路径模板与根目录解析 | 模板变量（§3.2 表，含 `{env:NAME}`）、`env`、`json_file`、`file`、`exclusive` 分组、用户添加的根目录（带 `id`）；尚不存在的候选给出其最近一层已存在的上级目录供监听；`root_file` 按根目录解析顺序查找，跳过凭据来源 `exclude_roots` 指定的组，不改变其余根的先后；符号链接解析后仍须位于根目录内 | 单测：三平台变量表、`{env:NAME}` 未设置、独占规则、`json_file` 缺失、上级目录计算 | ✔ 完成 |
| E04 | 值表达式求值 | [plugin-spec.md](plugin-spec.md) §8 全部表达式与附加键、类型规则；§4.3 条件（含 `any`、`not`、数值比较）；`delta` 按位置保存基准、同一记录同一位置只求值一次；`each`/`item`/`key` 作用域 | 单测：每种表达式含缺失、`null`、类型不符、负数、除零；同一累计字段在 `sub` 内与另一字段中各用一次 `delta` 时两处结果都正确 | ✔ 完成 |
| E05 | 插件加载与授权 | 内置目录与用户目录加载、同 id 覆盖、启停状态（`plugins` 表）、访问声明与摘要、批准状态判断；`api_version` 不同或 `min_app` 高于本体时不启用；`usage_digest`、`dedup_digest` 与 `reread_needed`（表中旧值为空视为不同；`dedup_digest` 不同时删除已消失文件的记录）；读 `plugins` 表、调用比对、经 `WriteRequest::PluginState` 写入由 app 完成（I06 接入），plugin crate 不访问数据库；启动时在用量线程开始扫描之前完成比对，运行中重新加载插件时再次比对；单个插件失败不影响其他 | 单测：覆盖、失败隔离、访问声明变化需重新批准、用量部分变化列为重读、去重键变化附带删除标记 | ✔ 完成 |
| E06 | 清单结构描述 | 由清单类型生成 `plugins/plugin.schema.json`；测试比对仓库中的文件，不一致时失败并提示重新生成的命令 | 测试通过 | ✔ 完成 |
| E07 | 语言插件 | [plugin-spec.md](plugin-spec.md) §13：`kind = "language"` 与 `[language]` 的类型、校验、`plugin.schema.json`；加载结果提供语言代码与词条 | 单测：合法清单、每条校验规则一个失败用例；schema 比对 | ✔ 完成 |
| E08 | 用户级环境变量 | [plugin-spec.md](plugin-spec.md) §3.5：清单类型、校验、仅内置插件、`plugin.schema.json`；app 在启动、重新加载、启用时设置，手动关闭时清除（仅 Windows）；`qoder-cn` 声明 `QODERCN_EXPOSE_TOKEN_USAGE` | 单测：校验规则、用户插件被拒、何时设置与清除（读写用替身，不改本机环境）；手动：Windows 上开关 `qoder-cn` 核对变量 | ✔ 完成 |
| E09 | 特别提示与关闭询问 | [plugin-spec.md](plugin-spec.md) §3.1 `notice`、§3.5 `clear_prompt`：清单类型、校验（非空）、`plugins/plugin.schema.json`、语言插件词条（`lang-en`）；`qoder-cn` 改名为“Qoder-CN CLI”并写入 `notice` 与 `clear_prompt`（文案见 [sources.md](sources.md) §2.11）；[sources.md](sources.md) 同步 | 单测：校验规则与 schema 一致性；`cargo test -p plugin`、`cargo test -p app --test builtin_plugin_samples` | 未开始 |
| E11 | 按需会话投影 | [plugin-spec.md](plugin-spec.md) §4.7 复用 stream、表达式与数组展开，六种消息类别；SQLite 只读绑定，分文件来源纳入授权 | 十五个内置插件虚构样本、混合流与根目录边界；schema 同步 | 进行中 |
| E12 | 耗时字段与时间差表达式 | [plugin-spec.md](plugin-spec.md) §5、§8、§11：`emit.duration_ms`、`emit.first_token_ms`、`elapsed`，schema 同步，去重摘要排除 | `cargo test -p plugin -p ingest` | ✔ 完成 |
| E13 | 内置插件的耗时取值 | 9 个用量插件按 [sources.md](sources.md) §2.0 声明 `duration_ms` 与 `first_token_ms`，样本与期望结果同步 | 内置插件样本；新旧清单去重摘要一致 | ✔ 完成 |
| E14 | 规则输出会话信息 | [plugin-spec.md](plugin-spec.md) §4.3、§5.2、§11；与用量独立的声明、Schema 和摘要规则 | 仅会话与混合输出、旧清单兼容、去重摘要不变 | ✔ 完成 |
| E15 | 可选声明：报价与额度组 | [plugin-spec.md](plugin-spec.md) §6.1.1、§8、§10.4；扩展声明、校验、Schema、受影响内置样本；API 仍为 1 | 成对验证受限和未声明的来源、原始值精确等于 1 的条件取值 | 进行中 |
| E16 | 按客户端配置定位日志 | 根候选读取 JSON/TOML、展开用户主目录、按声明基准处理相对值；Windows 读取已保存变量，每次扫描刷新根与监听 | 合成数据验证改目录后发现与监听新文件、保留根外历史，旧清单摘要不变 | ✔ 完成 |
| E17 | 仅额度插件免启停 | [plugin-spec.md](plugin-spec.md) §2：只按 quota 与 stream 能力分类，保留原启停值，授权摘要仍是用户插件可用的条件 | 注册状态矩阵、账户查询计划及未授权不发请求 | ✔ 完成 |
| E18 | 内部名称映射 | [plugin-spec.md](plugin-spec.md) §10.6 `[[pricing.model_map]]` 的类型、校验、结构描述；`qoder-cn`、`box-agent`、`raccoon-work` 的内嵌价格改为映射，去掉 WorkBuddy、CodeBuddy 对 `model` 的改写；D233 | 单测：校验失败用例、按时刻换指、捕获组；内置插件样本 | ✔ 完成 |
| E19 | 独立请求计时清单 | [plugin-spec.md](plugin-spec.md) §4.1–§4.3、§5.3、§11；缺省普通根与显式计时专属根、SQLite/未压缩 JSONL 格式及输出校验、摘要与 schema | 旧清单兼容、普通/计时隔离、摘要不触发用量重读、授权与结构校验 | 进行中 |
| E20 | 内置插件独立计时覆盖 | [sources.md](sources.md) §2.0、§2.8；核对全部 17 个用量插件，AGY、MCode、OpenCode、Oh My Pi 新增独立计时流；其他四个未证实单请求时长者不填 | 虚构样本核对精确/唯一关联、计时缺失与冲突，原用量规则、去重摘要及非计时账本不变 | 进行中 |
| E21 | 无安装标志的新用量发现 | [plugin-spec.md](plugin-spec.md) §3.1.1、[data-model.md](data-model.md)；D261 | 已授权内置自动停用 agent，在声明根里有限探测新有效用量才启用；旧日志、无效格式、手动关闭、未授权和卸载残留不触发；探测不导入用量，正常扫描与检测保持原行为；完整负命中的签名缓存有界、到期及变更失效，失败和部分结果不缓存 | 进行中 |
| E22 | 补三个插件的首字时间与推算标记 | [plugin-spec.md](plugin-spec.md) §3.1、§5、§11；[sources.md](sources.md) §2.0 | Kimi Code 独立计时、DeepSeek Harness 首块、Claude Code 推算；无效计时不影响用量，保留已消失来源的历史与费用 | 进行中 |

## 4. 用量引擎（ingest crate）

接口：

```rust
pub struct UsageEngine { /* 持有 PluginSet 的用量部分与文件状态 */ }

impl UsageEngine {
    pub fn scan_all(&mut self, sink: &mut dyn UsageSink) -> Result<ScanReport, IngestError>;
    pub fn on_fs_events(&mut self, paths: &[PathBuf], sink: &mut dyn UsageSink) -> Result<(), IngestError>;
    pub fn reread_plugin(&mut self, plugin_id: &str, drop_vanished: bool, sink: &mut dyn UsageSink) -> Result<(), IngestError>;
}

pub trait UsageSink {                  // app 实现，各方法转为 WriteRequest 依次送入写线程
    // 一批记录与读到该处的文件状态，在同一事务提交
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState);
    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path);   // → ResetFile
    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str);  // → PluginState
    // 一个提交批次内的被动额度按读取顺序一次交出，在同一事务落库；批内没有额度时不调用
    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, jiff::Timestamp)>);
}
```

启动时用量线程先对 E05 列出的插件执行 `reread_plugin`，再执行 `scan_all`；运行中重新加载插件后同样处理。额度功能加入前 app 丢弃 `passive_quota`；额度表迁移把全部插件的 `usage_digest` 置空（[data-model.md](data-model.md) §1 的迁移机制内完成），启动比对时按 I06 重读一次以补齐被动额度。

### 4.1 内部接口（I00–I06 共用）

用量引擎内部按“发现 → 读取 → 规则执行 → 汇总提交”分层；读取器只产出原始项，不求值；规则执行只求值，不做 IO；批次提交与文件状态由 I06 的引擎负责。类型放在 `crates/ingest/src/types.rs`（I00），各层只依赖它们：

```rust
pub struct FileStamp { pub file_key: String, pub size: u64, pub mtime: jiff::Timestamp, pub offset: u64 }  // 上次处理后的文件状态（取自 files 表）

pub struct Item<'a> {                    // 读取器交给规则执行的一项
    pub value: &'a serde_json::Value,    // jsonl 一行、json 的一条记录、sqlite 的一行（列名为键）
    pub raw: Option<&'a [u8]>,           // jsonl 的原始行字节（不含换行），其余为 None
    pub end_offset: u64,                 // 处理完本项后的字节偏移，仅未压缩 jsonl 有意义，其余为 0
    pub cursor: Option<&'a serde_json::Value>, // sqlite 本行的游标列值，其余为 None
}

pub enum ReadStatus { Done, Locked, Inapplicable(String) }   // Locked：sqlite 被锁，等下次变化；Inapplicable：查询失败

pub struct ReadResult {
    pub status: ReadStatus,
    pub reset: bool,                     // 本次从头读取（新文件、截断、被替换、整体重读）：调用方须清空该文件的上下文与 delta 基准、bad_records 重新计数
    pub size: u64, pub mtime: jiff::Timestamp,   // 读取开始时观察到的大小与修改时间
    pub offset: u64,                     // 读完后的字节偏移（jsonl）
    pub cursor: Option<serde_json::Value>,       // 读完后的游标（sqlite）
    pub bad_lines: u64,                  // 读取层的失败数：超长行、非法 JSON
    pub last_error: Option<String>,      // 不含记录原文
}

pub enum IngestError { /* thiserror：Io、Zstd、Sqlite、Visit(Box<dyn Error + Send + Sync>) 等，由 I00 定义 */ }

pub fn read_decompressed(path: &Path, compressed: bool) -> Result<Vec<u8>, IngestError>;   // I00：zstd 多帧、末帧不完整时忽略该帧；整体读入内存
```

读取器（I02–I04）签名：

```rust
// I02
pub fn read_jsonl(path: &Path, compressed: bool, prev: Option<&FileStamp>, file_key: &str,
                  accept: &dyn Fn(&[u8]) -> bool,                       // 预过滤：返回 false 的行不解析、不访问
                  visit: &mut dyn FnMut(Item<'_>) -> Result<(), IngestError>) -> Result<ReadResult, IngestError>;
// I03
pub fn load_json_document(path: &Path, compressed: bool) -> Result<serde_json::Value, IngestError>;
pub fn select_records<'a>(doc: &'a serde_json::Value, pointer: &str) -> Result<Vec<&'a serde_json::Value>, IngestError>;  // "" 时整个文档为一条
// I04
pub fn read_sqlite(path: &Path, query: &str, cursor_column: &str, json_columns: &[String],
                   prev_cursor: Option<&serde_json::Value>,             // None 时 :cursor 绑定 0
                   visit: &mut dyn FnMut(Item<'_>) -> Result<(), IngestError>) -> Result<ReadResult, IngestError>;
```

`read_jsonl` 的续读判定：无 `prev`、`file_key` 与 `prev` 不同、或当前大小小于 `prev.offset` 时 `reset = true` 并从 0 读；否则从 `prev.offset` 读；压缩文件每次整体读（`reset = true`）。只处理以换行结尾的完整行，未完成的行留待下次（`offset` 停在其行首）。`visit` 返回错误即中止并原样返回该错误。

规则执行（I05）签名：

```rust
pub struct FileContext { pub vars: BTreeMap<String, serde_json::Value>, pub delta: plugin::DeltaState }
impl FileContext {
    pub fn from_state(map: &serde_json::Map<String, serde_json::Value>) -> Result<Self, IngestError>;   // 读 FileState.context：键 "vars" 与 "delta"
    pub fn to_state(&self) -> serde_json::Map<String, serde_json::Value>;                             // 写回同一布局
}
pub struct Output { pub records: Vec<(model::UsageRecord, model::DuplicatePolicy)>,
                    pub quota: Vec<(Vec<model::QuotaWindow>, jiff::Timestamp)>,
                    pub bad_records: u64, pub last_error: Option<String> }
pub struct StreamRunner { /* 持有插件 id、Stream 清单与预过滤字面量 */ }
impl StreamRunner {
    pub fn new(plugin_id: &str, stream: &plugin::Stream) -> Result<Self, IngestError>;
    pub fn prefilter(&self) -> Option<Prefilter>;                       // 无法预过滤（某规则无字符串等值条件）时为 None
    pub fn document_context(&self, doc: &serde_json::Value, ctx: &mut FileContext, file: plugin::FileInfo<'_>) -> Result<(), IngestError>;  // json 数据流的 document_context
    pub fn process(&self, item: &Item<'_>, file: plugin::FileInfo<'_>, ctx: &mut FileContext, out: &mut Output);   // 单项失败只增加 out.bad_records
}
impl Prefilter { pub fn accepts(&self, raw: &[u8]) -> bool; }
```

发现（I01）签名：

```rust
pub struct DiscoveredFile { pub plugin_id: String, pub stream_id: String, pub path: PathBuf, pub relative: PathBuf, pub size: u64, pub mtime: jiff::Timestamp }
pub struct Discovery { /* 持有已启用插件的数据流匹配器与解析后的根目录 */ }
impl Discovery {
    pub fn new(plugins: &[plugin::LoadedPlugin], env: &plugin::Environment, user_roots: &HashMap<String, Vec<plugin::UserRoot>>) -> Result<Self, IngestError>;
    pub fn list_files(&self) -> Result<Vec<DiscoveredFile>, IngestError>;                  // 全量枚举
    pub fn match_path(&self, path: &Path) -> Vec<(String /*plugin_id*/, String /*stream_id*/, PathBuf /*relative*/)>;   // 事件路径匹配
}
pub struct Watcher { /* notify 监听 + 500 ms 去抖；输出路径批次 */ }
impl Watcher { pub fn start(discovery: &Discovery, tx: crossbeam_channel::Sender<Vec<PathBuf>>) -> Result<Self, IngestError>;
               pub fn pause(&self); pub fn resume(&self); pub fn limited_roots(&self) -> Vec<PathBuf>; }   // limited_roots：监听数达到上限的根目录
```

文件标识（`file_key`）由 app 的 `platform/` 提供（architecture.md §2.1），引擎通过注入的函数 `fn(&Path) -> io::Result<String>` 取得，ingest 不含平台分支。非 SQLite 文件的大小与修改时间（毫秒）都与上次处理时相同即视为未变化并跳过，不取文件标识；大小或修改时间变化时才取标识，标识变化从头重读，未变续读。同大小、同修改时间的文件替换不被发现。SQLite 来源在同一进程内保存快照：主库的大小、修改时间与前 100 字节头，以及 `-wal` 的长度、修改时间与前 32 字节头（含检查点序号与盐值，WAL 重置后必变）；快照与上次相同即跳过查询，`-wal` 不存在是合法状态；存在 `-journal`、`-wal` 不足 32 字节或读取失败时照常查询，读取失败或未读完时不记录快照，下一次必定重新查询。引擎（I06）按“`read_*` → `StreamRunner::process` → 每 1000 项或读完一个文件时 `UsageSink::batch`（`FileState.offset` 取最近一项的 `end_offset`，读完则取 `ReadResult.offset`；`context` 取 `FileContext::to_state()`）”组织；`reset = true` 时先以空 `FileContext` 开始。

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| I00 | 公共类型与解压 | §4.1 的 `types.rs`（`FileStamp`、`Item`、`ReadStatus`、`ReadResult`、`IngestError`）与 `read_decompressed`（zstd 多帧；末帧不完整时忽略该帧） | 单测：多帧、末帧不完整、未压缩直读 | ✔ 完成 |
| I01 | 文件发现与监听 | 按根目录与 `globs`/`exclude`/`roots` 匹配；`notify` 监听根目录、500 ms 去抖；SQLite 同时监听 `-wal`；非递归监听尚不存在的候选路径最近一层已存在的上级目录，出现后重新解析；启动时对比大小与修改时间补读离线期间的变化；监听安装或撤销失败仅报告插件标识、操作及错误分类，不输出路径或底层错误文本；普通安装失败项在之后的扫描中补装，不重装成功项，不新增定时器；Linux 监听数达到上限时仍按“监听受限”降级；暂停采集（停止处理事件，恢复时按启动流程补读） | 单测：匹配规则；手动：写入后 2 s 内产出、客户端目录后建立后被发现 | ✔ 完成 |
| I02 | `jsonl` 读取 | 字节偏移续读、只处理完整行、截断与替换从头重读、16 MiB 行上限；zstd（含多帧、末帧不完整）整体重读 | 单测：追加、半行、截断、替换、压缩 | ✔ 完成 |
| I03 | `json` 读取 | `records` 指针、`document_context`、变化即整体重读 | 单测 | ✔ 完成 |
| I04 | `sqlite` 读取 | 只读打开、`:cursor` 绑定（`>=`）与推进、`json_columns`、锁定时等待下次变化、查询失败的数据流记为“不适用” | 单测：游标推进、锁定、表不存在 | ✔ 完成 |
| I05 | 规则执行 | `when`/`set`/`each`（含 `where`）/`emit`/`quota` 按 [plugin-spec.md](plugin-spec.md) §4.3 顺序执行；上下文随文件状态保存与恢复，值类型与 1 KiB 上限；被动额度的 `quota_time` 与 `optional` 窗口；字面量预过滤；记录校验失败计数与原因 | 单测：多规则命中、上下文跨续读恢复、`each` 展开与单元素失败、被动额度部分窗口缺失、预过滤不改变结果 | ✔ 完成 |
| I06 | 首次导入与重读 | 全量扫描、按文件分批提交、进度信号；首次导入保留二级索引，按完整文件/批次提交；恢复以已提交进度为准（[data-model.md](data-model.md) §2）；app 侧接入：启动时读 `plugins` 表并按 E05 比对，内置插件首次出现时以 `enabled: Some(true)` 写入行；导入期间的新写入照常处理；`reread_plugin` 先在同一快照取得文件清单及其根目录，再分两阶段执行：① 对 `files` 表中该插件的每一行，按发现文件时使用的真实路径身份判断归属：文件根比较同一目标，目录根比较规范化后的从属关系，链接越界不算根内。文件仍在该轮根内，或按已消失处理且 `drop_vanished` 为真时，以数据库中的原始路径键发出 `reset_file`（已消失且不删除的保留其历史记录），并丢弃内存中该插件的全部文件状态；② 全部清除发出后，按该轮快照中的文件清单从头读取。全部完成后 `reread_done`；中途退出时摘要未更新，下次启动整体重来 | C07 生成的 1 GB 合成日志 ≤ 20 s（[requirements.md](requirements.md) §4）；单测：重读后无重复计数；重读不沿用旧偏移；同一记录出现在两个文件且 `on_duplicate = "max"` 时，改规则后的重读结果不与旧值合并；数据流删除后其旧文件不再读取；去重键变化后已消失文件的旧记录被删除 | ✔ 完成 |
| I07 | 内置插件样本测试 | 遍历 `plugins/*` 运行用量样本（含分步增量用例），比对原始输出与按去重策略合并后的最终记录（[plugin-spec.md](plugin-spec.md) §9.1） | 测试通过 | ✔ 完成 |
| I08 | 首次与增量扫描 | 限量并发读取、字节预筛和目录剪枝，稳定合并到单写线程；保留索引并向概览发送节流进度 | 两次本机隔离扫描、串行逐条比对，以及会话分组/首批数据显示延迟 | 进行中 |
| I09 | 会话信息采集 | [plugin-spec.md](plugin-spec.md) §5.2；共用文件扫描、游标和事务；读时截断提示词 | 多格式、跨文件顺序、跳过注入、增量和旧库补名；已消失日志的历史不变 | ✔ 完成 |
| I10 | 独立请求计时扫描 | [plugin-spec.md](plugin-spec.md) §4.2、§5.3；SQLite 受限 Protobuf 辅助函数及 SQLite/未压缩 JSONL 稳定全快照，与用量先后无关 | 合成 SQLite/JSONL、非法 Protobuf、缺字段、锁/变更/半行、独立重读、同文件不同流及数据不泄漏 | 进行中 |

## 5. 计价（pricing crate）

接口：

```rust
impl PriceBook {
    pub fn load(builtin: &[&str], overrides: Option<&str>) -> Result<PriceBook, LoadError>;
    pub fn price(&self, r: &UsageRecord) -> Priced;
    pub fn explain(&self, r: &UsageRecord) -> Explanation;   // 算式各行，供账本抽屉
    pub fn match_model(&self, provider: Option<&str>, model: &str) -> Option<&str>;  // 价格模型 id
    pub fn entry_digests(&self) -> BTreeMap<String, String>; // 价格模型 id → 条目摘要（pricing.md §9）
}
```

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| R01 | 价格表解析与校验 | [pricing.md](pricing.md) §8.2、§8.3；十进制字符串精确转整数 | 单测：每条校验规则一个失败用例 | ✔ 完成 |
| R02 | 模型匹配 | `provider/model` 优先、精确优先、最长前缀、不区分大小写；冲突检测 | 单测 | ✔ 完成 |
| R03 | 档位选择与金额计算 | [pricing.md](pricing.md) §3–§5；含 `output_max` 的档位排序；生效期与服务层级选择；逐项取整 | 单测：本文件 §1.4 所列场景；[pricing.md](pricing.md) §4 输入 × 输出分档示例；§5.1 示例结果一致 | ✔ 完成 |
| R04 | 计价状态与算式 | [pricing.md](pricing.md) §6 全部状态；`explain` | 单测：每种状态一个用例 | ✔ 完成 |
| R05 | 内置价格表（Anthropic、OpenAI、Google 模型） | 对照官方价格页录入 Anthropic、OpenAI、Google 全部在售文本模型，含长上下文档位、缓存单价、服务层级；逐条写 `source_url` 与 `checked`；[pricing.md](pricing.md) §8.4 的核实点结论补入该文件 | 加载测试通过；逐条附来源链接交主会话核对 | ✔ 完成 |
| R06 | 覆盖文件与重算 | 读写 `pricing-overrides.json`；`pricing_state` 迁移；按 [pricing.md](pricing.md) §9 的顺序换价、找出需重算的组合并经写线程分批重算；启动时比对发现程序升级带来的变化 | 单测：覆盖替换整条模型、为未定价模型添加价格后其请求被计价、条目摘要不变的组合不重算；手动：改价后账本金额更新 | ✔ 完成 |
| R07 | 配置倍率 | [pricing.md](pricing.md) §7 | 单测 | ✔ 完成 |
| R08 | 价格来源获取 | 启动、按设置周期（默认 30 分钟，可选 5/10/30/60）及立即获取，每源独立并显示状态；发行价格文件仅供旧客户端 | 获取失败保留旧值、编辑中的价格不受影响 | 进行中 |
| R09 | 内置价格表（其余平台模型） | 按官方美元表录入；仅有人民币价时依据核对日汇率一次换算，并在录入备注留原价、汇率与日期 | 同 R05，能由原价和汇率复算 | 进行中 |
| R10 | 价格表 JSON 与展示名称 | 内置、覆盖、更新三种价格文件改为 [pricing.md](pricing.md) §8.2 的 JSON；模型加 `name`；界面按 §8.2「展示名称」显示 | `cargo test -p pricing`、`cargo test -p app`；转换前后全部模型的条目摘要一致 | 进行中 |
| R11 | 展示币种与实时汇率 | [ui.md](ui.md) §4.6 币种、[pricing.md](pricing.md) §5、[architecture.md](architecture.md) §6.2：从 `api.frankfurter.dev` 取以 USD 为基准的汇率（`GET /v2/rates?base=USD&quotes=…`，超时 10 s，响应上限 1 MiB），启动时与运行中每 6 小时一次，成功后写 `rates.json`，失败保留旧值；展示币种九种；全体金额（价格表币种与账户余额币种）折算为展示币种，一律不加 `≈`；取代手填的 `usd_cny` 与 `DEFAULT_USD_CNY_NANO`；出站主机列表加入该主机 | 单测：折算（整数运算、四舍六入五成双）、缓存读写与失败保留旧值、响应校验（模拟服务只绑回环地址）；手动：切换币种 | 未开始 |
| R13 | 内置价格表（混元、阶跃星辰） | 录入 hy3、hy4、hy4-preview、hy4-flash、step-5；限免名称按正式版计价（[price-notes.md](price-notes.md)） | `cargo test -p pricing` | ✔ 完成 |
| R14 | 声明式获取与价格归并 | [pricing.md](pricing.md) §8–§9；后台条件请求、结构检测、规范化缓存、来源匹配与生效组；单位与科学计数法精确换算 | 裁剪样本、来源故障、真实厂商对照；同价不重算，网关不抢裸名、不同边界不补价 | 进行中 |
| R15 | Qoder CN 内部标识定价 | `qoder-cn` 清单加 `prices_json`，录入 `dfmodel`、`mmodel_latest`、`qmodel_latest`、`qfmodel`（[sources.md](sources.md) §2.11）；D225 | `cargo test -p plugin`、`cargo test -p app --test pricing_sync`；历史未定价记录重算，其他插件的同名标识不受影响 | ✔ 完成 |
| R16 | 全局唯一价格与来源范围 | [pricing.md](pricing.md) §8.1：按归一名称去重，不绑厂商与插件；去掉来源的型号名单，收录腾讯、阿里等原厂与聚合来源条目；D232 | 单测：多来源去重与先后、限免零价不采用、新增型号自动可用；同价不重算 | ✔ 完成 |
| R17 | 模型模糊匹配 | [pricing.md](pricing.md) §8.2「模型匹配」六步、档位约束、推理强度后缀与估算标记；词表放数据文件；依赖 R16、E18；D233 | 单测：规范所列全部示例及不得命中的反例；全部内置条目两两不误配 | ✔ 完成 |
| R18 | 指定跟随价格 | [pricing.md](pricing.md) §8.2 `links` 的读写、校验、与用户价格互斥、重算；依赖 R17；D234 | 单测：跟随变价、取消、循环与缺失目标、互斥保存 | ✔ 完成 |
| R19 | 带厂商路径的模型匹配 | [pricing.md](pricing.md) §8.2；依赖 R17 | 唯一精确尾段先于折叠标点；私有映射不扩散、歧义不误配 | 进行中 |
| R20 | 用户价格默认与自定义匹配 | [pricing.md](pricing.md) §8.2；缺省与显式规则、下层动态继承、新增模型离散识别、同等命中顺序 | 五入口合并一致、显式规则与隐式 ID 冲突、同语义用户优先、规范目标并发校验、版本规格边界与重算 | 进行中 |

## 6. 额度引擎（quota crate）

接口：

```rust
pub struct QuotaEngine { /* 持有 PluginSet 的额度部分 */ }

impl QuotaEngine {
    pub fn new(plugins: &[LoadedPlugin], env: Environment) -> Self;
    pub fn with_commands(self, commands: Arc<dyn CommandRunner>) -> Self;
    pub fn fetch(&self, account: &Account, ctx: &FetchCtx) -> Result<QuotaReport, QuotaError>;
    /// 在额度线程上运行刷新计划，直到收到 `Stop` 或命令发送端关闭。
    pub fn run(&self, io: &RefreshIo<'_>, commands: &Receiver<QuotaCommand>, outcomes: &Sender<QuotaOutcome>);
}

// 系统实现 SystemCommand 只执行受支持的程序及固定参数；样本测试注入替身。
pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &plugin::QuotaCommand) -> Result<Vec<u8>, QuotaError>;
}

pub struct FetchCtx<'a> {
    pub http: &'a dyn HttpClient,          // 测试中替换为模拟实现
    pub secrets: &'a dyn SecretStore,      // 系统凭据管理器
    pub fs: &'a dyn CredentialReader,      // 凭据文件与钥匙串
    pub now: jiff::Timestamp,
}

/// 由 app 以系统凭据管理器实现；仅当条目不存在时返回 `Ok(None)`。
pub trait SecretStore {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError>;
}

pub struct RefreshIo<'a> {
    pub http: &'a dyn HttpClient,
    pub secrets: &'a dyn SecretStore,
    pub fs: &'a dyn CredentialReader,
    pub clock: &'a dyn Clock,
}

pub enum QuotaCommand {
    /// 替换全部账户与缺省间隔；仍在列表中的账户保留计时状态。启动及账户、缺省间隔变化后发送。
    Configure { accounts: Vec<ScheduledAccount>, default_refresh_secs: u64 },
    Refresh(i64),      // 单账户刷新
    RefreshAll,        // Ctrl+R
    PanelOpened,
    Stop,
}

pub struct ScheduledAccount { pub account: Account, pub fetched_at: Option<jiff::Timestamp> }  // fetched_at 取自 quota_state

/// 每次查询先发 `Started`，完成后发 `Finished`。账户可能在查询期间被删除。
pub enum QuotaOutcome {
    Started { account_id: i64 },
    Finished { account_id: i64, result: Result<QuotaReport, QuotaError> },
}
```

插件重新加载时停止 `run`、重建引擎后再启动。改了账户的密钥或输入后由 app 发 `Refresh`。

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| Q01 | 账户与密钥 | 额度表迁移（同一迁移事务内把全部插件的 `usage_digest` 置空，使日志重读一次以补读被动额度，见 §4）；账户写入经 `AccountSave`、`AccountDelete`；自动账户的生成与移除（凭据出现 / 消失、被动额度出现）；手动账户的输入保存，`secret` 输入写入系统凭据管理器（Windows 凭据管理器、Linux Secret Service；Linux 无密钥服务时按 [architecture.md](architecture.md) §7.1 报告） | 单测（凭据管理器部分在 Windows 上手动） | 进行中 |
| Q02 | 凭据读取 | `root_file`/`path`/钥匙串候选、平台限定、`json`/`text` 格式、`fields`（值须为字符串或数字；`text` 内容为 JSON 对象或数组时拒绝）、`expires_at`；每次重新读取、不缓存 | 单测：候选顺序、过期、字段缺失、字段取到对象 | ✔ 完成 |
| Q03 | 请求执行 | 模板（输入、凭据、前序响应引用）、`query` 与 `if_input`、`body` 序列化、代入编码与控制字符检查、可选输入省略、主机与端口规则、凭据只发往 `hosts`、HTTPS 与不降级的同主机重定向、超时与大小上限、日志脱敏（[plugin-spec.md](plugin-spec.md) §6.2、§6.4） | 单测（替换 `HttpClient`）：每条规则一个用例 | ✔ 完成 |
| Q04 | 错误分类与报告映射 | [plugin-spec.md](plugin-spec.md) §6.3 错误规则与缺省分类；§7 窗口与余额映射（`each`/`where`/`optional`、比例计算、单位与币种、`id` 重复） | 单测 | ✔ 完成 |
| Q05 | 刷新计划与快照 | 刷新间隔取账户设置，未设置时依次取设置 `quota_refresh_secs`、插件 `refresh_secs`、设置 `default_refresh_secs`，计划间隔不小于 60 秒；自动触发（含打开面板、配置变更、网络重试）的全局最小间隔为 60 秒，手动触发为 5 秒。账户收到限流结果后 60 秒内，手动触发不查询该账户，也不保留待办，收到任何非限流结果即解除冷却。更换该账户的配置或密钥后也解除冷却。每轮开始时把本地时间记入设置文件 `quota.last_refresh_at`，启动时若距记录不足 60 秒，首轮自动刷新推迟到“记录时间 + 60 秒”；打开面板时刷新获取时间超过 60 秒的账户；查询失败时保留上次数据。非“仅手动”账户遇到连接失败或超时（`network`），从本次查询发起时刻起算 60 秒再重试，仍为 `network` 则每 60 秒再试，不限次数；成功或遇到其他错误即回到账户自己的刷新间隔。仅手动账户不自动重试，其他错误不追加重试。重试遵守轮次间 60 秒全局最小间隔，期间保留错误提示；快照变化才写、保留 180 天；现有 app_state 每账户一个 JSON，与快照同事务保存顺序、独立被动排序水位及每项最近有效观测时间；旧账户首次有效报告即持久化，删除账户同时删除键。旧被动报告不重排；每项与最新历史按较新水位裁决，同值观测更新水位而不增历史，回退旧版后再升级也不接受旧于最新快照的观测或评估其提醒，纯被动不算主动查询（[data-model.md](data-model.md) §2）；余额可用天数（过去 7 日余额下降量的日均） | 单测：计划时序、间隔优先级、全局下限与记录、合并、可用天数 | ✔ 完成 |
| Q06 | 阈值提醒 | 窗口阈值与余额阈值；`alerts_sent` 去重与重新生效（[data-model.md](data-model.md) §2）；系统通知（Windows 与 Linux） | 单测：同周期不重复；手动：Windows 上通知弹出 | 进行中 |
| Q07 | 额度样本测试与工具 | 遍历 `plugins/*` 运行额度样本（模拟响应、期望请求、期望报告）；`pikatok-report plugin run --quota` | 测试通过；手动运行示例插件 | ✔ 完成 |
| Q08 | 启动时重复弹出相同的额度提醒 | 现象：启动时有额度不足会连续弹出两次相同的系统通知（[bugs.md](bugs.md) B09）。疑似根因：默认阈值 [80, 95]，启动首查时窗口已用 ≥95% 会对两个阈值各发一条，正文不含阈值而相同（`crates/quota/src/alerts.rs` 的 `evaluate_alerts`，既有测试 `multiple_thresholds_notify_once_each_and_ignore_other_currencies`）。修复：同一窗口一次评估越过多个阈值只发一条通知，各已越过的阈值都写入已通知记录；先写复现测试，改既有测试契约，不改去重与重新生效规则 | 单测复现并修复；`cargo test -p quota`、`cargo test -p app --lib quota_service` | 未开始 |
| Q09 | 额度网络错误重试 | `crates/quota/src/schedule.rs`；按本节 Q05 调度 | 单测：网络失败 60 秒后重试、连续网络失败、成功后恢复账户间隔、其他错误不重试、仅手动不重试；轮次满足全局下限 | 未开始 |
| Q10 | 额度查询的本机程序来源 | `[[quota.command]]` 的固定参数、受信任查询组合、访问声明与重新批准；与 HTTP 共用映射及调度，补齐 Schema、生产入口、失败文案 | 清单拒绝越界声明及重复 id；程序名和参数在批准、详情均可见；替身测试成功、程序缺失、超时、非零退出、stdout 超限及非 JSON；Windows 不弹控制台 | 进行中 |
| Q11 | 按模型组展示订阅额度 | 通用窗口 `group` 可选；官方客户端自取额度，每组一行，五小时与每周两列；保留满额但不提供回满时间的窗口 | 两组四窗口、缺回满时间、程序未安装、无效 JSON 四个虚构样本通过；标准报告、界面分组与真实查询脱敏核对，无分组旧插件展示不变 | 进行中 |
| Q12 | 分组可见性与顺序 | [plugin-spec.md](plugin-spec.md) §6.1.1：每账户的可见组共同驱动概览、面板、摘要和提醒；声明控制可见性、图标及重置时间 | 两账户独立、未声明组兼容、同账户相邻；满额未计时与已计时来源分别验证 | 进行中 |
| Q13 | 账户与额度概览行 | [ui.md](ui.md) §4.4；可见账户的通用窗口、其他窗口、余额与错误占位，以及账户变化和查询完成后的重读 | 双账户、隐藏分组、无状态旧账户初始化、主被动同值去重与迟到重排、汇率实时重绘 | 进行中 |

## 7. 内置插件（plugins/）

每个 G 任务交付一个插件目录（清单与样本），来源事实见 [sources.md](sources.md) 对应条目。

### 7.1 规则

- 开工第一步核实 [sources.md](sources.md) 对应条目：有本机数据或账户时用真实数据只读核对，并查官方文档；把核实结论（路径、字段、样本结构、接口与来源链接、日期、客户端版本）交主会话更新 sources.md。条目与事实不符时以事实为准。
- 清单只用 [plugin-spec.md](plugin-spec.md) 已有能力；表达不了时停下报告，由主会话决定是否扩展规范。
- 样本覆盖 [plugin-spec.md](plugin-spec.md) §9.3 的要求，全部虚构化。
- 验收：`pikatok-report plugin check` 与 `plugin test` 通过；有本机数据时 `plugin run` 对真实目录只读运行，条数与总 token 与客户端自身统计（若有）一致；有账户时真实查询一次并与平台网页核对。没有本机数据或账户的，汇报中写明“仅样本验证”。
- 插件随本体 `api_version` 维护：规范不兼容变更时，同一次改动更新全部内置插件（§1.2）。

### 7.2 任务

| 编号 | 插件 | 内容 | 状态 |
| --- | --- | --- | --- |
| G01 | `claude-code` | 用量 | ✔ 完成 |
| G02 | `codex` | 用量与被动额度 | ✔ 完成 |
| G03 | `gemini-cli` | 用量 | ✔ 完成 |
| G04 | `opencode` | 用量 | ✔ 完成 |
| G05 | `claude-code` | 额度（订阅窗口），仅样本验证 | ✔ 完成 |
| G06 | `codex` | 额度（主动查询） | ✔ 完成 |
| G07 | `gemini-cli` | 额度 | ✔ 完成 |
| G08 | `deepseek` | 余额 | ✔ 完成 |
| G09 | `openrouter` | 余额 | ✔ 完成 |
| G10 | `siliconflow` | 余额 | 未开始 |
| G11 | `zhipu-coding` | 编程套餐 | ✔ 完成 |
| G12 | `kimi-coding` | 编程套餐 | 未开始 |
| G13 | `minimax-coding` | 编程套餐 | ✔ 完成 |
| G14 | `newapi` | 中转站 | ✔ 完成 |
| G15 | `sub2api` | 中转站 | ✔ 完成 |
| G16 | `relay-balance` | 中转站 | 未开始 |
| G17 | `grok-build` | 用量 | ✔ 完成 |
| G18 | `pi` | 用量 | ✔ 完成 |
| G19 | `oh-my-pi` | 用量（先调研目录） | ✔ 完成 |
| G20 | `mcode` | 用量 | ✔ 完成 |
| G21 | `antigravity` | 用量 | ✔ 完成 |
| G22 | `kimi-code` | 用量 | ✔ 完成 |
| G23 | `zcode` | 用量 | ✔ 完成 |
| G25 | `qoder-cn` | 用量 | ✔ 完成 |
| G26 | `copilot-cli` | 用量；额度（先调研令牌来源） | 未开始 |
| G27 | `workbuddy` | 用量 | ✔ 完成 |
| G28 | `codebuddy` | 用量；额度（先调研凭据来源） | ✔ 完成 |
| G30 | `deepseek-harness` | 用量；额度（先调研凭据来源） | ✔ 完成 |
| G31 | `stepfun` | 余额 | ✔ 完成 |
| G32 | `novita` | 余额 | ✔ 完成 |
| G33 | `xiaomi-mimo` | 余额 | ✔ 完成 |
| G34 | `xiaomi-mimo-token-plan` | 套餐 | ✔ 完成 |
| G43 | `claude-code`、`codebuddy`、`workbuddy`、`qoder-cn`、`pi`、`deepseek-harness`、`opencode`、`mcode` | 从用量记录提取既有 `session_title`（K12）；独立名称及父关系见 G44 | ✔ 完成 |
| G44 | 有本机结构依据的内置用量插件 | 按 [sources.md](sources.md) §2.19 声明可核实的真实标题、首条用户提示词及父会话；同步访问声明与虚构样本，无可靠字段不猜 | ✔ 完成 |
| G45 | 会话强度与定价来源 | [sources.md](sources.md) §2、§5；核实逐轮 effort 的声明与样本，逐插件登记公开定价源或缺少声明的原因 | 来源回放与虚构样本相符，不推测会话级强度、不收录网页原文 | 进行中 |
| G46 | `command-code` | 桌面与 CLI 共用日志的用量、会话名和按需会话内容；[sources.md](sources.md) §2.21，D262；不包含 G39 额度；虚构样本、内置插件和语言检查交 CI，本机仅结构核实 | 进行中 |
| G47 | `codex` | 主动查询只报告订阅窗口，成功查询后不再显示曾保存的积分余额；保留通用余额、其他插件及被动窗口；[sources.md](sources.md) §3 | 进行中 |
| G35 | `zhipu-balance` | 余额 | 未开始 |
| G36 | `zenmux` | 订阅窗口 | ✔ 完成 |
| G37 | `opencode-go` | 用量窗口 | 未开始 |
| G38 | `ollama-cloud` | 余额与窗口 | ✔ 完成 |
| G39 | `command-code` | 额度 | 未开始 |
| G40 | `lang-en` | 英文语言插件（[plugin-spec.md](plugin-spec.md) §13）：覆盖程序界面、托盘、通知与内置插件清单显示文字的全部原文，仓库测试比对覆盖 | ✔ 完成 |
| G41 | `raccoon-work` | 商汤小浣熊桌面版用量 | ✔ 完成 |
| G42 | `box-agent` | Box-Agent CLI 用量 | ✔ 完成 |

## 8. 配置切换（switch）

### 8.1 规则

- 只改受管理的键，文件中其他内容（含注释、键顺序）原样保留：JSON 用保序解析写回，TOML 用 `toml_edit`。
- 写入方式：写临时文件 → 刷盘 → 原子替换。写前把原文件复制到 `backups/<target>/<时间>.bak`，每个目标保留最近 20 份。
- 切换前比对文件摘要与上次切换后记录的摘要；不一致说明被外部修改，界面提示后由用户选择继续或取消，并在 `switch_log` 记录“外部修改”。
- 官方登录配置（`base_url` 为空）= 删除全部受管理的键。
- 自定义接口必须带密钥，缺密钥时拒绝切换，避免官方登录凭据发往第三方接口。
- 密钥写入 CLI 配置文件是 CLI 的工作方式所必需，写入的文件位置在配置编辑界面显示。
- 配置切换只涉及 Claude Code 与 Codex 两个目标，属于本体功能，不经插件；目标的文件位置与受管理键见下表。
- switch crate 提供目标与插件 id 的对应（`claude_code` → `claude-code`，`codex` → `codex`），W04 据此把请求归属到配置；app 不写这一对应。
- 每次切换要删除的键 = 下表的固定受管理键 ∪ 该目标上一条 `switch_log` 记录的 `written_keys`（上次写入的模型与额外键）；之后写入新配置的键，并把本次写入的键记入 `written_keys`。
- 只改配置文件，不读写任何登录凭据文件（Claude Code 的 `.credentials.json`、Codex 的 `auth.json`），官方登录状态因此保持不变。

| 目标 | 文件 | 固定受管理键 | 自定义接口配置写入 |
| --- | --- | --- | --- |
| `claude_code` | `settings.json`，位于环境变量 `CLAUDE_CONFIG_DIR` 指定的目录，未设置时为 `{home}/.claude` | `env.ANTHROPIC_BASE_URL`、`env.ANTHROPIC_AUTH_TOKEN`、`env.ANTHROPIC_API_KEY`、`env.ANTHROPIC_MODEL`、`env.ANTHROPIC_DEFAULT_OPUS_MODEL`、`env.ANTHROPIC_DEFAULT_SONNET_MODEL`、`env.ANTHROPIC_DEFAULT_HAIKU_MODEL`、`env.ANTHROPIC_DEFAULT_FABLE_MODEL`、顶层 `apiKeyHelper` | `env.ANTHROPIC_BASE_URL`、`env.ANTHROPIC_AUTH_TOKEN`（密钥）；模型映射写对应的 `env.ANTHROPIC_*_MODEL`；`extra` 的每一项写入 `env.<名称>`。删除后 `env` 为空对象时移除 `env` |
| `codex` | `config.toml`，位于环境变量 `CODEX_HOME` 指定的目录，未设置时为 `{home}/.codex` | 顶层 `model_provider`、顶层 `profile`、整个表 `model_providers.pikatok` | 顶层 `model_provider = "pikatok"`；表 `model_providers.pikatok`：`name`（配置名）、`base_url`、`wire_api = "responses"`、`experimental_bearer_token`（密钥），`extra` 的每一项写入该表；配置指定模型时写顶层 `model` |

用户自己的其他 `model_providers` 条目与 `profiles` 表不改。依据：<https://code.claude.com/docs/en/settings>、<https://code.claude.com/docs/en/authentication>、<https://code.claude.com/docs/en/env-vars>、<https://raw.githubusercontent.com/openai/codex/main/codex-rs/core/config.schema.json>（查阅日期 2026-12-07）。

### 8.2 任务

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| W01 | 受管理键清单 | 核实 Claude Code、Codex 当前版本的连接相关配置键与文件位置，结论交主会话写入 §8.1 | 文档核对 | ✔ 完成 |
| W02 | Claude Code 写入 | 按 W01 与 §8.1 | 单测：保留无关键、原子写、备份轮转 | ✔ 完成 |
| W03 | Codex 写入 | 同上，`config.toml` | 单测 | ✔ 完成 |
| W04 | 切换记录与外部修改检测 | `profiles`、`switch_log` 迁移；摘要比对；查询时按请求时间与 `switch_log` 归属配置（请求表不存配置） | 单测 | ✔ 完成 |

### 8.3 调研与验证（X）

| 编号 | 任务 | 内容 | 交付 | 状态 |
| --- | --- | --- | --- | --- |
| X01 | 界面技术验证 | [architecture.md](architecture.md) §2.3 的放行条件；Slint 许可核对；Linux 托盘、通知、文件夹选择器所用 crate 选定（不引入 tokio 与 GTK）、核对许可并在 CI 编译通过；实测只在 Windows x64 | 原型与测量记录；结论交主会话写入 architecture.md §2 | ✔ 完成 |
| X02 | 插件格式核实 | 用本机真实数据（只读，样本不入库）核实 [sources.md](sources.md) §2.1–§2.4，并逐条确认能用 [plugin-spec.md](plugin-spec.md) 现有能力表达 | 核实结论与规范缺口清单，交主会话更新 sources.md 与 plugin-spec.md | ✔ 完成 |

## 9. 构建与 CI

### 9.1 构建

- 发布构建配置（根 `Cargo.toml`）：`opt-level = 3`、`lto = "fat"`、`codegen-units = 1`、`panic = "abort"`、`strip = true`。是否改用 `opt-level = "s"` 由 X01 的体积与启动测量决定。
- Windows 可执行文件嵌入清单（DPI 感知：Per-Monitor V2，K01）、图标与版本信息（C02），以 `windows` 子系统链接；`pikatok-report` 为控制台程序，不进入发行包。
- 发行形态为目录：入口可执行文件与 `data/builtin/`（[architecture.md](architecture.md) §4）。
- Linux 发行包附 `.desktop` 文件与图标，可执行文件不依赖 GTK。
- 四个目标使用同一套代码与同一渲染后端（[architecture.md](architecture.md) §2.3）。

### 9.2 CI 与发行

工作流 `.github/workflows/ci.yml`，辅助脚本与测试在 `.github/scripts/`。流程沿用 Pikalot-Monitor 的结构，单组件。

| 项 | 规则 |
| --- | --- |
| 触发 | 拉取请求与推送 `main`（忽略 `docs/**` 与 `**/*.md`）；手动触发且勾选 `release` 时发正式版，只能从 `main` |
| 改动判定 | `crates/**`、`plugins/**`、`Cargo.toml`、`Cargo.lock`、`rust-toolchain.toml` 变化：检查、构建并发布开发版；只改 `.github/**`：检查与构建，不发布；`Cargo.toml` 不存在时不运行 Rust 步骤；`Cargo.toml` 已存在而 `Cargo.lock` 或 `rust-toolchain.toml` 缺失时版本检查失败 |
| 作业顺序 | 检测 → 版本检查；之后“检查”与“草稿 → 构建（四个目标）”并行；两者全部成功才发布 → 清理旧开发版；检查、构建或发布失败时删除本次草稿 |
| 缓存 | 缓存 Cargo 下载与 `target`；检查作业中只有界面测试读写缓存，另两份只恢复同一缓存，不保存。工作流设 `CARGO_INCREMENTAL=0`，检查作业另设 `CARGO_PROFILE_DEV_DEBUG=0`；改动影响编译产物的环境变量时同时更换缓存键前缀 |
| 检查 | 四个原生 runner（`windows-2025`、`windows-11-arm`、`ubuntu-22.04`、`ubuntu-22.04-arm`）各分三份并发。静态检查：`cargo clippy --locked --workspace --all-targets --keep-going -- -D warnings` 与 app 以外各 crate 的测试（`--workspace --exclude app`），Linux x64 还运行 `cargo fmt --all --check`；账本测试运行 app 的单元测试（`--lib --bins`）、文档测试（`--doc`）及 `ledger`、`usage`、`builtin_plugin_samples`、`builtin_plugins`、`pricing_sync`、`pricing_service`、`session_reader`、`user_env`、`bridge_usage`。界面测试运行 app 其余集成测试，包括显式声明的 `ui_theme_contrast`。两组从 `cargo metadata` 读取 app 的集成测试目标，按同一份名单划分，逐项传入 `--test`，新增目标默认归界面组。检查与构建的各作业独立声明、用 YAML 锚点共用步骤，不用 matrix，使 GitHub 的运行图直接列出每一项。Linux 先安装工作流中列出的开发包，账本与界面测试另装 `fonts-noto-cjk`，供含中文样本的界面测试使用 |
| 构建 | 四个目标原生构建 `cargo build --release --locked -p app --bin pikatok`，不打包 `pikatok-report`。实际发布的开发版构建步骤设置环境变量 `PIKATOK_BUILD_VERSION`（与计划标签去掉 `v` 后完全一致，即 `X.Y.Z+<提交前 8 位>`），应用据此得到当前版本号；正式版与不发布的验证构建不设，程序版本号取经校验的 Cargo 版本。Windows：静态 C 运行时，dumpbin 检查不依赖 VC++ 运行库。Linux：`readelf` 检查动态依赖只在工作流定义的白名单内（Ubuntu 22.04 构建，glibc ≥ 2.35） |
| 版本来源 | 以最新已公开的正式版为基准（非草稿、非预发布、具有发布时间且标签为纯三段 `vX.Y.Z`），取其下一个补丁号；没有正式版时按初始基准 `0.1.0` 计算，首发为 `v0.1.1`。根 `Cargo.toml` 的 `[workspace.package] version` 必须是 X.Y.Z，全部成员版本一致；app 的包名 `app`、bin `pikatok`；`rust-toolchain.toml` 与工作流中的工具链版本一致 |
| 正式版 | 取同一基准的开发版去掉 `+<提交前 8 位>`，标签 `vX.Y.Z`，标题 `Pikatok X.Y.Z`，设为最新版；Cargo 版本必须严格等于下一补丁号，不能跳号；产物及程序版本与标签一致。只有正式版公开发布后，下一开发版的基准版本才推进 |
| 开发版 | 标签 `v<下一补丁版本>+<提交前 8 位>`，预发布；不以 Cargo 版本覆盖发版计划，也不因开发版、草稿或拉取请求构建推进补丁号。拉取请求按同一规则计算计划版本，仅检查与构建打包，不创建发布 |
| 产物 | `pikatok-<版本>-windows-<x64\|arm64>.zip`（`pikatok.exe`、`data/builtin/`）；`pikatok-<版本>-linux-<x64\|arm64>.tar.gz`（`pikatok`、`data/builtin/`、`pikatok.desktop`、`pikatok.png`）；`SHA256SUMS`。开发版文件名中 `+` 写作 `-` |
| 清理 | 无正式版时保留最新 5 个开发版；有正式版时保留 1 个回退版与正式版之后最新 4 个 |
| 权限 | 只用内置 `github.token`，无额外机密 |

- 发布流程先建草稿、上传并核对产物；在发布串行组中、公开之前重新查询已发布正式版并核对当前计划的版本基准。基准已推进、计划已过期或查询失败时，不公开该发行版；由现有清理作业删除本次仍为草稿的发行版。
- 未要求发版时不改版本号、不手动触发正式版。

### 9.3 任务

| 编号 | 任务 | 内容 | 验收 | 状态 |
| --- | --- | --- | --- | --- |
| C01 | CI | §9.2 的工作流与脚本（已从 Pikalot-Monitor 适配，脚本测试与 actionlint 本机通过）；Linux 依赖白名单在 X01 定出渲染后端后核定 | 推送后 CI 在 `main` 通过；首个含 `Cargo.toml` 的推送产出四个目标的开发版 | ✔ 完成 |
| C02 | 首个正式版 | §9.1 图标与版本信息；README 的安装说明与 Linux 运行依赖；按 §9.2 产出首个正式版 `v0.1.1` | Windows x64 包在未装 VC++ 运行库的系统上解压即可运行；Linux 包通过 CI 的依赖检查，README 注明 Linux 包未经实机验证 | 进行中 |
| C03 | 版本检查 | 设置中手动检查 GitHub 最新 Release 并显示结果；自动检查见 C11，下载与安装见 C09 | 手动 | 进行中 |
| C04 | 性能测量 | 启动、内存、导入、查询的测量方法与记录，数据用 C07 生成 | 产出 [requirements.md](requirements.md) §4.1 的一行记录 | 进行中 |
| C07 | 合成数据 | 自行定义一个虚构的 `jsonl` 格式及其插件清单（按 [plugin-spec.md](plugin-spec.md) 编写，放在 `crates/ingest/tests/fixtures/synthetic/`），生成可指定规模的该格式日志；向数据库填充指定条数的合成请求（分布于多个插件、模型、项目、档位与计价状态） | 生成 1 GB 日志与百万条请求各一次，供 I06、K07 验收 | ✔ 完成 |
| C08 | 发行目录布局 | 内置插件与价格表移出可执行文件，改为程序目录下的外部文件，价格数据合为单一 `prices.json`（[architecture.md](architecture.md) §4）；构建脚本复制到构建输出目录；§9.2 的打包与产物核对同步；性能测量脚本复制整个布局 | `cargo test --workspace`；本机构建的程序目录含 `data/builtin/` 且启动后插件与价格可用；推送后 CI 通过，产物内容与 §9.2 一致 | 进行中 |
| C09 | 软件更新 | [ui.md](ui.md) §4.9 的检查、版本比较、下载与校验、安装与回滚、新进程交接（Windows）；设置 `[update]`（[data-model.md](data-model.md) §3）；检查与下载的出站主机进入主机列表；Linux 只检查并打开发行页 | 单测：版本比较、摘要与大小校验、完整下载结束才满格、更新与重启阶段顺序、安装与回滚（临时目录，不碰程序自身）；手动：用本机构建与模拟发行页走一遍 | 进行中 |
| C10 | 模拟更新 | [ui.md](ui.md) §4.6 开发者：设置 `[developer]`（[data-model.md](data-model.md) §3）；`simulate_update` 开启时版本检查把当前通道的最佳候选视为新版本，下载、校验、安装与交接流程不变 | 单测：开启时同版本与更低版本的发行版判为可更新，关闭时行为不变；手动：开启后走完一次真实更新 | 未开始 |
| C11 | 周期检查更新 | 启动、按设置的更新检测频率（默认 5 分钟，可选 5、10、30、60 分钟）及切换通道均检查，不受自动安装开关控制 | 开关关闭也检查、忙时跳过不补查、失败保留已有新版状态 | 进行中 |
| C12 | 闲置自动安装与交接清理 | Windows 记录软件最近活动和前台状态，按通道、闲置阈值及互斥条件调度；成功后清理临时区、失败回滚 | 用独立临时构建检查三个非前台状态、回前台、失败抑制、恢复与损坏备份边界 | 进行中 |
| C13 | 静默更新后的待提示标记 | `app_state.update_notice_version`（[data-model.md](data-model.md)）：静默交接成功且不再回滚后写入，手动更新清除；主窗口处于前台时取出并删除，与当前版本一致才提示（[ui.md](ui.md) §4.9）；D224 | 单测：静默、手动、回滚、重复更新、版本不一致、重启后再打开 | ✔ 完成 |
| C14 | 更新安装与重启交接 | [architecture.md](architecture.md) §6.2；旧进程等待就绪期间一直安装，新进程首帧与就绪后阶段分离 | 新旧阶段互读、安装禁止拖动、临时目录启动失败及就绪超时后恢复旧程序和内置资源、静默路径 | 进行中 |
| C15 | 自动安装的阻止条件、失败记录与更新日志 | [ui.md](ui.md) §4.9、[architecture.md](architecture.md) §6.2；阻止条件按表单是否打开判断；清理完成信号不限当前页；D280 | 单测：表单各关闭路径后不再阻止、新增与编辑打开时阻止、定价编辑未改动不阻止而改动后阻止、离页及隐藏时清理完成、失败记录的产生保留与清除、放弃不算失败、阻止原因去重 | 进行中 |
