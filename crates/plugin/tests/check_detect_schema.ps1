# PowerShell 7：用与 Rust 加载器相同的样本实际运行 JSON Schema（无需额外依赖）。
$ErrorActionPreference = 'Stop'
$schema = Get-Content -Raw -Encoding utf8 (Join-Path $PSScriptRoot '../../../plugins/plugin.schema.json')
$cases = Get-Content -Raw -Encoding utf8 (Join-Path $PSScriptRoot 'fixtures/detect-cases.json') | ConvertFrom-Json
foreach ($case in $cases) {
    $manifest = ConvertTo-Json -InputObject $case.manifest -Depth 16 -Compress
    $valid = Test-Json -Json $manifest -Schema $schema -ErrorAction SilentlyContinue
    if ($valid -ne $case.valid) { throw "Schema expected $($case.valid): $manifest" }
}
"detect schema: $($cases.Count)/$($cases.Count) passed"
