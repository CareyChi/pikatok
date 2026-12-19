# pikatok

轻量的 AI 用量桌面工具：常驻托盘，一眼看清多个 AI 订阅的剩余额度，并从本机 Agent 客户端日志统计 token 用量与等价费用。所有客户端与平台的接入都由插件完成，按规范即可适配新的客户端。

> 开发中，尚无可用版本。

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
