<#
.SYNOPSIS
    pikatok Windows 性能测量脚本（C04）。
.DESCRIPTION
    在不修改应用代码的前提下，测量可由外部观测的指标：
    - size:    发行目录大小（target\release\ 下的 pikatok.exe 与 data\builtin\ 之和）
    - import:  合成日志首次导入耗时（synthetic_log + import_bench）
    - ledger:  合成数据库账本首屏查询耗时（synthetic_db + ledger_bench）
    - runtime: 隔离环境下的空闲内存工作集与空闲 CPU（启动 pikatok.exe）

    所有临时数据均生成在系统临时目录中，脚本结束时自动删除。
#>
[CmdletBinding()]
param(
    [string[]]$Metrics = @("size", "import", "ledger"),

    [switch]$SkipBuild,

    # 导入测试的合成日志大小（字节），默认 1 GiB
    [UInt64]$LogBytes = 1073741824,

    # 账本查询测试的合成请求条数，默认 1,000,000
    [UInt64]$DbRows = 1000000,

    # 账本查询每个筛选场景的重复次数
    [int]$LedgerRuns = 5,

    # 账本查询单页行数
    [int]$LedgerLimit = 50,

    # runtime 测量前等待稳定的秒数
    [int]$IdleWarmupSec = 5,

    # runtime 空闲 CPU 采样窗口秒数
    [int]$IdleSampleSec = 10,

    # runtime 测量时预填充的合成请求条数（0 表示空库）
    [UInt64]$RuntimeDbRows = 0
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$validMetrics = @("size", "import", "ledger", "runtime")
$Metrics = @($Metrics | ForEach-Object { $_ -split "," } | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ -ne "" })
if ($Metrics.Count -eq 0) {
    throw "至少指定一个指标：$($validMetrics -join ', ')"
}
foreach ($metric in $Metrics) {
    if ($validMetrics -notcontains $metric) {
        throw "无效指标 '$metric'，可选值：$($validMetrics -join ', ')"
    }
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("pikatok-perf-" + $PID + "-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))

# 内置插件可能读取的全部环境变量（隔离运行时须清除）
$pluginEnvVars = @(
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GEMINI_CLI_HOME",
    "OPENCODE_DB",
    "CODEBUDDY_CONFIG_DIR",
    "DSH_HOME",
    "GROK_HOME",
    "KIMI_CODE_HOME",
    "MINIMAX_DATA_DIR",
    "MAVIS_DATA_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
    "QODER_CONFIG_DIR",
    "QODERCN_CONFIG_DIR",
    "WORKBUDDY_CONFIG_DIR",
    "ZCODE_SESSION_DB_PATH"
)

function Invoke-Cargo {
    param([string[]]$CargoArgs)
    Write-Host (">> cargo " + ($CargoArgs -join " ")) -ForegroundColor Cyan
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo 命令失败（退出码 $LASTEXITCODE）：cargo $($CargoArgs -join ' ')"
    }
}

function Invoke-Exe {
    param(
        [string]$ExePath,
        [string[]]$ExeArgs
    )
    if (-not (Test-Path -LiteralPath $ExePath)) {
        throw "找不到可执行文件：$ExePath（请去掉 -SkipBuild 重新构建）"
    }
    Write-Host (">> $ExePath " + ($ExeArgs -join " ")) -ForegroundColor Cyan
    & $ExePath @ExeArgs
    if ($LASTEXITCODE -ne 0) {
        throw "命令失败（退出码 $LASTEXITCODE）：$ExePath"
    }
}

function Measure-Size {
    Write-Host "`n=== 1. 发行目录大小 ===" -ForegroundColor Yellow
    $releaseDir = Join-Path $repoRoot "target\release"
    $exePath = Join-Path $releaseDir "pikatok.exe"
    if (-not (Test-Path -LiteralPath $exePath)) {
        throw "找不到发行文件：$exePath（请先运行 cargo build --release --locked -p app --bin pikatok）"
    }
    # data\ 下只计随版本发布的 builtin\，不含运行数据
    $files = @(Get-Item -LiteralPath $exePath) +
        @(Get-ChildItem -LiteralPath (Join-Path $releaseDir "data\builtin") -Recurse -File)
    $bytes = ($files | Measure-Object -Property Length -Sum).Sum
    $mib = $bytes / 1048576.0
    Write-Host ("内容：{0} 下的 pikatok.exe 与 data\builtin\（共 {1} 个文件）" -f $releaseDir, $files.Count)
    Write-Host ("大小：{0:N0} 字节（{1:F2} MiB，目标 <= 26 MB）" -f $bytes, $mib)
}

function Measure-Import {
    Write-Host "`n=== 2. 合成日志首次导入 ===" -ForegroundColor Yellow
    $logDir = Join-Path $workDir "synthetic-logs"
    $genExe = Join-Path $repoRoot "target\release\examples\synthetic_log.exe"
    $benchExe = Join-Path $repoRoot "target\release\examples\import_bench.exe"

    Invoke-Exe -ExePath $genExe -ExeArgs @($logDir, "--bytes", $LogBytes.ToString())
    Invoke-Exe -ExePath $benchExe -ExeArgs @($logDir)
}

function Measure-Ledger {
    Write-Host "`n=== 3. 账本首屏查询 ===" -ForegroundColor Yellow
    $dbPath = Join-Path $workDir "synthetic-ledger.db"
    $genExe = Join-Path $repoRoot "target\release\examples\synthetic_db.exe"
    $benchExe = Join-Path $repoRoot "target\release\examples\ledger_bench.exe"

    Invoke-Exe -ExePath $genExe -ExeArgs @($dbPath, $DbRows.ToString(), "--bulk")
    Invoke-Exe -ExePath $benchExe -ExeArgs @($dbPath, "--runs", $LedgerRuns.ToString(), "--limit", $LedgerLimit.ToString())
}

function Measure-Runtime {
    Write-Host "`n=== 4. 隔离环境空闲内存与空闲 CPU ===" -ForegroundColor Yellow
    $existing = Get-Process -Name "pikatok" -ErrorAction SilentlyContinue
    if ($existing) {
        throw "检测到本机已有 pikatok 进程在运行（PID: $(($existing.Id) -join ', ')）。由于单实例限制，请先退出已有实例再测量。"
    }

    $srcExe = Join-Path $repoRoot "target\release\pikatok.exe"
    if (-not (Test-Path -LiteralPath $srcExe)) {
        throw "找不到发行文件：$srcExe"
    }

    $appDir = Join-Path $workDir "isolated-app"
    $dataDir = Join-Path $appDir "data"
    $emptyHome = Join-Path $workDir "empty-home"
    $emptyAppData = Join-Path $workDir "empty-appdata"
    $emptyLocalAppData = Join-Path $workDir "empty-localappdata"
    New-Item -ItemType Directory -Path $appDir, $dataDir, $emptyHome, $emptyAppData, $emptyLocalAppData -Force | Out-Null

    $isolatedExe = Join-Path $appDir "pikatok.exe"
    Copy-Item -LiteralPath $srcExe -Destination $isolatedExe
    # 程序从可执行文件旁的 data\builtin\ 读取内置插件与价格表；不复制 data\ 下的运行数据
    Copy-Item -LiteralPath (Join-Path $repoRoot "target\release\data\builtin") -Destination $dataDir -Recurse
    # 启用便携模式，使数据目录固定为 isolated-app\data
    New-Item -ItemType File -Path (Join-Path $appDir "portable.flag") -Force | Out-Null

    if ($RuntimeDbRows -gt 0) {
        $genExe = Join-Path $repoRoot "target\release\examples\synthetic_db.exe"
        $dbPath = Join-Path $dataDir "pikatok.db"
        Invoke-Exe -ExePath $genExe -ExeArgs @($dbPath, $RuntimeDbRows.ToString(), "--bulk")
    }

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $isolatedExe
    $psi.WorkingDirectory = $appDir
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables["USERPROFILE"] = $emptyHome
    $psi.EnvironmentVariables["APPDATA"] = $emptyAppData
    $psi.EnvironmentVariables["LOCALAPPDATA"] = $emptyLocalAppData
    foreach ($varName in $pluginEnvVars) {
        if ($psi.EnvironmentVariables.ContainsKey($varName)) {
            $psi.EnvironmentVariables.Remove($varName)
        }
    }

    $proc = $null
    try {
        $proc = [System.Diagnostics.Process]::Start($psi)
        Write-Host ("已启动隔离实例（PID {0}），等待 {1} 秒进入空闲状态..." -f $proc.Id, $IdleWarmupSec)
        Start-Sleep -Seconds $IdleWarmupSec

        $proc.Refresh()
        if ($proc.HasExited) {
            throw "pikatok 进程在等待期间提前退出（退出码 $($proc.ExitCode)）"
        }

        $wsBeforeMb = $proc.WorkingSet64 / 1048576.0
        $cpuBefore = $proc.TotalProcessorTime
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Start-Sleep -Seconds $IdleSampleSec
        $sw.Stop()

        $proc.Refresh()
        if ($proc.HasExited) {
            throw "pikatok 进程在采样期间提前退出（退出码 $($proc.ExitCode)）"
        }

        $wsAfterMb = $proc.WorkingSet64 / 1048576.0
        $cpuAfter = $proc.TotalProcessorTime
        $deltaCpuSec = ($cpuAfter - $cpuBefore).TotalSeconds
        $wallSec = $sw.Elapsed.TotalSeconds
        $cpuPct = ($deltaCpuSec / ($wallSec * [Environment]::ProcessorCount)) * 100.0

        Write-Host ("空闲内存工作集（采样前 / 采样后）：{0:F2} MiB / {1:F2} MiB（目标 <= 50 MB）" -f $wsBeforeMb, $wsAfterMb)
        Write-Host ("空闲 CPU（窗口 {0:F2} s）：处理器时间增量 {1:F3} s，平均占用 {2:F2}%（目标 0）" -f $wallSec, $deltaCpuSec, $cpuPct)
    }
    finally {
        if ($proc -and -not $proc.HasExited) {
            try {
                $proc.Kill()
                $proc.WaitForExit(5000) | Out-Null
            }
            catch {
                Write-Warning "停止隔离进程失败：$_"
            }
        }
    }
}

Push-Location $repoRoot
try {
    New-Item -ItemType Directory -Path $workDir -Force | Out-Null

    if (-not $SkipBuild) {
        if ($Metrics -contains "size" -or $Metrics -contains "runtime") {
            Invoke-Cargo -CargoArgs @("build", "--release", "--locked", "-p", "app", "--bin", "pikatok")
        }
        if ($Metrics -contains "import") {
            Invoke-Cargo -CargoArgs @("build", "--release", "--locked", "-p", "ingest", "--example", "synthetic_log")
            Invoke-Cargo -CargoArgs @("build", "--release", "--locked", "-p", "app", "--example", "import_bench")
        }
        if ($Metrics -contains "ledger" -or ($Metrics -contains "runtime" -and $RuntimeDbRows -gt 0)) {
            Invoke-Cargo -CargoArgs @("build", "--release", "--locked", "-p", "store", "--example", "synthetic_db")
        }
        if ($Metrics -contains "ledger") {
            Invoke-Cargo -CargoArgs @("build", "--release", "--locked", "-p", "store", "--example", "ledger_bench")
        }
    }

    if ($Metrics -contains "size") { Measure-Size }
    if ($Metrics -contains "import") { Measure-Import }
    if ($Metrics -contains "ledger") { Measure-Ledger }
    if ($Metrics -contains "runtime") { Measure-Runtime }
}
finally {
    Pop-Location
    if (Test-Path -LiteralPath $workDir) {
        Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
