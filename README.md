# pikatok

轻量的 AI 用量桌面工具：常驻托盘，一眼看清多个 AI 订阅的剩余额度，并从本机 Agent 客户端日志统计 token 用量与等价费用。所有客户端与平台的接入都由插件完成，按规范即可适配新的客户端。

[下载正式版](https://github.com/CareyChi/pikatok/releases/latest) · [全部发行版本](https://github.com/CareyChi/pikatok/releases)

## 功能

- **额度电量**：Claude、Codex、Gemini 等订阅的时间窗口，编程套餐与各 API 平台、中转站的余额，按“电量格”显示剩余量、用量节奏与回满时间。
- **用量账本**：被动读取 Claude Code、Codex、Gemini CLI、OpenCode 等十余种 Agent 客户端的本机日志，按请求记录 token、模型与项目，不经过代理、不改客户端配置。
- **插件**：每个客户端与平台的接入是一份声明式插件清单（不含代码），本体负责读取、去重、计价与展示；按 [插件开发规范](docs/plugin-spec.md) 即可适配新客户端。
- **按档计价**：支持按单次请求输入长度分档计价的模型（长上下文加价），每笔费用可展开查看算式，不把超出档位的请求按低价计算。
- **配置切换**（规划中）：在多个中转站或 API 配置之间切换 Claude Code 与 Codex 的连接设置。

## 设计取向

- 原生界面（Rust + Slint），不内嵌浏览器内核；冷启动与空闲占用见 [需求文档](docs/requirements.md) §4。
- 支持 Windows 与 Linux，x64 与 arm64。
- 用量统计只提取元数据。点开会话详情时才读取本机日志中的对话，正文只在内存中显示，不写数据库或程序日志，也不联网。
- 密钥存放在系统凭据管理器。

## 安装与更新

从发行页下载与系统及 CPU 架构对应的压缩包。以下文件名以 `<版本>` 代表发行版本号（如 `0.1.1`），`SHA256SUMS` 用于核对下载文件的 SHA-256 摘要。

| 系统 | 架构 | 文件名 |
| --- | --- | --- |
| Windows 10 1809 及以上 / Windows 11 | x64 | `pikatok-<版本>-windows-x64.zip` |
| Windows 11 | ARM64 | `pikatok-<版本>-windows-arm64.zip` |
| Linux（glibc ≥ 2.35） | x64 | `pikatok-<版本>-linux-x64.tar.gz` |
| Linux（glibc ≥ 2.35） | ARM64 | `pikatok-<版本>-linux-arm64.tar.gz` |

- **Windows**：将整个压缩包解压至有写入权限的目录，双击 `pikatok.exe`。发行包使用静态 C 运行时，无需另装 VC++ 运行库。
- **Linux**：需要 X11 或 Wayland 桌面会话。运行依赖按 CI 的动态链接白名单，包括 glibc、GCC 运行库、Fontconfig、D-Bus、libxkbcommon；Debian / Ubuntu 对应的运行库包为 `libc6`、`libgcc-s1`、`libfontconfig1`、`libdbus-1-3`、`libxkbcommon0`，中文显示建议安装 `fonts-noto-cjk`。将整个 `.tar.gz` 解压至有写入权限的目录，在该目录执行 `./pikatok`。不支持 StatusNotifierItem 的桌面可能没有托盘；需要保存密钥的账户依赖系统的 Secret Service。Linux 发行包未经实机验证。
- **保留发行目录结构**：内置插件与价格表等资源位于程序旁的 `data/builtin/`，不能只移动单个可执行文件。

用户数据默认位于程序旁的 `data/`。若该处没有 `pikatok.db`、而系统数据目录（Windows 的 `%APPDATA%\pikatok\`；Linux 的 `$XDG_DATA_HOME/pikatok/`，缺省 `~/.local/share/pikatok/`）已有该文件，则沿用系统目录。

Windows 可在应用内检查并安装更新，“设置 → 关于”可选择更新通道与设置自动更新；Linux 在发行页下载新版手动更新。手动更新前先退出程序并备份用户数据，用新包的可执行文件与完整 `data/builtin/` 替换旧文件；Linux 同时更新随包提供的 `pikatok.desktop` 和 `pikatok.png`。其他用户数据（数据库、设置、用户插件等）保留，不覆盖或删除整个 `data/`。

## 文档

| 文档 | 内容 |
| --- | --- |
| [requirements.md](docs/requirements.md) | 产品目标、功能范围、不做的事、性能指标 |
| [architecture.md](docs/architecture.md) | 技术栈选型、线程模型、代码布局、安全 |
| [pricing.md](docs/pricing.md) | 计价规则、阶梯计价、价格表格式 |
| [plugin-spec.md](docs/plugin-spec.md) | 插件开发规范 |
| [sources.md](docs/sources.md) | 内置插件清单与来源核实 |
| [data-model.md](docs/data-model.md) | 数据库、配置文件与迁移 |
| [dev-core.md](docs/dev-core.md) | 核心（插件框架、用量与额度引擎、计价、存储、内置插件、切换）、构建与 CI 的任务与实现规则 |
| [dev-ui.md](docs/dev-ui.md) | 界面任务与实现规则 |
| [ui.md](docs/ui.md) | 界面与交互设计 |
| [pending.md](docs/pending.md) | 待决事项 |
| [bugs.md](docs/bugs.md) | 已知缺陷 |

## 许可证

[MIT](LICENSE)

`plugins/` 清单中内嵌的软件与平台图标商标归各自所有者，不在 MIT 许可范围内。
