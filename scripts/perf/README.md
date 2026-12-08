# 性能测量方法（C04）

本目录提供 Windows x64 下测量 [docs/requirements.md](../../docs/requirements.md) §4 性能指标的脚本与说明。所有测量均使用 Release 构建与 C07 合成数据，不读取本机真实日志与凭据。

## 1. 前置条件

- 平台：Windows x64，已安装项目 `rust-toolchain.toml` 对应的 Rust 工具链。
- 测量 `runtime`（启动应用进程）前，须先退出本机正在运行的 `pikatok.exe`（受单实例机制限制）。
- 记录机器配置（填入 `docs/requirements.md` §4.1 的“机器”列）可用：

```powershell
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$memGb = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB)
"{0} 核 {1} 线程、{2} GB" -f $cpu.NumberOfCores, $cpu.NumberOfLogicalProcessors, $memGb
```

## 2. 数据与凭据隔离

测量脚本在启动 `pikatok.exe` 时采用两层隔离，确保不触碰本机真实数据、CLI 日志与凭据：

1. **数据目录隔离（便携模式）**：将 `target\release\` 下的 `pikatok.exe` 与 `data\builtin\` 复制到系统临时目录下的独立目录（程序从可执行文件旁的 `data\builtin\` 读取内置插件与价格表，`data\` 下的运行数据不复制），同级放置空文件 `portable.flag`。按 `crates/app/src/data_dir.rs` 的解析顺序，应用将数据目录固定为 `<临时目录>\isolated-app\data`，不读写 `%APPDATA%\pikatok`。
2. **插件根目录与环境变量隔离**：按 `crates/plugin/src/roots.rs` 的 `Environment::current()`，Windows 下 `{home}`、`{data}`/`{config}`、`{local_data}`/`{cache}` 分别取 `USERPROFILE`、`APPDATA`、`LOCALAPPDATA`。脚本启动子进程时将这三个环境变量指向临时空目录，并移除全部内置插件可能读取的自定义环境变量（`CLAUDE_CONFIG_DIR`、`CODEX_HOME`、`GEMINI_CLI_HOME`、`OPENCODE_DB`、`XDG_*` 等）。临时数据库中不含手动账户，因此不会访问 Windows 凭据管理器。

所有临时目录在脚本结束（含异常退出）时自动删除。

## 3. 可直接测量的指标

统一入口为 `scripts/perf/measure.ps1`：

```powershell
# 运行全部非图形指标（发行目录大小、1 GiB 首次导入、百万条账本首屏查询）
pwsh -File scripts/perf/measure.ps1

# 仅运行隔离环境下的空闲内存与空闲 CPU（会启动并随后结束 pikatok.exe）
pwsh -File scripts/perf/measure.ps1 -Metrics runtime

# 携带 100 万条合成库测量空闲内存与空闲 CPU
pwsh -File scripts/perf/measure.ps1 -Metrics runtime -RuntimeDbRows 1000000

# 已完成 Release 构建时跳过编译
pwsh -File scripts/perf/measure.ps1 -SkipBuild
```

小规模冒烟验证（不作为正式记录）：

```powershell
pwsh -File scripts/perf/measure.ps1 -Metrics import,ledger -LogBytes 1048576 -DbRows 5000 -LedgerRuns 3
```

### 3.1 各项指标的读数与目标

| 指标 | `-Metrics` 项 | 底层工具 | 输出读法 | 目标 |
| --- | --- | --- | --- | --- |
| 解压后的发行目录大小 | `size` | `target\release\` 下的 `pikatok.exe` 与 `data\builtin\` | 读取 `MiB` 数值（两者之和） | ≤ 26 MB |
| 首次导入 1 GB 历史日志 | `import` | `synthetic_log` + `import_bench` | 读取“含写入与重建索引共 …”耗时 | ≤ 20 s |
| 百万条请求账本首屏查询 | `ledger` | `synthetic_db --bulk` + `ledger_bench` | 读取 8 种筛选的“最慢场景中位耗时” | ≤ 100 ms |
| 空闲内存（工作集） | `runtime` | 隔离启动 `pikatok.exe` | 读取“空闲内存工作集（采样后）” | ≤ 50 MB |
| 空闲 CPU | `runtime` | 隔离启动 `pikatok.exe` | 读取采样窗口内“平均占用” | 0% |

`ledger_bench` 也可单独运行（例如复用已生成的合成库）：

```powershell
cargo run --release --locked -p store --example ledger_bench -- <数据库路径> --runs 5 --limit 50
```

## 4. 无法在不改应用代码的前提下精确测量的指标

以下指标需要应用内打点或图形交互自动化，当前脚本不包含其测量逻辑：

1. **冷启动到托盘图标出现（≤ 300 ms）**
   - 原因：外部脚本只能记录进程创建时刻，无法观测系统托盘图标何时创建完成。
   - 建议改动：在 `crates/app/src/main.rs` 入口记录 `Instant::now()`，在 `create_tray` 返回后输出（或按环境变量如 `PIKATOK_PERF_LOG` 写入）冷启动耗时。
2. **点击托盘到电量面板可见（≤ 80 ms）**
   - 原因：需要捕获点击事件到 `PanelWindow` 首帧呈现的时间差。
   - 建议改动：在 `crates/app/src/main.rs` 的 `toggle_panel` / `show_panel` 入口与 `panel.show()` 之后（或渲染首帧回调）打点输出。
3. **主窗口视图切换（≤ 50 ms）**
   - 原因：视图切换发生在 Slint 事件循环内部，外部无法精确界定起止时刻。
   - 建议改动：在 `crates/app/src/bridge/main_window/views.rs`（或导航切换回调处）记录切换开始与数据绑定完成的耗时。
4. **主窗口打开时内存（≤ 80 MB）**
   - 原因：隔离启动后程序默认仅驻留托盘，不自动打开主窗口；脚本不模拟鼠标点击托盘。
   - 建议改动：增加仅用于测试/测量的启动参数或环境变量（如打开主窗口），或由人工在隔离实例中打开主窗口后读取 `Get-Process pikatok | Select-Object WorkingSet64`。
5. **增量入库延迟（≤ 2 s）**
   - 原因：需要向受监听日志目录追加记录并观测账本侧收到 `ChangeSignal::Usage` 的时刻。
   - 建议改动：可在 `crates/app/examples/` 新增一个无界面示例，复用 `spawn_usage` + `Watcher` 向临时日志目录追加一行并等待 `ChangeSignal::Usage` 计时。
