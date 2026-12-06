# 决策记录

无人值守期间由主会话代为做出的决策。每条写明决策、理由与影响范围；编号唯一，不复用。

| 编号 | 日期 | 决策 | 理由 | 影响 |
| --- | --- | --- | --- | --- |
| D01 | 2026-12-07 | 用户授予全部权限并要求无人值守：需要用户决定的事项由主会话按最优解直接决定，并记入本文件 | 用户在会话中明确授权 | 全部任务 |
| D02 | 2026-12-07 | 授权提交并推送到 `main`：P0 验收要求四个目标 CI 通过，只能推送后验证。推送前检查暂存区，不含密钥、真实路径、日志、数据库与个人数据；不强推 | P0 完成标志依赖 CI；D01 授权 | Git、C01 |
| D03 | 2026-12-07 | K01 的 `pikatok` 先做空 `main`（启动即正常退出），Slint 接入由 X01 验证放行后进行 | 与 [architecture.md](architecture.md) §2.3 的放行流程一致，避免在放行前引入渲染依赖 | K01、X01 |
| D04 | 2026-12-07 | X01 放行条件中任务栏四个位置（下、上、左、右）全部实测，测完还原为原位置；任务栏位置记录在操作前，还原后核对一致 | [architecture.md](architecture.md) §2.3 要求四种位置；D01 授权修改本机非安全类设置 | X01 |
| D05 | 2026-12-07 | [architecture.md](architecture.md) §2.1 选型表补充 `thiserror`（库 crate）与 `anyhow`（app 顶层）；[requirements.md](requirements.md) §4.1 的合成日志归属改为 C07 | 与 [dev-core.md](dev-core.md) §1.1、C04、C07 保持一致，属文档缺陷修正 | 文档 |
| D07 | 2026-12-07 | P0、P1 全部开发完毕且通过审查（含 CI）后，不再等待确认，直接进入 P2；P2 同样按 [workflow.md](workflow.md) 先出方案、改文档，再分派 | 用户在会话中明确指示 | P2 |
| D06 | 2026-12-07 | P0、P1 的任务分派、模型与审查安排按会话中确认的方案执行：共享层 K02、K03、E01、R01 先完成并验收；E04、I05、R03、R04 与 K04 完成后各做一次难点独立审查；G01–G04 在 X02 核实结论更新到 [sources.md](sources.md) 之后开工 | [workflow.md](workflow.md) 的拆分与选择规则 | P0、P1 |
| D08 | 2026-12-07 | K01 的 clippy pedantic 子集保持现状（5 个 warn 项加 4 个允许的噪声项），不扩充；空壳 crate 的“未使用依赖”提示随后续任务消失，不加全局 allow | 范围与 AGENTS.md「不预设未来架构」一致 | K01 |
| D09 | 2026-12-07 | X02 核实结论已写入 [sources.md](sources.md) §2.1–§2.4；四个 P1 插件都能用现有 [plugin-spec.md](plugin-spec.md) 能力表达，不扩展规范 | 读取结果逐项对照 plugin-spec 条目均有对应；控制行、子代理标志、服务层级均可由现有条件与上下文表达 | G01–G04 |
| D10 | 2026-12-07 | `gemini-cli` 本机无数据：G03 按上游源码推断编写，只接入 `session-*.jsonl` 与旧版 `session-*.json`，子代理会话子目录不接入；`$patch` 附 token 的情形列为已知限制，状态记“部分核实”，汇报写“仅样本验证” | 无法取得真实样本；不为猜测的格式扩展规范 | G03 |
| D11 | 2026-12-07 | `opencode` 只接入新版 `session_message` 表（关联 `session_v2` 取工作目录）；旧版 `message` 表本机不存在，不写未经核实的数据流；不映射 `reported_cost`（本机恒为 0，单位未核实） | 「不猜」原则与 sources.md 核实状态规则 | G04 |
| D13 | 2026-12-07 | K02（`crates/model` 纯类型）不等 X01 放行，与 X01 并行开发；依赖界面渲染后端选定的任务（U 系列、K01 之后接入 Slint 的任务）仍须等 X01 放行 | K02 不含任何界面与渲染依赖，并行不增加返工风险 | K02 |
| D14 | 2026-12-07 | X01 原型临时放在 `crates/app` 的 `x01-proto` bin 中以便 CI 在四个目标上编译，放行结论写入 [architecture.md](architecture.md) §2 后整体删除；托盘优先评估 Slint 内置 `SystemTrayIcon`，不满足图标矩形、左键点击、右键菜单任一项时用 `tray-icon`（Linux 不得启用其默认的 GTK 特性） | [architecture.md](architecture.md) §2.3 放行条件与「不引入 GTK」约束 | X01 |
| D15 | 2026-12-07 | `crates/model` 公开 `thiserror` 具体错误枚举（十进制、去重键、存储值互转），公开方法不返回 `Box<dyn Error>`；这是对 K02「不新增公开类型」的唯一例外 | [dev-core.md](dev-core.md) §1.1 要求库 crate 用 `thiserror` 枚举，调用方须能匹配错误种类 | K02 |
| D16 | 2026-12-07 | CI 的 Windows 构建因 `sha256sum` 在含反斜杠路径下输出行首 `\`，摘要比对失败；修复为取摘要后去掉反斜杠 | 首次 CI 运行 Windows 两个构建作业失败 | C01 |
| D12 | 2026-12-07 | `claude-code` 与 `codex` 的新增核实点（过滤合成记录、不使用 `iterations` 与 `token_usage_record`、服务层级取自 `thread_settings_applied`）写入 sources.md，由 G01、G02 按其实现 | 本机真实数据核实结果 | G01、G02 |
