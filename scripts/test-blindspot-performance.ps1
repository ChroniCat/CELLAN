#requires -Version 5.1
# Anti-blind-spot app performance gate runner (isolated TestEnv, loopback only).
[CmdletBinding()]
param(
    [string]$OutJson
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'performance-report.ps1')
. (Join-Path $PSScriptRoot 'blindspot-performance-results.ps1')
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

    $run = Join-Path $target ('blindspot-perf-' + [guid]::NewGuid().ToString('N'))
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
    }
    foreach ($key in $vars.Keys) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, [string]$vars[$key], 'Process')
    }

    $log = Join-Path $run 'measurements.log'
    $diagnostics = Join-Path $run 'diagnostics.log'
    Write-Host "Blindspot performance results in $log"

    $savedAction = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $cargo test --locked --offline --profile bench -p app --no-default-features --features glow --bin app -- perf_blindspot_tests:: --test-threads=1 --nocapture 2> $diagnostics |
            Tee-Object -FilePath $log -ErrorAction Stop
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $savedAction
    }
    if ($code -ne 0) {
        if (Test-Path -LiteralPath $diagnostics) {
            Get-Content -LiteralPath $diagnostics -Tail 60 | Out-Host
        }
        throw "Anti-blind-spot app performance tests failed ($code). See $diagnostics"
    }

    $report = ConvertFrom-BlindspotPerformanceLog -Lines (Get-Content -LiteralPath $log)
    if (!$OutJson) { $OutJson = Join-Path $run 'blindspot.json' }
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($OutJson))
    [IO.File]::WriteAllText($OutJson, ($report | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
    Write-Host "Blindspot performance JSON in $OutJson ($($report.case_count) cases PASS)"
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
