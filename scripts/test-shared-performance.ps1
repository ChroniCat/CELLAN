# Synthetic data and loopback TCP only. Accept no user paths or live workbooks.
[CmdletBinding()]
param(
    [ValidateRange(4096, 500000)][int]$Rows = 250000,
    [ValidateRange(1, 1000)][int]$Rounds = 5,
    [ValidateRange(0, 86400)][int]$Seconds = 60,
    [ValidateRange(0, 60000)][int]$MaxJoinFrameMs = 50,
    [ValidateRange(0, 60000)][int]$MaxLiveP95Ms = 50
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$prior = @{}
Push-Location -LiteralPath $repo
try {
    $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (!(Test-Path -LiteralPath $cargo)) { $cargo = 'cargo.exe' }
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
    $target = [IO.Path]::GetFullPath($target)
    $run = Join-Path $target ('shared-perf-' + [guid]::NewGuid().ToString('N'))
    $tmp = Join-Path $run 'tmp'
    $profilePath = Join-Path $run 'profile'
    [void][IO.Directory]::CreateDirectory($tmp)
    [void][IO.Directory]::CreateDirectory($profilePath)
    $vars = @{
        TEMP = $tmp
        TMP = $tmp
        LOCALAPPDATA = $profilePath
        CARGO_PROFILE_BENCH_LTO = 'off'
        CARGO_PROFILE_BENCH_CODEGEN_UNITS = '32'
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
    & $cargo test --locked --offline --profile bench -p app --no-default-features --features glow --bin app -- shared_perf_tests:: --test-threads=1 --nocapture |
        Tee-Object -FilePath $log
    $code = $LASTEXITCODE
    if ($code -ne 0) { throw "Shared workbook tests failed ($code)" }
    $results = Get-Content -LiteralPath $log
    if (!($results -cmatch '^test result: ok\. 2 passed; 0 failed; 0 ignored;') -or
        @($results -cmatch 'SHARED_JOIN round=').Count -ne 4 * $Rounds -or
        !($results -cmatch 'SHARED_LIVE pairs=')) {
        throw 'Missing shared workbook measurement or test'
    }
} finally {
    foreach ($key in $prior.Keys) {
        [Environment]::SetEnvironmentVariable($key, $prior[$key], 'Process')
    }
    Pop-Location
}
