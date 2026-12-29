# 插件开发规范

本规范面向为 pikatok 适配新 Agent 客户端或新平台的开发者与 AI。只读本文件即可写出、校验并测试一个插件。

当前插件接口版本：**`api_version = 1`**。

## 1. 概述

pikatok 本体与数据来源解耦：本体不包含任何针对具体 Agent 客户端或平台的代码。所有数据接入都由**插件**完成。此外，简体中文以外的界面语言也以插件提供（语言插件，§13）。数据接入插件有两种能力，可以只提供其一，也可以都提供：

- **用量接入**：告诉本体某个 Agent 客户端把会话用量写在哪里、如何从中取出字段，产出**标准用量记录**（§5）或独立的**会话信息**（§5.2）。
- **额度接入**：告诉本体如何查询某个订阅或账户的额度与余额，产出**标准额度报告**（§7）。日志中携带的额度信息也可以由用量接入顺带产出（§4.6）。

| 插件负责（声明） | 本体负责（实现） |
| --- | --- |
| Agent 或平台的名称与标识 | 按声明发现目录与文件、监听变化 |
| 用量文件在哪里、什么格式、哪些记录是一次用量、各字段怎么取与换算 | 增量读取、状态保存、表达式求值、类型校验、去重、项目归属 |
| 额度查询需要用户填什么、读哪个凭据、发什么请求、响应字段如何对应 | 凭据读取与保管、发送请求、主机限制、错误分类、刷新计划 |
| 可选的模型价格表 | 计价、存储、统计、界面、提醒 |

插件是**纯声明**的：一个 TOML 清单加若干测试样本，不含可执行代码。插件：

- 不加载插件代码，不能用插件脚本写文件；仅额度清单可声明本体支持的本机只读查询（§6.2.1）；
- 只能读取自己声明的根目录与凭据文件；
- 本体的 HTTP 请求只能发往声明的主机或已配置的 `url` 输入主机与端口，客户端凭据只发往清单中写明的主机（§6.4）；
- 不能提取刷新令牌、不能请求令牌刷新（§3.4）。

插件表达不了某种格式或接口时，不在本体中为某个 Agent 或平台写特殊代码，而是按 §11 扩展本规范的通用能力。

## 2. 目录、加载与授权

### 2.1 目录

```
<插件 id>/
├── plugin.toml                 清单
└── fixtures/                   测试样本（§9），内置的数据接入插件必须提供
    ├── usage/<用例名>/
    └── quota/<用例名>/
```

| 位置 | 说明 |
| --- | --- |
| 仓库 `plugins/<id>/` | 内置插件；发行包中位于程序目录 `data/builtin/plugins/<id>/`，只含 `plugin.toml` |
| 数据目录 `plugins/<id>/` | 用户插件；与内置插件同 id 时覆盖内置插件 |

- `id` 匹配 `^[a-z0-9][a-z0-9-]{1,39}$`，与目录名一致。
- 某个插件加载失败只影响它自己：该插件不启用，设置页显示文件、行号与原因。
- 用户可在设置页逐个启用或停用非仅额度插件，也可重新加载插件目录。仅额度插件按能力判定：清单有 `[quota]` 且没有 `[[stream]]`，不按名字分类，不设启停开关。

### 2.2 访问声明与授权

插件的**访问声明**包括安装探测项（§3.1.1）、它会读取的全部路径（根目录、凭据文件、钥匙串条目）、会访问的全部主机、全部 `url` 类型输入及其缺省值（§3.3），以及每条额度查询的本机程序名和完整参数数组（§6.2.1）。

- 内置插件随程序发布，视为已授权。仅额度插件不读取旧启停值来判断可用性：加载成功后，内置插件可用；用户插件必须已批准当前访问声明，首次待授权或变更待重批时都不参与添加账户与查询。加载失败按原错误报告，其他插件沿用原启停规则。
- 用户插件首次启用时，以及访问声明与上次批准时不同时，本体列出完整的访问声明请用户确认；确认前插件不启用。批准记录保存访问声明的摘要。根目录候选按完整声明（包括配置文件、字段指针和相对路径基准）授权；修改声明须重新批准。
- 确认对话框与插件详情在“运行程序”一栏逐条显示程序和固定参数，保留完整参数及其边界。即使程序名不变，更改任一参数也使旧批准失效；内置程序支持该查询不能替代用户插件自身的授权。

## 3. 清单通用部分

### 3.1 `[plugin]`

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `api_version` | 是 | 整数，本规范版本，当前为 `1` |
| `id` | 是 | 插件标识 |
| `name` | 是 | Agent 客户端或平台的显示名 |
| `badge` | 否 | 字母标，1–2 个大写 ASCII 字母或数字；缺省由 `name` 生成（[ui.md](ui.md) §2.4） |
| `icon_monochrome` | 否 | 布尔，默认 `false`。有 `icon` 且为 `true` 时以主题文字色绘制图形并保留透明度；彩色图保留原色。无图标时仍显示字母标 |
| `icon` | 否 | 软件或平台的图标：PNG 文件的 base64（标准字母表，带填充，单行字符串）。图像须为正方形、边长 16–128 px，base64 长度不超过 32 KiB；不满足时清单校验失败。界面有 `icon` 时显示图标，否则显示字母标。制作规范见 [ui.md](ui.md) §2.4 |
| `version` | 是 | 插件自身版本，语义化版本 |
| `kind` | 是 | `agent`（Agent 客户端）、`service`（服务平台、中转站）或 `language`（界面语言，§13） |
| `homepage` | 否 | 主页 |
| `first_token_estimated` | 否 | 布尔，默认 `false`。为 `true` 表示该插件的首字时间是推算值。由注册表按插件 ID 查询已校验清单；未知插件、无有效清单或缺省标记时返回 `false`，不依赖启停状态。不是逐条记录字段，不改变首字缺失的含义 |
| `min_app` | 否 | 用到较新本体才有的能力时，声明所需最低本体版本；本体低于该版本时插件不启用，设置页提示所需版本 |
| `prices_json` | 否 | 内嵌的 JSON 价格表字符串。价格行 `from` 可写 UTC 零点日期（`YYYY-MM-DD`）或带偏移的 RFC 3339 时刻；格式（含闰秒限制）与内置价格表相同（[pricing.md](pricing.md) §8.2）。作为末级来源参与全局合并（[pricing.md](pricing.md) §8.1），不限于该插件的记录 |
| `notes` | 否 | 给维护者的一行说明（如适配的客户端版本范围），不在界面显示 |
| `notice` | 否 | 特别提示：给用户的一段话，非空。设置的插件列表在名称右侧显示“特别提示”标签，悬停时弹出全文（[ui.md](ui.md) §4.6）。可经语言插件翻译（§13） |

`[plugin].prices_priority` 为旧字段，仍可写，不再起作用：内嵌价一律按 [pricing.md](pricing.md) §8.1 的末级来源参与全局合并。

### 3.1.1 `[detect]`：安装标志（可选）

仅 agent 可声明；以下都是可选字符串数组，合计至少一项，任一匹配即为已安装。授权面板展示全部项，授权摘要按种类去重、排序；未批准的用户插件不执行探测。

| 字段 | 检测对象 |
| --- | --- |
| `commands` | 不含目录的命令名，匹配 PATH 的可执行文件；Windows 按 PATHEXT 扩展并重新读取注册表系统和用户 PATH |
| `paths` | 程序文件，或安装目录内的特征文件，如 `{home}/bundle/bin/runtime`；必须写到文件本身，支持 §3.2 路径变量。不能用安装目录、日志、缓存、配置或用户数据残留作证；与所声明数据根相同、位于其中的标志路径不通过校验 |
| `windows_apps` | HKLM 64/32 位和 HKCU 卸载项 DisplayName，或当前用户注册的 MSIX 包全名；不区分大小写，精确匹配或以末尾 `*` 表示前缀 |
| `linux_desktop` | 用户及系统 XDG 应用目录中存在的 .desktop 文件名 |

启动时及此后每 30 秒在后台探测，不运行被探测程序。任一来源命中立即确认已安装；都未命中且所依赖的适用来源均成功读取，才计为一次缺失。相隔一个周期连续两次缺失才确认未安装；重载清单不算检测周期。适用来源读取失败且没有其他命中时为无法判定：不写库、不动开关，并中断连续缺失。退出时丢弃未确认样本。内置 agent 有声明则首次按检测结果启用，以后按 [开关来源与安装转换](data-model.md#plugins) 更新；无声明的设置分组沿用根目录判定。service 与 language 无安装概念。此可选扩展不改变 api_version。

已授权内置用量插件在本次运行中因无安装标志而处于自动停用状态时，还可由新的真实用量活动启用：后台只在已声明及用户明确添加的根内有限探测实际用量流，按清单解析得到监控启动后完成、token 非全零的用量记录才启用。旧日志、无效记录、普通轨迹、纯计时与标题流不构成证据；单个插件每周期最多枚举 4096 个目录条目，优先近期变化来源、最多实际解析 8 份候选，每份最多 4 MiB（压缩文件为解压后；SQLite 含相关旁路文件）、8192 条记录，协作时间预算 500 ms；文件系统单次调用可能超时限，超出探测范围不作结论。每个插件在内存至多缓存 128 个已完整解析且明确未命中的文件签名，120 秒后失效；文件规范路径、原始/相对路径、流、文件标识、长度、mtime 均须一致，SQLite 还核对 WAL/SHM 存在性及各自签名，活动 rollback journal 不缓存。已缓存的未命中不占实际解析名额；访问或用量/去重摘要、解析根、观察水位变化即使旧缓存失效。失败、超限截断、读前后签名变化、未来时刻及可能含残缺末帧的压缩文件不作负缓存。mtime 预筛允许 2 秒文件系统精度误差，但不放宽真实请求完成时刻判定。此路径不伪造安装标志或改变已确认安装、卸载的转换，后者确认后重置新用量观察水位。手动禁用优先且写入时复核最新设置；采集暂停时不探测活动用量。活动启用的插件可出现在概览，即使安装标志在设置中仍显示未探测到。发现阶段不写入用量，正常导入仍由启用后的扫描负责。

### 3.2 `[[root]]`：根目录候选

用量接入与凭据文件都相对根目录定位。按顺序解析，得到根目录集合。

| 字段 | 说明 |
| --- | --- |
| `id` | 可选，根目录标识，供数据流按 `roots` 选用（§4.1），或供凭据来源按 `exclude_roots` 排除（§3.4） |
| `env` | 环境变量名；存在且非空时取其值 |
| `path` | 路径模板，全平台通用 |
| `windows`、`macos`、`linux` | 分平台路径模板，与 `path` 二选一；未写的平台不使用本条 |
| `json_file` + `pointer` | 从指定 JSON 文件（路径模板）读取字符串路径，`pointer` 为 JSON Pointer，如 `/storage/logDir` |
| `toml_file` + `pointer` | 与 `json_file` 相同，文件格式为 TOML；例如 `[storage]` 表中的 `logDir` 同样用 `/storage/logDir` 定位 |
| `relative_to` | 可选路径模板，作为相对路径的基准；仅可与 `env`、`json_file` 或 `toml_file` 同用。模板引用的变量未设置或为空时跳过本条候选 |
| `file` | `true` 表示解析出的是一个文件而不是目录（如环境变量直接指向数据库文件）；数据流用 `globs = ["."]` 匹配它本身 |
| `exclusive` | `true` 时：本条解析出存在的路径，就只用本条，忽略**同 `id`**（未写 `id` 时为全部未写 `id`）的其余候选。缺省 `false` |

每条必须且只能有 `env`、`path`、分平台路径、`json_file`、`toml_file` 之一。`pointer` 必须且只能随 JSON 或 TOML 文件声明。配置文件不存在时列为待监听的缺失项；解析失败、指针不存在或值不是字符串时报告该候选的错误，继续解析其余候选。

`env`、JSON、TOML 取得的路径值若为 `~` 或以 `~/` 开头（Windows 也接受 `~\`），展开为当前用户主目录。相对路径以 `relative_to` 为基准，未指定时以用户主目录为基准。只有实际存在的路径进入集合；集合为空时插件状态为“未发现”。

- 启动、重新加载插件和每次扫描都重新解析根目录。尚不存在的候选路径由最近一层已存在的上级目录非递归监听；根目录或缺失项集合变化时重新安装监听，集合不变时沿用已成功安装的监听；普通安装失败项在后续已有扫描周期补装，不另设定时器。达到 `MaxFilesWatch` 时仍按原有策略降级。安装或撤销失败只报告插件标识、操作与错误分类，不输出展开路径或可能含路径的底层错误文本。
- Windows 每次解析优先采用 `[[root]]` 实际引用的环境变量的已保存非空值（用户级优先于系统级，名称不分大小写）；未保存时用进程值，因此修改后不必重启 pikatok。读取失败时报告错误并按进程值解析，不记录变量值。`{home}`、`{data}` 等内置变量不受此覆盖影响。Linux 使用进程环境。
- 需要跨组独占时，把候选写在同一 `id` 下。
- 用户可在设置页为插件手动添加根目录；插件的候选写了 `id` 时，添加时须选择所属 `id`。手动添加的根目录排在自动解析结果之前，不受 `exclusive` 影响。

路径模板变量：

| 变量 | Windows | macOS | Linux |
| --- | --- | --- | --- |
| `{home}` | `%USERPROFILE%` | `$HOME` | `$HOME` |
| `{config}` | `%APPDATA%` | `~/Library/Application Support` | `$XDG_CONFIG_HOME`，缺省 `~/.config` |
| `{data}` | `%APPDATA%` | `~/Library/Application Support` | `$XDG_DATA_HOME`，缺省 `~/.local/share` |
| `{local_data}` | `%LOCALAPPDATA%` | `~/Library/Application Support` | `$XDG_DATA_HOME`，缺省 `~/.local/share` |
| `{cache}` | `%LOCALAPPDATA%` | `~/Library/Caches` | `$XDG_CACHE_HOME`，缺省 `~/.cache` |
| `{env:NAME}` | 环境变量 `NAME` 的值；未设置或为空时本条候选不生效 | 同左 | 同左 |

路径分隔符一律写 `/`。

### 3.3 `[[input]]`：用户输入

额度接入需要用户提供的参数（如中转站地址、API 密钥）。本体据此生成“添加账户”表单，每个账户保存一组输入值。

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `id` | 是 | 输入标识，模板中用 `{{input.<id>}}` 引用 |
| `label` | 是 | 表单标签（短名词） |
| `type` | 是 | `text`、`url`、`secret`、`number`、`choice` |
| `required` | 否 | 缺省 `true` |
| `default` | 否 | 缺省值，TOML 类型随 `type`：`text`、`url`、`choice` 为字符串（`choice` 须在 `choices` 内）；`number` 为整数；`secret` 不得有缺省值 |
| `choices` | `choice` 必填 | 字符串数组，元素既是存储值也是表单显示文字，不可重复；其他类型不得写 |

- `secret` 类型只存系统凭据管理器，界面与日志中不回显。
- `url` 类型的值须为 `https://` 或 `http://` 开头的地址；其主机与端口自动加入该账户的允许主机，但不接收客户端凭据（§6.4）。在模板中只能出现在 `url` 的开头，去掉末尾 `/` 后原样代入。
- 可选输入未填写时为空：引用它的请求头与查询参数不发送（§6.2）；`url` 与 `body` 不得引用可选输入，否则校验失败。

### 3.4 `[[credential]]`：读取本机已有凭据

用于复用 Agent 客户端已登录的凭据（如 CLI 的登录令牌）。

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `id` | 是 | 凭据标识，模板中用 `{{cred.<id>.<字段>}}` 引用 |
| `from` | 是 | 来源候选数组，按顺序取第一个存在的；每项为 `{ root_file = "相对根目录的路径" }`、`{ path = "路径模板" }` 或 `{ keychain_service = "服务名", keychain_account = "账户名（可选）" }`（仅 macOS），每项可加 `os = "windows" / "macos" / "linux"` 限定平台 |
| `from[].exclude_roots` | 否 | 字符串数组，仅可与同一候选的 `root_file` 同用；每个标识必须已在本清单的 `[[root]].id` 中声明。查找凭据时跳过属于这些标识的根；缺省时不排除任何根。未排除的根仍按 §3.2 的顺序查找。若被排除根与可用主根为同一物理目录，仍可通过主根读取。 |
| `format` | 是 | `json`（内容按 JSON 解析）或 `text`（整个内容去首尾空白为一个值） |
| `fields` | 是 | `{ 字段名 = "JSON Pointer" }`；`text` 格式时写 `{ 字段名 = "" }` |
| `expires_at` | 否 | 值表达式（带 `time`），指向过期时间；已过期时不发请求，报 `credential_expired` |

规则：

- 本体每次查询前重新读取凭据，用后丢弃，不缓存、不写回。
- **不得提取刷新令牌，不得请求令牌刷新端点。** 许多客户端的刷新令牌会轮换，插件一旦刷新，客户端手里的令牌立即失效、用户被登出。为此：
  - `json` 格式的 `fields` 指针不得为空串，任一段含 `refresh`（不区分大小写）时校验失败；
  - 字段取到的值必须是字符串或数字，取到对象或数组时报 `credential_missing`；
  - `text` 格式读到的内容能解析为 JSON 对象或数组时拒绝，报 `credential_missing`。
- 含 `{{cred.*}}` 的请求只能发往 `hosts` 中的主机；`url` 类型输入带来的主机不接收凭据值，违反时报 `host_not_allowed`。
- 访问令牌过期时只报告过期，由用户在对应客户端中操作一次后自然恢复。

### 3.5 `[[user_env]]`：用户级环境变量

用于客户端须设置环境变量后才记录用量的情况。只有内置插件可以声明；用户插件含本节时加载失败。仅 Windows 生效，其他系统忽略。内置插件随本体发布，声明本节不需要写 `min_app`。

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `name` | 是 | 变量名，匹配 `^[A-Z][A-Z0-9_]*$`，同一清单内不重复 |
| `value` | 是 | 要设置的值，非空 |
| `clear_prompt` | 是 | 用户关闭该插件时的询问语，非空，如“是否同时关闭××对外暴露用量信息的能力？”。可经语言插件翻译（§13） |

规则：

- 设置：插件处于启用状态且其任一根目录存在时，在本体启动、插件重新加载和用户启用该插件时检查当前用户级的值，与 `value` 不同才写入。
- 未启用的插件不读取、不修改其声明的变量；唯一例外是下一条的清除。
- 清除：用户手动关闭该插件时弹出确认框，正文为 `clear_prompt`，按钮“同时关闭”“保持开启”（[ui.md](ui.md) §4.6）。选“同时关闭”才删除该用户级变量；选“保持开启”、关闭对话框或按 Esc 都保留变量，插件均被停用。退出本体、插件加载失败或根目录消失时不删除。
- 读写经 PowerShell 的 `[Environment]::GetEnvironmentVariable` 与 `SetEnvironmentVariable`（`User` 级），不弹出控制台窗口，不在界面线程执行；失败时记入程序日志。
- 新值只对之后启动的进程生效，客户端须重新启动。

## 4. 用量接入

### 4.1 `[[stream]]`：数据流

一个插件可有多个数据流（如“活动会话”和“归档会话”格式不同）。发现只遍历可能匹配的分支。按修改时间优先交付近期记录，但跨文件去重结果依据稳定来源顺序，不因读取调度改变。

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `id` | 是 | 插件内唯一 |
| `globs` | 是 | 相对根目录的匹配规则数组，支持 `*`、`**`、`?`、`{a,b}` |
| `exclude` | 否 | 排除规则数组 |
| `roots` | 否 | 只在这些 `id` 的根目录下匹配；缺省为全部普通根（含手动根，不含显式计时专属根）；`request_timing` 流显式指定的根为专属根（§5.3） |
| `kind` | 否 | 缺省为普通流；`request_timing` 为独立 SQLite 或未压缩 JSONL 请求计时流（§5.3） |
| `format` | 是 | `jsonl`、`json`、`sqlite`，见 §4.2 |
| `compression` | 否 | `zstd`：文件为 zstd 压缩（可由多帧拼接，末帧未写完时忽略该帧）。缺省按扩展名判断（小写，区分大小写）：`.zst`、`.zstd` 视为 zstd，其余不压缩。仅对 `jsonl` 与 `json` 格式生效，`sqlite` 格式不处理压缩 |
| `granularity` | 否 | `request`（每条记录是一次请求，缺省）或 `aggregate`（每条记录是多次请求的汇总） |
| 格式参数 | 视格式 | 见 §4.2 |
| `[[stream.rule]]` | 是 | 记录规则，见 §4.3 |

`aggregate` 的记录无法按单次请求定档，多档位模型会被标为“无法定档”而不计金额；能取到单次请求数据时必须用 `request`。

### 4.2 文件格式

**`jsonl`**：每行一个 JSON 值，每个值是一条记录。本体按字节偏移增量读取，只处理以换行结尾的完整行；文件变小或被替换时从头重读，依赖去重避免重复。适用于只追加写入的日志。压缩的 `jsonl` 无法按偏移续读，每次变化整体解压重读，已处理过的记录靠去重跳过。单行超过 16 MiB 时跳过该行并计为解析失败。压缩的 `jsonl` 解压后超过 512 MiB 时，该文件本次不导入，计一次解析失败。

**`json`**：整个文件是一个 JSON 文档。

| 参数 | 说明 |
| --- | --- |
| `records` | JSON Pointer，指向记录数组；为空串 `""` 时整个文档即一条记录 |
| `document_context` | 可选，`{ 变量名 = 值表达式 }`，处理记录前从整个文档求值写入上下文 |

文件每次变化都整体重读，靠去重与 `on_duplicate` 保证结果正确。适用于整体改写的会话文件、每条消息一个文件的存储。文档（压缩时为解压后）超过 64 MiB 时，该文件本次不导入，计一次解析失败。

**`sqlite`**：

| 参数 | 说明 |
| --- | --- |
| `query` | 单条只读 `SELECT`；条件写 `游标列 >= :cursor`（与上次最大值相同的行会再次读到，由去重合并，避免同值的行漏读），并按游标列升序排序 |
| `cursor` | 游标列名。单一记录序列用单调不减的值（如自增 id、更新时间）；可改写的表用更新时间。一个库内需读取多条独立记录序列时，可以用仅包含各序列数字水位的 JSON 文本，查询须按序列的稳定顺序返回并随每行推进其水位。不得将标题、提示词等内容作为恢复游标 |
| `json_columns` | 可选，内容为 JSON 文本、需要解析后再取字段的列名 |

本体以只读方式打开数据库（同时监听 `-wal` 文件的变化），每次变化执行一次查询，`:cursor` 绑定上次处理到的游标（首次为整数 `0`）；从整数升级到分序列游标时，查询应兼容已保存的整数值，每行转为一条记录：列名为键，`json_columns` 中的列解析为 JSON 值。数据库被客户端锁住时等待下一次变化再读，不报错。

表结构随客户端版本变化时，用多个数据流分别适配，查询失败（如表不存在）的数据流记为“不适用”而不是错误，只要插件内至少一个数据流可用。

SQLite 独立请求计时流（§5.3）使用完整 SELECT 快照，不依赖增量水位过滤，`:file_stem` 绑定为当前源文件的文件名（去扩展名），不拼接 SQL。对需要读取 Protobuf 编码的计时字段，提供以下受限 SQLite 函数，查询只返回所需数值、布尔和关联键：

| 函数 | 返回值 |
| --- | --- |
| `pikatok_proto_has(blob, '20.3')` | 目标字段存在为 1（不要求最终字段类型与后续提取函数相符），合法缺失为 0，畸形为 NULL |
| `pikatok_proto_u64(blob, '20.3')` | 无符号 varint，值须不超过 SQLite 有符号整数上限 2⁶³−1；否则 NULL |
| `pikatok_proto_duration_ns(blob, '1.11')` | Protobuf Duration 子消息：字段 1 秒、字段 2 纳秒，未声明字段按 0，空消息为 0；秒非负、纳秒为 0–999999999，相加须在有符号整数纳秒范围内，否则 NULL；整个子消息缺失为 NULL |
| `pikatok_proto_text_eq(blob, '20.4', :file_stem)` | 合法 UTF-8 字段与参数精确比较，相同为 1，不同为 0；缺失、非法编码或错误类型为 NULL，不返回原文本 |

BLOB 上限 64 MiB；路径是 1–8 段点分十进制数字字段号，每段 1 至 2²⁹−1，不得有前导零。拒绝目标重复、非法 wire 类型、截断、非法 varint、类型错误及溢出，不猜解码值；除 `has` 的合法缺失外，其余函数的缺失值为 NULL。不得把畸形字段的 NULL 当作合法缺省值。不得输出原始 BLOB、字段文本或诊断中的来源内容。

### 4.3 记录规则

每条记录按顺序与全部 `[[stream.rule]]` 比对，**每一条条件成立的规则都会执行**。

| 字段 | 说明 |
| --- | --- |
| `when` | 条件数组，全部成立才执行；省略表示总是执行；需要“或”“非”时用 `any`、`not` |
| `set` | `{ 变量名 = 值表达式 }`：写入上下文 |
| `each` | 可选，`{ path = "/数组或对象", where = [条件…] }`：对其中每个元素（对象则每个键值对）各执行一次声明的 `emit` 或 `session_info` 输出，`where` 只保留满足条件的元素（条件 `path` 相对元素）；元素内用 `{ item = … }`、`{ key = true }` 取值。路径不存在或为空时不产出记录；单个元素失败只计该元素为解析失败。适用于一条记录含多个模型用量的格式 |
| `emit` | 产出一条标准用量记录（§5） |
| `session_info` | 独立的会话信息（§5.2）。可单独声明，也可与 `emit` 同时声明 |
| `request_timing` | 独立的非计费请求计时（§5.3），仅用于同名种类的数据流 |
| `quota` | 产出被动额度数据（§4.6），须同时写 `quota_time` |
| `quota_time` | 被动额度的获取时间，值表达式，须带 `time` |
| `on_duplicate` | 仅用于 `emit`：`ignore`（缺省）、`replace` 或 `max`（§4.5） |

同一规则先执行 `set`，再求值其输出。用量与会话信息可以来自同一条规则，也可以用不同的 `when` 匹配；同一数据流只扫描一遍。只输出会话信息的流合法，不需要虚构用量或 `dedup`，不增加请求、token、费用或“未识别用量”计数。

条件写法：

| 写法 | 含义 |
| --- | --- |
| `{ path = "/type", eq = "assistant" }` | 值等于（JSON 类型与值都相同） |
| `{ path = "/model", ne = "<synthetic>" }` | 值不等于；字段不存在也算成立 |
| `{ path = "/kind", in = ["a", "b"] }` | 值在列表中 |
| `{ path = "/usage", exists = true }` | 存在且不为 `null`；`false` 表示不存在或为 `null` |
| `{ path = "/model", matches = "^gpt-" }` | 字符串匹配正则（RE2 语法） |
| `{ path = "/usage/input", gt = 0 }` | 数值比较：`gt`、`ge`、`lt`、`le`；只比较 JSON 数字，值不存在或不是数字时不成立 |
| `{ any = [条件, …] }` | 任一条件成立 |
| `{ not = 条件 }` | 条件不成立 |
| `{ ctx = "model", exists = true }` | 以上各写法都可以把 `path` 换成 `ctx`，判断上下文变量 |

### 4.4 上下文

- 上下文是一组变量，作用域为**单个文件**，在后续记录的表达式中用 `{ ctx = "名" }` 读取。用于“前面某行声明模型或会话，后面的用量行引用”这类格式。
- 本体把上下文与读取位置一起保存，增量续读时恢复；文件从头重读时清空。
- 上下文变量只能是字符串、数字、布尔或 `null`，字符串不超过 1 KiB；不满足时该变量不写入，该记录计为解析失败。不得把消息正文放入上下文。

### 4.5 去重与更新

- 去重键 = SHA-256（插件 id 与 `dedup` 各组成部分组成的 JSON 数组的规范序列化）。字符串与数字按 JSON 类型区分（`1` 与 `"1"` 不同），数字按十进制最短形式写出。任一组成部分不存在或为 `null` 时该记录计为解析失败；需要回退时用 `first`。
- 去重范围是（插件 id、去重键），跨数据流、跨文件生效。
- `ignore`：已存在同键记录时丢弃新记录。适用于同一请求被重复写出。
- `replace`：用新记录整体替换旧记录，统计与金额随之修正。适用于同一消息被多次改写、最后一次才是最终用量。
- `max`：与旧记录逐个 token 字段取较大值合并，其他字段取新记录。适用于同一请求被拆成多行、各行是流式过程中不同时刻的用量快照。
- `replace` 与 `max` 得到的记录由本体重新计价，不沿用任何一行原来的计价结果（[pricing.md](pricing.md) §9）。

### 4.6 被动额度

日志中带有额度信息（如每次请求后写出的速率限制状态）时，规则可用 `quota` 产出额度窗口，不需要联网：

```toml
[[stream.rule]]
when = [{ path = "/payload/rate_limits", exists = true }]
quota_time = { path = "/timestamp", time = "rfc3339" }
quota = [
  { id = "primary", used_percent = { path = "/payload/rate_limits/primary/used_percent" },
    window_minutes = { path = "/payload/rate_limits/primary/window_minutes" },
    resets_at = { path = "/payload/rate_limits/primary/resets_at", time = "unix_s" } },
  { id = "secondary", optional = true,
    used_percent = { path = "/payload/rate_limits/secondary/used_percent" },
    window_minutes = { path = "/payload/rate_limits/secondary/window_minutes" },
    resets_at = { path = "/payload/rate_limits/secondary/resets_at", time = "unix_s" } },
]
```

被动窗口沿用 §7.2 的窗口字段，但不得声明 `group`；声明即清单校验失败。`quota_time` 为获取时间。窗口项写 `optional = true` 时取不到必需值则省略该窗口；未写时本条记录的被动额度整体作废。被动额度失败只计入该文件的解析失败数，不影响同一条记录的 `emit`。被动额度写入该插件的自动账户（§6.1），与主动查询的窗口 `id` 相同时以获取时间较新者为准。当前项目由最近成功的主动报告与已知被动窗口分别保留顺序，主动项优先排列；被动报告以独立的排序时间水位防止迟到报告重排现有项目；有效的新项目仍可追加，同毫秒按提交顺序。两个来源共享每项最近有效观测时间，取持久化水位与最新历史中的较新者裁决。同值报告推进时间但不增加历史快照，迟到的异值不覆盖它。主动报告的提醒只评估存储事务已提交且通过时间校验的项目。查询失败不丢弃此前的报告。每账户状态的持久化与旧库兼容见 [data-model.md](data-model.md) §2。

### 4.7 可选的 `[[transcript]]`：会话正文

阅读器的助手消息头显示该轮自己的时间、模型和 effort；effort 缺失时不放分隔点，也不以会话汇总填充。模型后缀承载强度的来源按同一条消息的声明分拆两个值。统计阶段不执行此段。可用可选的记录级 `session` 表达式隔离同一文件中的会话：非空且不等于当前标识的行不会显示。若同一流的用量规则直接引用无歧义的模型或强度上下文键，可继承其记录值作为本轮缺省元数据；缺失时不根据会话内其他模型猜测。这里只保留模型、强度及用于隔离的会话键，不执行用量/额度计算。用户打开会话后，根据用量记录引用的文件，在已授权的根目录与数据流范围内读取正文。结果只留在内存中，不写数据库或日志，不发送网络请求；系统注入默认隐藏，加密的思考内容不读取密文。省略此段时详情以已有用量记录构成时间线。

| 字段 | 含义 |
| --- | --- |
| `stream`、`kind` | 引用已声明的数据流（沿用格式与压缩）；类型为 `user`、`assistant`、`thinking`、`tool_call`、`tool_result`、`event` 之一 |
| `when`、`each` | §4.3 的记录条件、数组展开及元素条件；表达式可同时读原记录与当前元素 |
| `text`、`tool_id`、`tool_name`、`tool_args`、`tool_summary` | 正文、调用标识、工具名、参数、简述；无标识的调用与结果只在本轮按先后配对 |
| `failed`、`exit_code`、`duration_ms`、`added`、`removed` | 布尔失败状态、退出码、毫秒耗时、增删行数；缺失与零不同 |
| `time`、`model`、`effort`、`injected`、`turn` | 记录时间、模型、推理强度、非用户输入标志、轮次标识 |
| `query`、`json_columns` | SQLite 流须在该流第一条投影声明带 `:session` 的单条只读 SELECT，所有投影共用；其 JSON 列显式声明。查询应以会话标识筛选，并给出稳定时间顺序 |
| `siblings` | 索引与正文分开时声明索引文件旁的“固定子目录/文件模式”，如 `messages/*.json`。不允许跳级或逃逸根目录；同一流只用一种模式，新增范围须重新授权 |
| `journal` | 明文 JSONL 的可选修订日志：`key` 为记录标识，`patch`、`rewind`、`updates`、`remove` 为补丁、撤回目标、批量补丁与删除标识的键名。`fields` 是允许局部替换的字段；可选 `order` 指定重排标识数组，可选 `snapshot` 和 `records` 成对描述替换整组消息的快照；`lists` 的每项以 `field`、`key`、`fields` 指定可按标识更新的数组。仅在内存索引文件位置，同标识完整记录替换旧记录，撤回删除目标及之后内容；不保留旧消息作为额外一轮 |

```toml
[[transcript]]
stream = "activity"
kind = "assistant"
when = [{ path = "/role", eq = "assistant" }]
each = { path = "/content", where = [{ path = "/type", eq = "text" }] }
text = { item = "/text" }
time = { path = "/timestamp" }
```

超长正文只保留预览，用户请求全文时重新检查文件版本与权限并重读源记录。JSONL 记录的位置是解压后字节偏移；SQLite 使用会话内稳定排序的行，分文件来源使用已声明目录内的文件。读取期间来源有追加时，只有目标记录的位置与内容指纹都不变才返回全文，否则报告已过期，不返回其他记录的内容。长工具返回保留约 1,200 字；当前页面的用户与助手文字超过 3,000 字时预览 1,500 字。离开后，热缓存中连用户与助手文字也裁到 1,200 字；重开仍按阅读页规则恢复。整份 JSON 文档仍用 §4.2 的大小上限。会话投影不参与用量或去重摘要。新增正文流、同级路径或会话查询均进入访问摘要；仅修改同声明范围内的映射不重新授权。

## 5. 标准用量记录（v1）

`emit` 是一个表：键为下列字段名，值为值表达式（§8）。任一必填字段缺失或类型不符时，该记录计为“解析失败”，不入库。

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `timestamp` | 时间 | 是 | 请求完成时间；表达式须带 `time` |
| `model` | 字符串 | 是 | 日志中的真实模型 id，保持原样，不改名、不去前缀；计价时由价格表匹配。唯一例外：客户端固定在模型名末尾附加推理强度时，清单把最后一个强度词拆到 `effort`，`model` 取其余部分（`qwen-max-high` 为 `qwen-max` 与 `high`）；不固定附加的客户端不得拆分 |
| `effort` | 字符串 | 否 | 客户端记录的推理强度，保留原值；缺失、空白时视为未提供。不推断默认档，不影响 token、去重或计价 |
| `dedup` | 表达式数组 | 是 | 去重键的组成部分（§4.5）；必须能区分不同请求、合并同一请求的重复写出 |
| `input` | 整数 ≥ 0 | 是 | 未命中缓存、也未写入缓存的输入 token |
| `output` | 整数 ≥ 0 | 是 | 输出 token，**含**推理 token |
| `cache_read` | 整数 ≥ 0 | 否 | 命中缓存的输入 token，缺省 0 |
| `cache_write_5m` | 整数 ≥ 0 | 否 | 写入 5 分钟缓存的 token；日志不区分时长时全部记在这里，缺省 0 |
| `cache_write_1h` | 整数 ≥ 0 | 否 | 写入 1 小时缓存的 token，缺省 0 |
| `reasoning` | 整数 ≥ 0 | 否 | 输出中的推理 token，仅展示；大于 `output` 时该记录解析失败；缺省 0 |
| `session` | 字符串 | 否 | 会话标识 |
| `session_title` | 字符串 | 否 | 会话标题：客户端自己记录的会话名（自动生成或用户命名）。只取客户端写成“标题/名称”的字段，不得取用户消息、首条提示词、预览、摘要等正文字段；空字符串视为未提供；超过 200 个字符时截取前 200 个字符。该值与 §5.2 中的真实标题一起选择最新非空者 |
| `cwd` | 字符串 | 否 | 工作目录绝对路径，用于项目归属 |
| `provider` | 字符串 | 否 | 服务商标识（如 `anthropic`、`openai`），用于筛选与价格匹配 |
| `service_tier` | 字符串 | 否 | 服务层级，只能取 [pricing.md](pricing.md) §4.1 所列之一，日志原值用 `map` 转换；表外的值使该记录解析失败；缺省 `standard` |
| `subagent` | 布尔 | 否 | 是否由子代理发起，缺省 `false` |
| `duration_ms` | 整数 ≥ 0 | 否 | 单次模型请求从发出到输出结束的毫秒数，含首字等待；不含工具执行与整轮任务的时间。没有单次请求的数据时不提供，不用其他时间代替 |
| `first_token_ms` | 整数 ≥ 0 | 否 | 单次模型请求从发出到收到首个输出的毫秒数 |
| `reported_cost` | 十进制 | 否 | 客户端自己记录的费用，仅展示对照，不参与计价 |
| `reported_currency` | 字符串 | 否 | `reported_cost` 的币种，`USD` 或 `CNY`，缺省 `USD`；其他币种时本字段与 `reported_cost` 都视为未提供 |

普通用量记录（`emit`）的两个计时字段独立求值。不能求出 0 至 2⁶³−1 范围内的合法整数毫秒值（如缺失、类型错误、负值或溢出）时，仅将该项留空。已知总耗时时，超过总耗时的首字也留空，相等有效。不能由此舍弃原用量；必填字段与 token 的校验不变，独立计时流仍按 §5.3 严格验证。

**速率**由本体按 `output` ÷ `duration_ms` 计算，插件不提供速率。分组的平均速率为组内有 `duration_ms` 的请求的输出 token 合计除以其耗时合计。缺少 `duration_ms`、其值为 0 或 `output` 为 0 时没有速率。两个字段只用于展示，不影响去重、用量合并与计价；独立来源按 §5.3 补录缺失的计时元数据。

### 5.1 口径归一化

插件必须把日志的原始字段换算为上表口径：

| 日志口径 | 写法 |
| --- | --- |
| 输入**包含**缓存命中（OpenAI 风格） | `input = { sub = [输入总数, { path = "…缓存命中…", default = 0 }] }`，`cache_read` 取缓存命中数 |
| 输入**不含**缓存（Anthropic 风格） | 直接映射 |
| 输出**不含**推理 token | `output = { sum = [输出, 推理] }` |
| 一次响应拆成多行、每行重复完全相同的用量 | `dedup` 用对每行都相同的响应 id，`on_duplicate = "ignore"` |
| 一次响应拆成多行、各行是流式过程中的用量快照 | 同上，`on_duplicate = "max"` |
| 同一消息多次改写，最终用量在最后一次 | `on_duplicate = "replace"` |
| 只有会话累计值、没有单次值 | 各 token 字段用 `{ delta = … }` 求单次值；有单次值时优先用单次值：`{ first = [单次值, { delta = 累计值 }] }` |
| 输入含缓存、但另有“纯输入”明细字段 | 优先取明细：`{ first = [明细, { sub = [...] }] }` |

### 5.2 会话信息 `session_info`

在 `[[stream.rule]]` 下声明 `[stream.rule.session_info]`。每个字段都是 §8 的值表达式，可引用当前记录、当前元素、文件路径或文件上下文。与用量流共用 §4.2 的 JSONL、JSON、SQLite、zstd 和增量读取规则。独立的索引文件可以只产出会话信息；文件或流的先后不影响按 `(插件 id, session)` 的关联。

| 字段 | 必填 | 含义 |
| --- | --- | --- |
| `session` | 是 | 非空会话标识，与该插件用量记录的 `session` 相同 |
| `title` | 否 | 客户端赋予的标题或名称，不得把实际为首条提示词的字段映射至此。取最新非空标题；无时间时取最后读到的非空值 |
| `prompt` | 否 | 首条真实用户输入。先去首尾空白，把换行与连续空白合为一个空格，再取前 60 个 Unicode 标量，只有超长时才追加 `…`。不超过 60 个标量时保留折叠后的全文。保留首次有效短名，不被后续输入覆盖 |
| `parent` | 否 | 同一插件内的非空父会话标识 |
| `time` | 否 | 会话信息的来源时间，用于选择最新标题；表达式须带 `time` 转换 |

插件须先用来源角色、记录类型及注入标记区分真实用户输入与环境说明、系统提醒、命令回显、工具返回等。若客户端把提示词写入名为“标题”的字段，映射到 `prompt` 而非 `title`。短名在读取时生成：不可把原文存到文件上下文、游标、数据库、诊断或日志，也不发送到网络。只有显示详情时才读取会话正文（§4.7）。若增加名称来源的读取路径，按 §2.2 更新访问声明并遵守原有授权范围；跨文件信息不是跨文件共享的 `ctx`。
用 `set` 或 `document_context` 给 `prompt` 中转字符串时，引擎在写入该上下文及其字符串别名时只保留短名；需对原文做截取或匹配时，直接处理来源字段再赋值。校验拒绝会让同一提示词来源流入标题、用量、偏移或其他不受短名限制的输出的声明；其他需要完整值的字段须使用独立来源。

以只保存标题的虚构索引为例：

```toml
[[stream.rule]]
when = [{ path = "/kind", eq = "renamed" }]
[stream.rule.session_info]
session = { path = "/conversation" }
title = { path = "/name" }
time = { path = "/changed", time = "rfc3339" }
```



### 5.3 独立请求计时 `request_timing`

只有确实包含单次模型请求计时、且可无歧义关联现有用量记录的来源才适用。声明 `[[stream]]` 的 `kind = "request_timing"`，格式为 `sqlite` 或未压缩的 `jsonl`。缺省 `roots` 跟随普通根集合（含手动根，排除专属根）；显式指定时须为非空数组，这些根的 ID 由计时流推导为计时专属根，不另设根字段。普通流显式与专属根重叠的清单不合法。所有来源均进入完整访问声明并遵循授权和路径边界。JSONL 计时流不得声明 `compression` 及 SQLite 的 `query`、`cursor` 或 `json_columns` 参数；不读取压缩计时文件，因为未完成压缩帧不能证明全快照完整。普通流的压缩规则不变。计时流允许 `when`、`each`、`set`，每条规则的输出只能为 `request_timing`；禁止混用 `emit`、`quota`、`quota_time`、`session_info`、`on_duplicate`。计时流不产出用量、会话信息或额度。

在对应的 `[[stream.rule]]` 下声明 `[stream.rule.request_timing]`：

| 字段 | 必填 | 含义 |
| --- | --- | --- |
| `dedup` | 是 | 值表达式数组；各项与原请求去重键组成、类型、顺序一致，按 §4.5 作 SHA-256 |
| `duration_ms` | 是 | 正整数毫秒，不超过 2⁶³−1；单次请求从发出到输出结束，不能用整轮或工具时间替代 |
| `first_token_ms` | 否 | 可选整数毫秒，0 至本次总耗时（含端点） |

计时来源以（插件、数据流、文件）独立于普通用量识别，使用完整、稳定的文件快照；成功读取后才作为一个事务替换该计时流对应文件的计时元数据。同一个文件可由不同数据流读取，不共享进度。SQLite 全量查询；JSONL 从文件开头读取且须读到完整末行。查询或读取失败、数据库被锁、不完整尾行、文件在读取期间变化或快照其他不稳定情形均保留上次成功来源，不撤销来源或推进计时读取状态，等待重试；成功快照中缺失的键移除该文件的候选来源，文件自然消失不清除历史值。计时来源独立重扫，先取得计时或先取得用量均可正确补录；只关联同插件同去重键的现有唯一请求，不因此插入新用量记录。原生已提供的计时优先，独立计时仅补缺失字段；已有原生总时长但没有首字时，仅在独立候选总时长与原生值严格相等时补首字；多个候选来源一致才使用，同来源内重复键的不同计时也视为冲突，不能由其他候选来源掩盖，冲突时不猜。不得改变用量、计费状态、价格、金额、请求数或去重结果。

## 6. 额度接入

### 6.1 `[quota]`

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `hosts` | 是 | 本体 HTTP 请求允许访问的主机名数组；仅使用本机程序时写 `[]` |
| `account` | 是 | `auto`：不需要用户输入；有凭据声明时须存在凭据；已启用且不需凭据声明的本机查询插件可生成唯一账户。安装探测或手动启用不等于已登录，登录状态由客户端自己判断；`manual`：用户按 `[[input]]` 添加账户，可添加多个 |
| `refresh_secs` | 否 | 建议刷新间隔，缺省 300，最小 60；用户可在设置中改 |
| `[[quota.request]]` | 与下一项至少一项 | HTTP 请求，见 §6.2 |
| `[[quota.command]]` | 与上一项至少一项 | 本机只读查询，见 §6.2.1 |
| `[[quota.error]]` | 否 | 错误规则，见 §6.3 |
| `[quota.report]` | 是 | 响应到标准额度报告的映射，见 §7 |

只有被动额度、没有主动查询的插件不写 `[quota]`，自动账户由被动额度产生。

### 6.1.1 可选的 `[[quota.group]]`

每项 `name` 是与窗口 `group` 精确匹配的非空名称，同一清单内唯一；`order` 为显示顺序，`default_visible` 布尔值控制缺省显示（缺省 true）；默认隐藏时提供 `toggle_label` 作为账户开关文案。`badge_plugin` 可选，引用另一个插件的图标。未声明的分组仍按既有方式展示；无声明不改变旧清单行为。可见组只在同账户内排序；按剩余比例时使用本账户可见组内最紧窗口，无可见窗口不生成伪零值。概览、面板、托盘摘要和提醒使用同一可见集合；隐藏不删除原始快照。

### 6.2 `[[quota.request]]`

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `id` | 是 | 请求标识，映射中用 `{ response = "<id>", path = … }` 引用其响应 |
| `method` | 是 | `GET` 或 `POST` |
| `url` | 是 | URL 模板；`url` 类型输入只能出现在开头（§3.3） |
| `query` | 否 | `{ 名 = 模板 }`，代入后按 URL 编码追加为查询参数 |
| `headers` | 否 | `{ 名 = 模板 }` |
| `body` | 否 | TOML 表，代入后序列化为 JSON 请求体，自动加 `Content-Type: application/json`；模板只能出现在字符串值中，代入结果为 JSON 字符串 |

`query` 与 `headers` 的值也可写成 `{ value = 模板, if_input = "<输入 id>" }`：该可选输入填写时才发送此项。

- 模板中可用 `{{input.<id>}}`、`{{cred.<id>.<字段>}}`、`{{response.<请求 id>:<JSON Pointer>}}`（引用**更早**请求的响应字段，如先查项目 id 再查额度）；引用不存在的输入或凭据时不发请求，报 `credential_missing`，引用不存在的响应字段时报 `bad_response`。
- 多个请求按书写顺序依次发送；任一请求失败即停止，按 §6.3 报告。
- 代入规则：非 `url` 类型的输入出现在 URL 主机部分时（如可选站点）按原值代入、不做 URL 编码，值只允许 `[a-z0-9.-]`，否则报 `bad_input`，代入后的主机仍须在 `hosts` 中；路径与 `query` 中的值按 URL 编码；请求头中原样写入，代入结果含 CR、LF 或其他控制字符时不发请求，报 `bad_input`；`body` 中的值作为 JSON 字符串写入。
- `headers`、`query` 中引用了未填写的可选输入的项不发送；`url`、`body` 引用可选输入时校验失败。
- 响应须为 JSON，大小不超过 1 MiB；超时 10 秒。

#### 6.2.1 `[[quota.command]]`：本机只读查询

| 字段 | 说明 |
| --- | --- |
| `id` | 来源标识；与本插件所有 HTTP 请求和本机查询共用命名空间，不可重复 |
| `program` | 非空程序名，经 PATH 中的绝对目录查找，不从当前目录启动；只支持本机可执行文件，不接受脚本代理。不得写路径、路径分隔符或模板 |
| `args` | 固定字符串数组；逐项原样传入，不接受模板、账户输入或响应字段插值 |

这里只能选择本体支持的精确 `(program, args)` 只读查询组合；清单不能自行增加受信任的程序或参数。先按数组顺序完成 HTTP 请求，再按数组顺序执行本机查询；失败即停止。HTTP 模板不能引用尚未执行的查询。成功时用 `{ response = "<id>", path = "/字段" }` 读取 stdout 的 JSON，交给 §6.3 的响应体规则和 §7 的报告映射。两类来源共用账户刷新计划（自动最短 60 秒、手动最短 5 秒）；分组不产生额外查询。

### 6.3 `[[quota.error]]`

按顺序比对，第一条成立的规则决定错误种类：

| 字段 | 说明 |
| --- | --- |
| `request` | 适用的请求 id；省略表示全部 |
| `status` | HTTP 状态码数组 |
| `when` | 对响应 JSON 的条件数组（写法同 §4.3），用于“HTTP 200 但响应体表示失败”的接口 |
| `kind` | 错误种类，见 §7.3 |
| `message` | 可选，错误说明的值表达式 |

没有规则成立时：HTTP 的 401、403 为 `credential_rejected`，429 为 `rate_limited`，其他非 2xx 为 `http_status`。本机查询没有 HTTP 状态码：带 `status` 的规则不匹配；用 `request` 与 `when` 检查成功运行后的 JSON。程序规则不把响应字段写进持久化错误说明。

### 6.4 主机与安全

- 只允许 HTTPS。`url` 类型输入填写的 `http://` 地址允许使用，但该账户在界面上标注“未加密”。明文请求不经环境变量配置的代理。
- `hosts` 每项是主机名（不区分大小写；不含协议与路径；不允许通配符与 IP 字面量），可附端口写成 `host:port`；未写端口时只允许 443。
- 请求 URL 的主机必须在 `hosts` 中，或等于本账户 `url` 类型输入的主机与端口（可为 IP 与本机地址）；否则不发送，报 `host_not_allowed`。
- 有 `url` 类型输入的插件可写 `hosts = []`，此时只能访问该输入的主机。不以 `url` 输入开头的 `url` 模板必须以 `https://` 开头（校验）。
- 含 `{{cred.*}}` 的请求只能发往 `hosts` 中的主机（§3.4）。
- 重定向只跟随到同一主机与端口，不得从 `https` 降为 `http`，最多 3 次。
- 本体不记录请求头与请求体；错误信息中的凭据与密钥脱敏。
- 本机查询不经 shell；stdin 为空，只继承本体的进程环境，不向程序传入额外环境变量。Windows 使用 `CREATE_NO_WINDOW`。30 秒超时后终止直接子进程；stdout 上限为 1 MiB，成功输出必须是 JSON。stderr 只检查开头最多 256 字节是否含诊断内容，产生不含原文的错误摘要；其余丢弃。stdout 与 stderr 原文均不入库、不写日志。
- 程序通过自己的登录态完成查询。进程运行在用户权限下，其网络行为不由本体控制，HTTP 的 `hosts` 规则不适用；仅安装和授权可信来源。

## 7. 标准额度报告（v1）

### 7.1 `[quota.report]`

| 字段 | 说明 |
| --- | --- |
| `plan` | 可选，套餐名的值表达式 |
| `[[quota.report.window]]` | 额度窗口映射，见 §7.2 |
| `[[quota.report.balance]]` | 余额映射，见 §7.2 |

窗口与余额至少有一项；同一份报告中窗口或余额的 `id` 重复时报 `bad_response`。数量随响应变化时，在映射项中写 `each = { response = "<id>", path = "/数组或对象" }`，本体对每个元素（对象则每个键值对）生成一项，该项内用 `{ item = "/字段" }`、`{ key = true }` 取值；`each` 可加 `where = [条件…]`（条件写法同 §4.3，`path` 相对元素）只保留满足条件的元素。映射项写 `optional = true` 时，取不到值则省略该项；否则报 `bad_response`。

### 7.2 字段

映射项的字符串字段（`id`、`group`、`label`、`unit`、`currency`）可写字符串字面量或值表达式；数值与时间字段写值表达式。

窗口：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `id` | 字符串 | 是 | 插件内稳定的窗口标识；`each` 时写成表达式 |
| `label` | 字符串 | 否 | 显示名；缺省由窗口长度生成（如 `5h`、`7d`） |
| `used_percent` | 十进制 | 二选一 | 已用百分比；大于 100 按 100 计，小于 0 报 `bad_response` |
| `used`、`limit` | 十进制 | 二选一 | 已用量与上限，本体计算比例；`limit` ≤ 0 或 `used` < 0 报 `bad_response`，`used` 超过 `limit` 时比例按 100% 计；比例换算为百万分比（`used_ppm`）时只做一次舍入，取整方式同 [pricing.md](pricing.md) 的整数运算（四舍六入五成双），`used_percent` 同样 |
| `unit` | 字符串 | 否 | `percent`（缺省）、`tokens`、`requests`、`credits`、`money` |
| `currency` | 字符串 | `money` 必填 | `USD` 或 `CNY`；其他值报 `bad_response` |
| `group` | 字符串 | 否 | 仅主动窗口可声明。值为组名，可写字面量或值表达式；已声明但取不到组名、组名为空串或仅含空白时，整次查询报 `bad_response`。同一账户内同组窗口归入同一行；未声明时保留原账户行。`id` 仍须在整份报告内唯一，不因分组而放宽 |
| `window_minutes` | 整数 | 否 | 窗口长度 |
| `resets_at` | 时间 | 否 | 回满时间 |

余额：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `id` | 字符串 | 是 | — |
| `label` | 字符串 | 否 | — |
| `amount` | 十进制 | 是 | 剩余量 |
| `total` | 十进制 | 否 | 总量 |
| `unit` | 字符串 | 否 | `money`（缺省）、`credits`、`tokens`、`requests` |
| `currency` | 字符串 | `money` 必填 | `USD` 或 `CNY`；其他值报 `bad_response` |

对于「组数组 → 组内窗口数组」的响应，两种周期分别声明窗口映射：`each` 指向同一组数组，`group = { item = "/name" }` 取组名。例如 `id = { find = { item = "/buckets" }, where = [{ path = "/window", eq = "5h" }], value = "/id" }` 取当前组 5 小时窗口的标识。不要按数组位置判断周期。若上游提供剩余比例，已用百分比为 `(1 − 剩余比例) × 100`。可选的 `resets_at` 缺失不等于窗口不存在，也不能据此推断回满时间。

### 7.3 错误种类

| 种类 | 含义 |
| --- | --- |
| `credential_missing` | 凭据文件或输入缺失 |
| `credential_expired` | 凭据已过期（§3.4） |
| `credential_rejected` | 服务端拒绝凭据 |
| `rate_limited` | 请求过于频繁 |
| `host_not_allowed` | 请求主机不在允许范围 |
| `network` | 连接失败或超时 |
| `http_status` | 其他非 2xx 状态 |
| `rejected` | 服务端以响应体表示失败 |
| `bad_input` | 输入或凭据的值不合法（如含控制字符），请求未发出 |
| `bad_response` | 输出非 JSON 或超过 1 MiB、映射取不到必需值、`id` 重复或币种不支持 |
| `program_missing` | 在 PATH 中未找到声明的程序 |
| `program_failed` | 程序无法启动、超过 30 秒或退出码非零；不归类为 HTTP 网络错误 |

## 8. 值表达式

用量接入与额度接入共用。

| 写法 | 结果 |
| --- | --- |
| `{ path = "/a/b" }` | 当前记录中 JSON Pointer（RFC 6901）指向的值 |
| `{ ctx = "名" }` | 上下文变量（用量接入） |
| `{ file = "stem" }` | 当前文件信息：`path`、`rel`（相对根目录，分隔符一律为 `/`）、`name`、`stem`、`parent`（所在目录的完整路径）（用量接入） |
| `{ response = "<来源 id>", path = "/a" }` | 指定 HTTP 请求的 JSON 响应或指定本机程序 stdout 的 JSON 字段（额度接入） |
| `{ item = "/a" }` | `each` 当前元素的字段；元素本身用 `{ item = "" }` |
| `{ key = true }` | `each` 遍历对象时当前键名 |
| `{ input = "<id>" }` | 账户输入值（额度接入；`secret` 类型不可用于表达式，只能用于模板） |
| `{ const = 值 }` | 常量 |
| `{ first = [表达式, …] }` | 第一个存在且非 `null` 的值 |
| `{ max = [表达式, …] }` | 存在的值中的最大数；全部不存在时结果不存在 |
| `{ sum = [表达式, …] }`、`{ sub = [a, b] }` | 加、减；任一项不存在（且未配 `default`）时结果不存在；用于 token 时结果为负则该记录解析失败 |
| `{ elapsed = [开始, 结束] }` | 两个时间之差的毫秒整数（结束减开始）；两项都须带 `time`，可用 `path` 或 `ctx`；任一项不存在，或结束早于开始时，结果不存在。需要跨记录计时的日志，用 `set` 把开始记录的时间戳原值存入上下文，再在后续记录中取用。可加 `key = 表达式`（请求标识，字符串或数字）：连续多条标识相同的记录沿用该标识首次出现时的开始时间；标识变化后，若开始时间与上一个标识取用的开始时间相同（其间没有新的开始记录），结果不存在；标识取不到值时结果不存在。带 `key` 时按位置保存状态，求值与保存规则同 `delta`，同样不得用在 `each` 内（校验失败） |
| `{ mul = [a, b] }`、`{ div = [a, b] }` | 十进制乘、除（单位换算，如站点以 500000 单位为 1 美元、费用以 10⁻¹⁰ 美元为单位）；结果保留 9 位小数，四舍六入五成双；除数为 0 时该记录解析失败 |
| `{ delta = 表达式 }` | 本位置上一次求得的值与本次之差（首次为本次值），用于只记录累计值的日志。基准按位置区分（数据流、规则序号、字段名、该 `delta` 在字段表达式中的路径），各位置独立，随上下文保存；同一记录中同一位置只求值一次。本次值为负数时该记录解析失败，基准不变；本次小于上次（且非负）时视为计数重置，结果为本次值；本次取不到值时结果不存在，基准不变。所在规则执行时总会求值以更新基准，不受 `first` 短路影响。不得用在 `each` 内（校验失败） |
| `{ find = { path = "/数组" }, where = [条件…], value = "/字段" }` | 数组中第一个满足条件的元素的字段（条件 `path` 相对元素）；没有满足的元素视为不存在 |
| `{ map = 表达式, table = { 原值 = 新值, … } }` | 查表转换，表中没有时视为不存在（可配 `default`） |
| `{ concat = [表达式, …] }` | 字符串拼接，数字按十进制转换；任一项不存在时结果不存在 |
| `{ regex = 表达式, pattern = "…", group = 1 }` | 正则捕获组，`group` 缺省 0（整个匹配）；不匹配视为不存在 |
| `{ raw_hash = true }` | 当前记录原文的 SHA-256 十六进制串（原文：`jsonl` 为该行原始字节，不含换行；`json` 数组元素与 `sqlite` 行为其规范 JSON 序列化，键按字典序、无空白），仅在记录没有任何稳定标识时用作 `dedup` 的组成部分 |

任一表达式可附加：

| 附加键 | 说明 |
| --- | --- |
| `unless = { item = "/字段", eq = 1 }` | 可选的当前元素取值条件。该字段精确等于所给数值时省略本表达式结果；否则按原表达式取值。比较原值，不比较已四舍五入的显示值 |
| `default` | 值不存在或为 `null` 时使用的常量 |
| `time` | 解析为时间：`rfc3339`、`unix_s`、`unix_ms` |
| `as` | 类型转换：`int`（接受整数、整数字符串与小数部分为 0 的数）、`decimal`（接受数字与数字字符串）、`string`、`fraction_ppm`（只用于主动额度窗口的 `used_percent` 表达式） |

类型规则：未写 `as` 时，整数字段只接受 JSON 整数，十进制字段接受 JSON 数字与数字字符串（最多 9 位小数），字符串字段只接受 JSON 字符串；不带 `default` 的可选字段取不到值时视为未提供，必填字段取不到值则失败。

补充规则：

- `first`、`max`、`sum`、`concat` 的数组不得为空（校验失败）。
- `as` 与 `time` 不得同时出现（校验失败）。
- `as = "fraction_ppm"`：接受 0 到 1（含）的数字并一次性舍入到整数 ppm，同距取偶；不改变 `decimal` 的小数位与计价规则。剩余比例可按 `(1000000 - remaining_ppm) / 10000` 换算为 `used_percent`。
- `as = "string"`：字符串原样；JSON 数字按十进制最短形式转为字符串；其他类型（布尔、数组、对象、`null`）使该记录解析失败。
- `delta` 的子表达式取不到值时结果不存在；取到的值类型不符时该记录解析失败，不因 `first` 短路而放过。
- 清单中的 TOML 浮点数不得出现在任何表达式里（`const`、`default`、`map` 的 `table` 值，校验失败）：浮点数的精度无法保证。十进制常量写成字符串（如 `"0.000002"`），算术运算（`sum`、`sub`、`mul`、`div`、`max`）的操作数接受数字字符串。整数常量写成 TOML 整数。

## 9. 测试样本与工具

### 9.1 用量样本 `fixtures/usage/<用例>/`

- `root/` 模拟一个根目录，按 `globs` 摆放样本文件；插件的根目录候选写了 `id` 时改用 `roots/<id>/`。`sqlite` 输入的样本就是数据库文件本身，内容按 §9.3 虚构。
- `expected.jsonl`：引擎去重前的原始输出，每行一条，顺序与输出一致；每行是 JSON 对象，键为 §5 字段名（只写有值的字段）加 `on_duplicate`，`timestamp` 写 RFC 3339 UTC，`dedup` 写各组成部分的原文数组。
- `expected-final.jsonl`：按去重策略合并后的最终记录，按（`timestamp`、`dedup`）排序。测试工具两种期望都比对。
- 会话命名样本（内置插件在 `fixtures/usage/titles/`）另写 `expected-session-info.jsonl`：截至本步持久化的会话信息，每个会话一行。`session` 必填，`title`、`prompt`、`parent` 仅在有值时写字符串；`prompt` 为 §5.2 的短名。不写插件标识或时间，按 `session` 排序比对。只有元数据的步骤，`expected.jsonl` 不增加用量记录。样本中的名称与短名须虚构。
- 有被动额度时另附 `expected-quota.jsonl`，每行 `{ "at": 时间, "windows": [...] }`；`at` 写 RFC 3339 UTC，`windows` 每项键为 §7.2 窗口的标准字段（`id`、`label`、`used_ppm` 整数、`used`、`limit` 写十进制字符串、`unit`、`window_minutes`、`resets_at` 写 RFC 3339 UTC；`unit` 为 `money` 时另写 `currency`），只写有值的字段，按引擎输出顺序。
- 增量用例：用 `step-1/`、`step-2/` … 代替用例目录的顶层内容，每步各含 `root/`（或 `roots/`）、`expected.jsonl` 与 `expected-final.jsonl`；后一步是前一步的延续（追加、改写或截断）。`expected.jsonl` 只列该步的原始输出，`expected-final.jsonl` 列截至该步的全部最终记录。

### 9.2 额度样本 `fixtures/quota/<用例>/`

| 文件 | 内容 |
| --- | --- |
| `case.toml` | `now`（固定当前时间，用于过期判断）；`[inputs]` 账户输入值（密钥用虚构值）；`[env]` 环境变量；`[[response]]`：`request`、`status`、`file`（响应体文件） |
| `root/` 或 `roots/<id>/` | 需要时放凭据文件样本（虚构令牌） |
| `vars/<变量名>/` | `path` 类凭据的路径模板变量映射到这里，如 `{home}` → `vars/home/` |
| `expected-requests.jsonl` | 仅记录 HTTP，只有本机查询时留空。期望发出的请求：方法、URL、请求头、请求体；密钥位置写 `<secret:输入 id>` 或 `<cred:凭据 id.字段>` |
| `expected.json` | 期望的标准额度报告，或 `{ "error": "<种类>" }` |

`case.toml` 可增加 `[[command]]` 替身：`id` 对应已声明的本机查询，`file` 指向用例目录内的原始 stdout 字节（不要求样本本身为合法 JSON），或用 `error = "program_missing"` / `"program_failed"` 模拟启动和执行错误。`file` 与 `error` 二选一。运行样本时不启动本机客户端，也不需要真实登录或网络。`expected.json` 按同一标准报告比对；分组窗口另写 `group`。使用程序查询多组窗口的内置插件，至少覆盖多组多窗口、回满时间缺失、程序缺失、非 JSON 输出四种情形。

### 9.3 覆盖要求

内置插件至少覆盖：每条规则命中一次、重复记录、可选字段缺失、应被跳过的记录、一次增量续读；额度接入的成功响应、凭据缺失、凭据过期（有 `expires_at` 时）、凭据被拒、每条 `[[quota.error]]`。

样本必须虚构：对话正文、工具输出、用户名、令牌一律替换为占位内容，只保留结构与用量字段。

### 9.4 工具

开发用控制台程序 `pikatok-report`：

| 命令 | 作用 |
| --- | --- |
| `pikatok-report plugin check <目录>` | 校验清单：字段、表达式、正则、SQL 只读性、凭据字段、主机、`api_version`、内嵌价格表 |
| `pikatok-report plugin test <目录>` | 运行全部样本，逐条比对，失败时输出差异 |
| `pikatok-report plugin run <目录> --usage [--root <路径>]` | 对本机真实目录只读运行，输出前 N 条标准记录与解析失败统计，不写数据库 |
| `pikatok-report plugin run <目录> --quota [--input 名=值 …]` | 真实发起一次额度查询，输出标准额度报告；密钥类输入从环境变量读取，不写在命令行 |

仓库提供由本体类型生成的 `plugins/plugin.schema.json`，编辑器可据此校验与补全（在 `plugin.toml` 首行写 `#:schema ../plugin.schema.json`）。

## 10. 示例

### 10.1 用量接入：虚构 Agent 客户端

日志为 JSONL：先有一行会话头，之后每次请求一行用量；输入包含缓存命中。

```toml
#:schema ../plugin.schema.json
[plugin]
api_version = 1
id = "example-agent"
name = "Example Agent"
version = "1.0.0"
kind = "agent"
homepage = "https://example.com/agent"

[[root]]
env = "EXAMPLE_AGENT_HOME"
exclusive = true

[[root]]
path = "{home}/.example-agent"

[[stream]]
id = "sessions"
globs = ["sessions/**/*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "session_start" }]
set = { session = { path = "/session_id" }, cwd = { path = "/cwd" } }

[[stream.rule]]
when = [
  { path = "/kind", eq = "usage" },
  { any = [{ path = "/usage/prompt_tokens", gt = 0 }, { path = "/usage/completion_tokens", gt = 0 }] },
]
emit.timestamp = { path = "/ts", time = "rfc3339" }
emit.model = { path = "/model" }
emit.dedup = [{ ctx = "session" }, { path = "/request_id" }]
emit.input = { sub = [{ path = "/usage/prompt_tokens" }, { path = "/usage/cached_tokens", default = 0 }] }
emit.cache_read = { path = "/usage/cached_tokens", default = 0 }
emit.output = { path = "/usage/completion_tokens" }
emit.reasoning = { path = "/usage/reasoning_tokens", default = 0 }
emit.session = { ctx = "session" }
emit.cwd = { ctx = "cwd" }
emit.provider = { const = "openai" }
```

### 10.2 额度接入：虚构平台余额

```toml
#:schema ../plugin.schema.json
[plugin]
api_version = 1
id = "example-cloud"
name = "Example Cloud"
version = "1.0.0"
kind = "service"

[[input]]
id = "api_key"
label = "API 密钥"
type = "secret"

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "balance"
method = "GET"
url = "https://api.example.com/v1/balance"
headers = { Authorization = "Bearer {{input.api_key}}" }

[[quota.error]]
request = "balance"
when = [{ path = "/ok", eq = false }]
kind = "rejected"
message = { path = "/error" }

[[quota.report.balance]]
id = "main"
amount = { response = "balance", path = "/data/remaining" }
total = { response = "balance", path = "/data/granted" }
currency = { response = "balance", path = "/data/currency" }
```

### 10.3 额度接入：复用客户端登录凭据

```toml
#:schema ../plugin.schema.json
[plugin]
api_version = 1
id = "example-login"
name = "Example Agent Login"
version = "1.0.0"
kind = "agent"

[[root]]
env = "EXAMPLE_AGENT_HOME"
exclusive = true

[[root]]
path = "{home}/.example-agent"

[[credential]]
id = "login"
from = [
  { root_file = "auth.json", os = "windows" },
  { root_file = "auth.json", os = "linux" },
  { keychain_service = "Example Agent", os = "macos" },
]
format = "json"
fields = { token = "/access_token", account = "/account_id" }
expires_at = { path = "/expires_at", time = "unix_ms" }

[quota]
hosts = ["api.example.com"]
account = "auto"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/subscription/usage"
headers = { Authorization = "Bearer {{cred.login.token}}", X-Account = "{{cred.login.account}}" }

[quota.report]
plan = { response = "usage", path = "/plan" }

[[quota.report.window]]
each = { response = "usage", path = "/windows" }
id = { item = "/name" }
used_percent = { item = "/used_percent" }
window_minutes = { item = "/minutes" }
resets_at = { item = "/reset_at", time = "rfc3339" }
```

### 10.4 可选的 `[[pricing.source]]`

声明公开匿名的定价来源，不产生用量、额度或账户请求。每项包括：

| 字段 | 语义 |
| --- | --- |
| `id`、`url`、`provider`、`first_party` | 本清单内唯一来源标识、固定 HTTPS 地址、报价方标识、是否原厂。是否原厂只影响来源先后（[pricing.md](pricing.md) §8.1），不限制可匹配的请求 |
| `format`、`rows` | `json` 用 JSON Pointer 找行；`table` 将 Markdown 或 HTML 表统一为表头、行与小节；`regex` 以命名捕获组取内嵌数据。只解释字段，不执行页面脚本 |
| `fields`、`unit` | 字段映射：模型、输入输出、缓存、层级和输入/输出边界。JSON 行内使用指针，表格用列名或小节，正则用捕获组名；`per_token` 或 `per_million`，按十进制文本精确归一为 USD/百万 token |
| `effective_from` | 可选。用 JSON Pointer、表头、正则命名捕获或 `=字面量` 指定各报价行的生效日期或时刻，格式与价格行 `from` 相同，可声明过去或将来生效。已配置却缺值或格式无效时，本次来源获取失败，保留上次成功结果；不退回观察时间。未配置时按 [pricing.md](pricing.md) §8.1 的首次起点或获取开始时刻处理 |
| `filters`、`exclude` | 用正则筛选行。JSON 可用 `@keys` 检查当前对象的任一直属键名（值为 null 仍算存在），或用 `@keys_except:字段一,字段二` 跳过指定的精确键名；不会检查嵌套键或字段值 |
| `required_headers`、`required_models` | 可选的预期表头、模型集合。声明的条件全部满足才接受整批；无有效报价、结构变化或输入超限均报该来源失败，保留上次结果 |
| `series` | 在一个来源内声明多套 `{fields, filters, exclude}`，共用请求与来源级过滤；每组字段覆盖同名字段，其余继承来源定义 |
| `basis`、`provider_map` | 默认计档量为 `prompt_total`，也可声明 `input_only`；按 `fields.provider` 得到的上游原值映射为 `{provider, first_party}`，未列出的上游不采用 |
| `model_rewrites`、`aliases` | 先依声明顺序对小写模型名应用 `{pattern, replacement}`，再用 `aliases` 将来源中的名称映射为标准模型 id |
| `transpose`、`fill`、`payload` | 转置表可按列读取型号；普通表的 `fill` 只在指定列向后填补空格。`payload` 以正则的命名捕获 `payload` 取内嵌文本，再按所选格式解析 |
| `max_bytes`、`redirect_hosts` | 可缩小单来源的解压后字节上限；跳转到不同主机前须在此列出允许的目标主机 |
| `schedule` | 内联时段表 `{id, utc_offset_minutes, peak, holidays?, source_url, checked}`，字段约束与 [pricing.md](pricing.md) §4.3、§8 一致 |

`fields` 除 `model`、`name`、`provider`、`service_tier`、`prompt_max`、`output_max` 和五种单价外，可按相同选择器分别给 `off_peak_input`、`off_peak_output`、`off_peak_cache_read`、`off_peak_cache_write_5m`、`off_peak_cache_write_1h`。只为确有谷价映射的系列使用来源时段，其余系列仍是全天价。原单价为峰价；若接口基础价其实是谷价，须将基础价与高峰覆盖显式映射到正确方向。

`=字面量` 取常量。JSON 可按结构选取 `@key`、`@parent`；普通表支持 `@section`、`@row`、从 1 编号的 `@1` 等列。普通表的 `@next:列名` 只取**同表紧邻下一数据行**的对应原值，不能跨表或套用 `fill`；字段映射、筛选都可用。并排峰谷行应同时核对表头、行顺序及所需的标识列，不要假设任意下一行都是同一型号的谷价。字段映射缺失不是零。

同地址、相同解析规则只请求一次。固定来源及内置插件来源不依赖对应客户端启用；用户插件必须已启用且获准，授权变化前不发请求。初始和重定向目标主机都须明确列入允许访问范围，逐跳检查；仅匿名 HTTPS GET，不带凭据、Cookie、用户输入、账本或设备信息。超时与解压后字节上限在后台执行，条件请求 304 或内容哈希未变时跳过解析。定价主机列入开发者出站主机。增量内容均为可选，API 版本保持 1。

### 10.5 插件专属计价时段

清单中的 `prices_json` 与内置和用户覆盖是同一种 JSON：可有顶层 `schedules`，价格行可有成对的 `schedule` 引用和 `off_peak` 对象，详见 [pricing.md](pricing.md) §8。联网来源用 §10.4 内联时段。若实际服务商不采用基础模型的时窗，可另声明 `[[pricing.schedule]]`，只作用于本插件的匹配记录，例如：

```toml
[[pricing.schedule]]
models = ["example-pro*"]
provider = "example"   # 可省略，此时不限定服务商
utc_offset_minutes = 480
peak = [{ days = [1,2,3,4,5], start = "09:00", end = "18:00" }]
holidays = "cn"        # 可省略，此时只看星期与时间
off_peak_percent = 50  # 空闲分项价 = 原峰价 × 50%
```

若全天一价，保留 `models` 和可选 `provider`，仅写 `flat = true`，不能与时窗、节假日或折扣比例混用。软件专属规则不把转售报价格式提升为原厂报价，也不会使未知模型凭空产生单价。

### 10.6 内部名称映射

客户端在日志中使用自创的内部名称、从名称看不出模型时，用 `[[pricing.model_map]]` 对应到标准模型。可选，只作用于本插件的记录：

```toml
[[pricing.model_map]]
name = "internal-fast"        # 日志中的名称，不区分大小写
model = "example-flash-2"     # 标准模型 id
from = "2026-12-01T00:00:00+08:00"   # 可选，格式同价格行 from；缺省为不限

[[pricing.model_map]]
pattern = "^custom:(.+)$"     # 与 name 二选一；model 可引用捕获组
model = "$1"
```

- 同一 `name` 可写多项，按请求时刻取 `from` 最近的一项，用于名称换指新模型；最早一项之前的请求不套用映射。
- 映射结果按 [pricing.md](pricing.md) §8.2 第 2 步及以后的步骤查找价格，不再次套用映射。
- 映射不改变界面显示的模型名，也不需要单价；名称能按 §8.2 自动匹配时不写映射。

## 11. 版本与兼容

- `api_version` 是插件接口的主版本，覆盖本文件规定的全部内容：清单结构、标准用量记录、标准额度报告、表达式、文件格式、错误种类。
- 同一主版本内只做**向后兼容**的扩展：新增可选字段、表达式、格式、错误种类。用到新能力的插件将 `min_app` 写为首个支持该能力的本体发行版本。这是作者约定，清单校验不按能力推断或强制填写该字段；已声明的最低版本仍是加载门槛。
- `[[root]]` 的 `toml_file`、`relative_to` 是向后兼容的可选扩展，`api_version` 仍为 `1`。未写新字段的清单保持原访问与用量摘要。
- 凭据 `from` 候选的 `exclude_roots` 是可选扩展，`api_version` 仍为 `1`。旧清单的访问与用量摘要不变；修改凭据排除范围会改变访问摘要，须重新授权，但不改变用量摘要。
- `[plugin].first_token_estimated` 为向后兼容的展示标记，使用新键的清单声明 `min_app = "0.1.1"`，`api_version` 仍为 `1`。标记不进入 `usage_digest`、`dedup_digest`，不逐条入库，单独修改标记不重读或清理历史用量。
- 独立计时流及 §4.2 受限 Protobuf 查询函数为向后兼容扩展，`api_version` 保持 `1`；使用该能力的插件以 `min_app = "0.1.1"` 声明最低本体版本。独立计时流与其专属根不进入 `usage_digest`、`dedup_digest`，不触发原用量重读；旧清单摘要不变。独立计时摘要按各计时流及其实际适用的根声明计算，变化时独立重扫，根与查询的访问声明仍正常进入授权摘要。
- `[stream.rule.session_info]` 是可选扩展，`api_version` 保持 `1`；独立发布的插件如依赖此输出，应以 `min_app` 声明支持它的最低本体版本。已有 `emit.session_title` 的含义不变。
- `[[quota.command]]`、主动窗口的 `group`、比例换算 `fraction_ppm` 及错误种类 `program_missing`、`program_failed` 均属向后兼容扩展，`api_version` 仍为 `1`。上述最低版本约定同样适用于内置插件；旧宿主不因插件为内置而绕过版本门禁。
- 删除或改变已有内容的含义属于不兼容变更：`api_version` 加 1，本规范、全部内置插件及其样本、`plugin.schema.json` 在同一次改动中更新。
- 本体只加载与自身 `api_version` 相同的插件；不同的插件不启用，设置页提示“需要适配 api_version N”。
- 插件的用量部分（`[[root]]`、`[[stream]]`）变化后，本体只删除该插件仍存在且位于其当前根目录内的文件产生的记录，并从头重读。当前根目录之外的文件按已消失处理，即使磁盘文件仍在。已消失文件的记录保留；但 `dedup`、`on_duplicate`、`document_context` 或规则的 `set` 变化时一并删除（只被 `emit.effort` 直接读取的上下文不计入去重摘要；只供 `emit.duration_ms`、`emit.first_token_ms` 读取的上下文也不计入，含经由其他同类上下文间接读取的；被其他字段或条件引用的仍计入。只写入计时上下文、没有 `emit` 的规则同样不计入。没有使用这两个计时字段的清单，摘要算法保持不变），因为它们无法按新的去重键重算。因此修改 `dedup` 会丢失客户端已删除日志的历史，非必要不改。
- 新增或修改会话信息规则会触发对仍在当前根目录内的现存来源的重读，以给旧库补名。纯会话信息输出及其专用流、上下文不属于用量去重语义；不能仅因增加这些声明而清除已消失文件的用量历史。
- 需要新的通用能力时，先修改本规范并经确认，再实现；不为单个 Agent 或平台在本体中写特殊逻辑。

## 12. 给 AI 的适配步骤

### 12.1 用量接入

1. 查官方文档与本机目录，确认 Agent 把会话或用量写在哪里，记录环境变量覆盖方式与各平台缺省路径。
2. 取几份真实文件，找出：哪些记录携带 token 用量；模型、时间、会话、工作目录在哪；同一请求是否出现多次；文件是追加写、整体改写还是数据库。
3. 对照 §5.1 确认输入是否含缓存、输出是否含推理、缓存写入是否分时长。
4. 写 `plugin.toml`，选定 `format`、`dedup` 与 `on_duplicate`。
5. 根据真实字段结构重新编写完全虚构的记录（不得摘录真实对话、路径或账户），放入 `fixtures/usage/`，手写 `expected.jsonl`，补齐 §9.3 要求的用例。
6. 运行 `plugin check`、`plugin test` 至全部通过；再用 `plugin run --usage` 对本机真实目录只读运行，核对条数与总 token 是否与 Agent 自身的统计一致。

### 12.2 额度接入

1. 以官方文档为准确认 HTTP 接口的方法、URL、认证、响应与错误，或确认本体已支持的官方只读 CLI 查询组合、所需版本、JSON 结构与错误。记录来源链接与核实日期；只能找到非官方 HTTP 接口时在 `notes` 中注明。
2. 确认认证来源：HTTP 可由用户填写或复用客户端登录凭据；只取查询所需的访问令牌及过期时间，不取刷新令牌。官方 CLI 自行使用登录态时，不为本体额外声明凭据。
3. 按需写 `[[input]]` 或 `[[credential]]`，在 `[quota]` 下声明 HTTP 请求或受支持的本机查询、错误规则和报告映射；`hosts` 只列本体需要访问的主机。
4. 用虚构值写 `fixtures/quota/` 的成功与各类失败用例，补齐 §9.3。
5. 运行 `plugin check`、`plugin test` 至全部通过；再用 `plugin run --quota` 真实查询一次，与平台网页上显示的额度核对。

## 13. 语言插件

程序内置界面语言为简体中文，其他界面语言由 `kind = "language"` 的插件提供。

```toml
#:schema ../plugin.schema.json
[plugin]
api_version = 1
id = "lang-en"
name = "English"              # 该语言的自称，显示在语言选项中
version = "1.0.0"
kind = "language"

[language]
code = "en"

[language.messages]
"账本" = "Ledger"
"已导入 {} 个请求" = "{} requests imported"
"{}年{}月{}日" = "{0}-{1}-{2}"
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `code` | 是 | BCP 47 语言标签，匹配 `^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$`；不得为 `zh-CN` |
| `messages` | 是 | 键为程序内置的简体中文原文（含占位符），值为非空译文 |

- 语言插件与 `[language]` 段一一对应：`kind = "language"` 时必须有该段且不得有 `[[root]]`、`[[input]]`、`[[credential]]`、`[[stream]]`、`[quota]`；其他 `kind` 不得有该段。
- 占位符：`{}` 按出现顺序取参数，`{0}`、`{1}` 按序号取参数，字面花括号写作 `{{`、`}}`。译文引用的序号不得超出原文的占位符个数（`{}` 的个数同样不得超出），同一条译文不混用两种写法；原文键的占位符语法同样校验。`code` 与 `zh-CN` 的比较不区分大小写。
- 词条按原文整串匹配。没有词条的文字显示原文；多余的词条忽略。
- 覆盖范围：界面、托盘菜单与系统通知中由程序产生的文字，以及插件清单中的 `[[input]]` 的 `label`、额度窗口的 `label`、插件 `name`、`notice` 与 `[[user_env]]` 的 `clear_prompt`（同样按原文整串匹配）。清单校验原因、底层库与系统返回的错误详情、插件从响应中取出的文字保持原样。表达式拼装的标签匹配不到词条，内置插件在这类标签里不写需要翻译的文字。
- 设置依清单的 `kind` 而非插件 ID 区分语言包。加载成功的语言插件进入“语言包”分组，停用不改组；加载失败仍进入失败组。语言类型的能力标签为“语言包”。
- 语言插件的访问声明为空，加载、启停、同 id 覆盖与授权规则与其他插件相同（§2）。
- 语言插件没有测试样本：`plugin check` 校验清单，`plugin test` 对其只做同样的校验。内置语言插件由仓库测试保证覆盖程序的全部原文。
