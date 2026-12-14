# Synthetic data and loopback TCP only. OutJson is an output path.
[CmdletBinding()]
param(
    [ValidateRange(4096, 500000)][int]$Rows = 250000,
    [ValidateRange(1, 1000)][int]$Rounds = 5,
    [ValidateRange(0, 86400)][int]$Seconds = 60,
    [ValidateRange(0, 60000)][int]$MaxJoinFrameMs = 50,
    [ValidateRange(0, 60000)][int]$MaxLiveP95Ms = 50,
    [string]$OutJson,
    [switch]$CollectResources
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'performance-report.ps1')
. (Join-Path $PSScriptRoot 'shared-performance-results.ps1')
Ensure-CellanCargoPath
if ($OutJson) {
    $OutJson = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutJson)
}
$repo = Split-Path -Parent $PSScriptRoot
$prior = @{}
Push-Location -LiteralPath $repo
try {
    $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (!(Test-Path -LiteralPath $cargo)) { $cargo = 'cargo.exe' }
    $prior['CARGO_TARGET_DIR'] = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
    $target = Resolve-CellanVerifyTargetDir $repo
    [void][IO.Directory]::CreateDirectory($target)
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $target, 'Process')
    $run = Join-Path $target ('shared-perf-' + [guid]::NewGuid().ToString('N'))
    $tmp = Join-Path $run 'tmp'
    $profilePath = Join-Path $run 'profile'
    [void][IO.Directory]::CreateDirectory($tmp)
    [void][IO.Directory]::CreateDirectory($profilePath)
    $prior['CELLAN_SHARED_ON'] = [Environment]::GetEnvironmentVariable('CELLAN_SHARED_ON', 'Process')
    Remove-Item -LiteralPath 'Env:CELLAN_SHARED_ON' -ErrorAction SilentlyContinue
    $vars = @{
        TEMP = $tmp
        TMP = $tmp
        LOCALAPPDATA = $profilePath
        CARGO_PROFILE_BENCH_LTO = 'off'
        CARGO_PROFILE_BENCH_CODEGEN_UNITS = '32'
        CELLAN_SHARED_RESOURCES = [int]$CollectResources.IsPresent
        CELLAN_SHARED_ROWS = $Rows
        CELLAN_SHARED_ROUNDS = $Rounds
        CELLAN_SHARED_SECONDS = $Seconds
        CELLAN_SHARED_JOIN_LIMIT_MS = $MaxJoinFrameMs
        CELLAN_SHARED_LIVE_P95_MS = $MaxLiveP95Ms
    }
    foreach ($key in $vars.Keys) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, [string]$vars[$key], 'Process')
    }
    $log = Join-Path $run 'measurements.log'
    Write-Host "Loopback performance results in $log"
    # Native stderr includes Rust warnings and a title update on almost every edit.
    # Redirect it separately so Windows PowerShell does not turn a warning into a terminating error.
    $diagnostics = Join-Path $run 'diagnostics.log'
    $savedAction = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $cargo test --locked --offline --profile bench -p app --no-default-features --features glow --bin app -- shared_perf_tests:: --test-threads=1 --nocapture 2> $diagnostics |
            Tee-Object -FilePath $log -ErrorAction Stop
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $savedAction
    }
    if ($code -ne 0) {
        Get-Content -LiteralPath $diagnostics -Tail 60 | Out-Host
        throw "Shared workbook tests failed ($code). See $diagnostics"
    }
    $report = ConvertFrom-SharedPerformanceLog -Lines (Get-Content -LiteralPath $log) -Rows $Rows -Rounds $Rounds -Seconds $Seconds -RequireResources:$CollectResources -RequireDelegated
    if ($MaxLiveP95Ms -and ($report.metrics.frame_p95_ms -gt $MaxLiveP95Ms -or
        $report.delegated.metrics.frame_p95_ms -gt $MaxLiveP95Ms)) {
        throw "Shared live frame P95 exceeded $MaxLiveP95Ms ms"
    }
    if (!$OutJson) { $OutJson = Join-Path $run 'results.json' }
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($OutJson))
    [IO.File]::WriteAllText($OutJson, ($report | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
    Write-Host "Shared performance JSON in $OutJson"
} finally {
    foreach ($key in $prior.Keys) {
        if ($null -eq $prior[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $prior[$key], 'Process')
        }
    }
    Pop-Location
}
