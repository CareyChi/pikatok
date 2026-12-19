# 技术架构

## 1. 组成

pikatok 是单进程桌面程序。本体只实现通用功能；每个 Agent 客户端的用量接入与每个平台的额度查询都由声明式插件提供（[plugin-spec.md](plugin-spec.md)）。

| 部分 | 职责 |
| --- | --- |
| 插件框架（plugin） | 加载、校验、授权插件；路径模板与值表达式求值 |
| 用量引擎（ingest） | 按插件声明发现文件、监听变化、增量读取、执行记录规则，产出标准用量记录 |
| 额度引擎（quota） | 按插件声明读取凭据、发送请求、映射为标准额度报告；刷新计划 |
| 计价（pricing） | 加载价格表，按档位计算每条请求的费用 |
| 存储（store） | SQLite：请求、文件读取状态、额度快照、账户、插件状态、切换记录 |
| 切换（switch） | 读写 CLI 配置文件 |
| 界面（app） | 托盘、电量面板、主窗口；线程编排 |

本体中不出现任何具体客户端或平台的名称、路径、字段名与接口地址；它们只出现在 `plugins/` 下的插件清单里。

## 2. 技术栈

### 2.1 选型

| 用途 | 选择 | 理由 | 备选 |
| --- | --- | --- | --- |
| 语言 | Rust（版本见 `rust-toolchain.toml`） | 原生性能、发行包无需安装运行时 | — |
| 界面 | Slint 1.x，软件渲染（四个目标同一种，X01 选定，见 §2.3） | 声明式 `.slint` 标记便于实现自有视觉；无浏览器内核；ListView 自带虚拟化；软件渲染不依赖显卡驱动、体积与内存最小 | iced（技术验证不过时改用） |
| 界面语言 | `i-slint-core` 的外部翻译器接口（`tr` 特性）加载语言插件词条；版本固定为与 `slint` 相同的精确版本 | 运行时加载词条、切换即时生效；`slint` 内置的打包翻译只能编译期打入，gettext 方式在 Windows 上不生效。该接口属内部接口，升级 Slint 时重新核对 | — |
| 托盘与菜单 | Windows：`tray-icon` + `muda`；Linux：`ksni` 0.3，依赖声明 `default-features = false, features = ["async-io", "blocking"]`（StatusNotifierItem，经 D-Bus，不依赖 GTK 与 tokio） | 提供图标点击位置用于弹窗定位；Linux 不引入 GTK 以保持轻量 | Windows 直接调用 Win32 `Shell_NotifyIcon` |
| 数据库 | `rusqlite`（bundled），WAL 模式；也用于只读打开插件声明的 SQLite 来源 | 无服务、单文件 | — |
| 文件监听 | `notify` | 各平台原生事件，不轮询 | — |
| 文件匹配 | `globset` + `walkdir` | — | — |
| 压缩 | `zstd` | 读取压缩日志 | — |
| HTTP | `ureq` 3 + rustls | 同步客户端，体积小；不引入异步运行时 | — |
| JSON / TOML | `serde_json`、`toml`、`toml_edit`（保序改写） | — | — |
| 正则 | `regex`（RE2 语义，无回溯爆炸） | 插件中的正则来自外部，必须线性时间 | — |
| 清单结构描述 | `schemars` | 由清单类型生成 `plugin.schema.json` | — |
| 时间 | `jiff` | 时区与本地日界线计算 | — |
| 摘要 | `sha2` | 去重键、访问声明摘要 | — |
| 密钥 | `keyring` | Windows 凭据管理器、Linux Secret Service（D-Bus）；插件的 `keychain_service` 候选仅 macOS 生效（[plugin-spec.md](plugin-spec.md)），支持的平台上不会用到 | — |
| 通知 | Windows：`windows` crate 调用 WinRT toast；Linux：`notify-rust` 4.19（freedesktop 通知，D-Bus，默认特性即可，不启用 `d`） | — | — |
| 文件夹选择 | Windows：系统对话框；Linux：`ashpd` 0.14（xdg-desktop-portal 的 FileChooser，D-Bus），依赖声明 `default-features = false, features = ["async-io", "file_chooser"]`；`ashpd` 只有异步接口，用 `zbus::block_on` 驱动 | Linux 不引入 GTK 与 tokio | — |
| 线程通信 | `crossbeam-channel` | — | — |
| 错误类型 | 库 crate：`thiserror`；app 顶层：`anyhow` | 见 dev-core.md §1.1 | — |

不引入 tokio 等异步运行时，不内置脚本引擎：插件是声明式的，本体只需求值有限的表达式。Linux 上托盘、通知、文件夹选择所用的 D-Bus crate 同样不得引入 tokio 与 GTK（用其阻塞接口或轻量执行器），由 X01 核实。

平台相关代码（托盘、通知、开机启动、单实例、文件标识）集中在 app crate 的 `platform/` 模块，按 `cfg(target_os)` 分文件，其余代码不写平台分支。唯一例外：switch crate 在 Unix 上新建 CLI 配置文件与备份时把权限设为 0600（原文件存在时沿用其权限）。

### 2.2 Slint 许可

Slint 采用多重许可。本项目以 MIT 发布源码，二进制分发使用 Slint 的免版税许可（Royalty-free License），须在“关于”页显示 Slint 署名（`AboutSlint` 组件或等效标识）。X01 核对当时的许可条款，结论写入本节。

### 2.3 技术验证的放行条件

X01 在 Windows x64 上做最小原型并实测，同一原型在 CI 的四个目标上编译通过；下列 Windows 条目全部满足才沿用 §2.1，否则在本节记录原因并改用备选。Linux 条目不做实机验证，X01 只确认 Linux 所用 crate 能编译且满足依赖约束：

- Windows：托盘左键点击后，无边框弹窗出现在托盘图标旁（任务栏在下、上、左、右四种位置），失焦自动隐藏。
- Linux：托盘图标在支持 StatusNotifierItem 的桌面（KDE Plasma；GNOME 装 AppIndicator 扩展）出现；X11 下弹窗出现在点击位置旁，Wayland 下弹窗由合成器放置（§7.1）；失焦自动隐藏。
- 冷启动 ≤ 300 ms，空闲内存 ≤ 50 MB（[requirements.md](requirements.md) §4）。
- 窗口隐藏时 CPU 为 0。
- 高 DPI（150%、200%）下文字与线条清晰，多显示器坐标正确。
- 渲染后端选定：优先评估软件渲染（不依赖显卡驱动，四个目标行为一致，体积与内存最小），与 femtovg、skia 对比体积、内存与绘制耗时后定一种，四个目标使用同一种。

#### X01 结论（2026-12-07，Windows x64）

- 渲染后端：软件渲染。Release 原型可执行文件约 9.0 MiB；隐藏时工作集 22.2 MiB、窗口隐藏 10 秒内 CPU 时间增量为 0；首帧（进程启动到窗口首次绘制）5 次均值 425 ms（397–449 ms，测量时机器上有其他编译任务在运行）。
- 依赖约束（Linux）：`ksni`、`notify-rust`、`ashpd` 按 §2.1 的特性组合，在 x86_64 与 aarch64 的依赖树中均不含 tokio、gtk、gtk4、glib；musl 目标编译通过，gnu 目标因本机未装 target 未实测编译，由 CI 确认。`ksni` 的 `blocking` 必须与 `async-io` 同时开启，默认特性与单独 `blocking` 都不满足。
- Slint 许可：Royalty-free 2.0，须在“关于”页显示 `AboutSlint`（§2.2）。
- 未实测，改由后续任务补验：托盘左键点击后的弹窗位置、失焦隐藏、右键菜单（任务栏在上、左、右三个位置仅由弹窗位置纯函数的单元测试覆盖，不做实机，见 decisions.md D21、D27）；“冷启动到托盘图标出现 ≤ 300 ms”（原型测的是首帧，托盘图标出现更早，须在 U 系列首个托盘任务落地后实测）；高 DPI 与多显示器。任一项实测不过，按本节开头的放行条件改用备选。

## 3. 线程模型

| 线程 | 内容 | 与其他线程的关系 |
| --- | --- | --- |
| 界面线程 | Slint 事件循环、托盘事件 | 不做文件、网络与数据库写操作；只用只读连接做界面查询 |
| 用量线程 | `notify` 事件 → 去抖 500 ms → 按插件读取与求值 → 送写线程 | 首次导入由该线程调度有界读取工作线程，按文件与批次交给写线程 |
| 额度线程 | 按刷新计划执行额度插件，送写线程 | 同一时刻只执行一个请求序列 |
| 写线程 | 持有唯一写连接与计价函数，按批次执行写请求；新记录与去重替换、合并后的记录都在写入事务内计价 | 写完向界面线程发“数据已变化”信号（附插件、受影响日期） |

- 界面线程收到变化信号后只刷新受影响的视图，用 `slint::invoke_from_event_loop` 回到界面线程。
- 首次导入每批提交后发进度信号；界面在导入期间可操作。
- 界面查询超过 16 ms 的放到后台执行后回填模型（U 任务按需加，不预建线程池）。

扫描把目录发现与数据读取分开。数据源按物理根并发枚举并仅下探可匹配的目录分支；后台文件工作线程有界，逻辑核数减二后限制在 1–8。每文件保留自己的顺序上下文；写线程将连续的用量批次按记录数与时间窗口合并为单个事务，在事务内聚合日汇总并同步提交文件进度，导入期间放宽页缓存与自动检查点阈值并在结束时恢复执行一次被动检查点。导入期间保留界面依赖的二级索引，图表与表格可从已提交的批次查询，不等待整轮扫描结束。首个已提交的数据批次立即通知界面，后续汇总、图表与列表的导入通知每秒最多一次。进度只在还有未提交工作时显示，最终写入回执后撤下。从新到旧读取的插件（规则变化后的重读，以及首次出现日志的插件）在扫描前写入断点标记，全部成功后才写回正式摘要；中途退出或读取失败时标记保留，下次启动按同一去重次序续扫，结果与串行读取一致。

## 4. 代码布局

```
pikatok/
├── Cargo.toml              workspace
├── rust-toolchain.toml
├── crates/
│   ├── model/              标准用量记录、标准额度报告、金额等类型；无 IO
│   ├── plugin/             清单类型、校验、路径模板、表达式求值、加载与授权、schema 生成
│   ├── pricing/            价格表解析与计价引擎；内置价格表 data/prices.json
│   ├── store/              SQLite 连接、迁移、查询
│   ├── ingest/             用量引擎：文件发现、监听、格式读取、规则执行
│   ├── quota/              额度引擎：凭据、请求、映射、刷新计划
│   ├── switch/             CLI 配置读写
│   └── app/                二进制 pikatok 与开发用 pikatok-report；托盘、窗口、线程编排
│       └── ui/             .slint 文件；theme.slint 为设计变量
├── plugins/                内置插件（每个插件一个目录）与 plugin.schema.json
├── docs/
└── .github/
```

| crate | 可依赖 |
| --- | --- |
| model | 无内部依赖 |
| plugin | model |
| pricing | model |
| store | model |
| ingest | model、plugin |
| quota | model、plugin |
| switch | model |
| app | 全部 |

- 发行形态是一个目录：入口可执行文件加外部数据文件，不打包成单个可执行文件。内置插件与内置价格表是程序目录（可执行文件所在目录）下 `data/builtin/` 中的文件，启动时读取一次，不编译进程序；文件缺失或读取失败按启动错误处理，不使用替代来源。程序代码、界面、SQLite 与数据库迁移脚本仍编译进可执行文件。

  | 程序目录下 | 内容 | 仓库来源 |
  | --- | --- | --- |
  | `data/builtin/plugins/<id>/plugin.toml` | 内置插件 | `plugins/<id>/plugin.toml` |
  | `data/builtin/prices.json` | 内置价格表（全部厂商） | `crates/pricing/data/prices.json` |

- app 的构建脚本把上表文件复制到构建输出目录（`target/<profile>/`），本机构建与发行包的布局一致；测试与示例程序直接读取仓库来源。
- ingest、quota 只产出标准记录与报告，不直接写库，也不计价。计价在写线程内进行：app 从 pricing 构造计价函数注入写线程（类型 `Pricer` 定义在 model），store 不依赖 pricing。
- `crates/pricing/data/` 下的价格数据含平台与模型名，是 §1 规则的唯一数据例外。
- 各 crate 的公开接口在 [dev-core.md](dev-core.md) 对应任务中规定。

## 5. 数据目录

| 平台 | 目录 |
| --- | --- |
| Windows | `%APPDATA%\pikatok\` |
| Linux | `$XDG_DATA_HOME/pikatok/`（缺省 `~/.local/share/pikatok/`） |

可执行文件同目录存在 `portable.flag` 时为便携模式，数据目录为可执行文件旁的 `data/`。程序目录的 `data/builtin/` 是随版本发布的只读数据（§4），升级时整个替换，不属于用户数据；便携模式下它与用户数据同在 `data/` 下。

目录内容：`pikatok.db`、`settings.toml`、`pricing-overrides.json`、`rates.json`（汇率缓存）、`plugins/`（用户插件）、`backups/`（数据库迁移前备份与配置切换前备份）、`logs/`。格式见 [data-model.md](data-model.md)。

## 6. 安全与隐私

### 6.1 插件沙箱

插件是外部输入，本体对其能力做硬性限制（[plugin-spec.md](plugin-spec.md) §1、§2.2）：

- 插件只能读取：解析出的根目录下匹配其 `globs` 的文件、其声明的凭据文件与钥匙串条目。符号链接解析后仍须位于根目录内。
- SQLite 来源以只读标志打开，查询须为单条 `SELECT`。
- 请求只发往声明的主机（或账户 `url` 输入的主机）；客户端凭据只发往声明的主机；HTTPS，重定向不跨主机、不降级为 HTTP。
- 正则使用线性时间引擎；单行、单个响应、单个 JSON 文档都有大小上限。
- 用户插件首次启用及访问声明变化时须用户批准。
- 程序目录中的内置插件与可执行文件同属程序本体，免授权。
- 写用户级环境变量（[plugin-spec.md](plugin-spec.md) §3.5）只对内置插件开放。

### 6.2 数据与凭据

- 扫描规则只提取标准用量字段；详情是单独的按需后台读取器，重新核对当前插件授权、根目录及数据流。从本机日志得到的正文只在内存中显示，不入库、不写程序日志、不联网。切换会话时取消过期读取，关闭主窗口释放预览。会话标题（`session_title`）是客户端写成标题的字段，不是消息正文，可入库与展示，但不写程序日志。
- 用户填写的密钥只存系统凭据管理器，数据库只存凭据引用名。
- 客户端已有凭据按需读取、用后丢弃，从不写回、从不刷新。
- 网络请求只发往：已启用账户的额度查询；用户手动触发的价格表更新与版本检查；用户开启“自动检查更新”后启动时的版本检查，以及用户点击“更新”后的更新包下载（GitHub，[ui.md](ui.md) §4.9）；汇率查询（`api.frankfurter.dev`，只带币种代码，启动时与运行中每 6 小时一次，结果缓存在数据目录）。设置页列出全部出站主机。
- 程序日志不记录令牌、密钥、请求头与请求体；错误信息中的凭据脱敏。
- 单实例：再次启动时通知已运行实例显示主窗口后退出（Windows 用命名互斥量 + 命名管道；Linux 用 `$XDG_RUNTIME_DIR` 下的 Unix 域套接字）。

## 7. 支持平台

| 平台 | 架构 | 说明 |
| --- | --- | --- |
| Windows 10 1809+ / 11 | x64 | 首发 |
| Windows 11 | arm64 | 首发 |
| Linux（glibc ≥ 2.35，X11 或 Wayland） | x64 | 首发 |
| Linux（glibc ≥ 2.35，X11 或 Wayland） | arm64 | 首发 |

- 四个首发目标在 CI 中原生编译并运行全部测试（[dev-core.md](dev-core.md) §9.2），每次发版都产出四个包。
- 实机验证只在 Windows x64 上进行，随各功能验收进行。Linux 与 Windows arm64 不做实机验证，以 CI 的编译与测试为准。
- 插件中的分平台路径一律写全 Windows、Linux 两项。

### 7.1 Linux 说明

| 项 | 规则 |
| --- | --- |
| 托盘 | StatusNotifierItem；桌面不支持时托盘图标不出现，程序以主窗口启动，设置页显示“托盘不可用” |
| 电量面板位置 | X11：按托盘点击坐标定位到图标旁；Wayland：应用无法自定位置，面板作为无边框小窗口由合成器放置 |
| 密钥 | Secret Service；系统未提供时需要密钥的账户无法保存，界面显示“系统密钥服务不可用”，不改存明文 |
| 通知 | freedesktop 通知服务 |
| 开机启动 | `$XDG_CONFIG_HOME/autostart/pikatok.desktop` |
| 文件监听 | inotify；监听数达到系统上限时在设置页显示该根目录“监听受限”，并提示上限参数名，不改用轮询 |
| 运行依赖 | 以 C01 的依赖检查白名单为准，写入 README 的安装说明 |
| 分发 | `tar.gz`：可执行文件、`data/builtin/`、`portable.flag`、`.desktop` 与图标；不做发行版软件包 |
