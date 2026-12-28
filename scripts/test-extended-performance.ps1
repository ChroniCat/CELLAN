#requires -Version 5.1
# F67: Dedicated runner for the ignored synthetic data-ops corpus and interaction profiling tests.
[CmdletBinding()]
param(
    [string]$OutJson = '',
    [switch]$SkipApp,
    [switch]$SkipCore
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($SkipApp -and $SkipCore) { throw 'Select at least one extended performance suite.' }

. (Join-Path $PSScriptRoot 'performance-report.ps1')
. (Join-Path $PSScriptRoot 'extended-performance-results.ps1')
. (Join-Path $PSScriptRoot 'registered-tests.ps1')
Ensure-CellanCargoPath

$repo = Split-Path -Parent $PSScriptRoot
$verifyTarget = Resolve-CellanVerifyTargetDir $repo
[void][IO.Directory]::CreateDirectory($verifyTarget)

$prior = @{}
$overrides = @{
    CARGO_TARGET_DIR = $verifyTarget
    CARGO_PROFILE_RELEASE_LTO = 'off'
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '32'
    CARGO_PROFILE_BENCH_LTO = 'off'
    CARGO_PROFILE_BENCH_CODEGEN_UNITS = '32'
}
foreach ($k in $overrides.Keys) {
    $prior[$k] = [Environment]::GetEnvironmentVariable($k, 'Process')
    [Environment]::SetEnvironmentVariable($k, $overrides[$k], 'Process')
}

$results = [ordered]@{
    schema_version = 1
    timestamp_utc = [datetime]::UtcNow.ToString('o')
    groups = [ordered]@{}
}

try {
    $specs = Get-CellanExtendedPerformanceCases
    $common = @('--manifest-path', (Join-Path $repo 'Cargo.toml'), '--locked', '--offline')
    if (-not $SkipCore) {
        $coreTarget = $common + @('--release', '-p', 'sheetcore', '--test', 'perf_data_ops_regressions')
        $coreNames = @($specs.core | ForEach-Object { $_.test })
        Confirm-CellanTestRegistration -CargoTarget $coreTarget -Names $coreNames -Ignored
    }
    if (-not $SkipApp) {
        $appTarget = $common + @('--profile', 'bench', '-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app')
        $appNames = @($specs.app | ForEach-Object { $_.test })
        Confirm-CellanTestRegistration -CargoTarget $appTarget -Names $appNames -Ignored
    }

    if (-not $SkipCore) {
        Write-Host '[extended-perf] Running core synthetic data-ops corpus (bench_data_ops_corpus)...' -ForegroundColor Cyan
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $coreLines = @(& cargo.exe test @coreTarget -- --exact @coreNames --ignored --nocapture --test-threads=1 2>&1 | ForEach-Object { $_.ToString() })
            $coreCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevPref
        }
        if ($coreCode -ne 0) {
            $coreLines | ForEach-Object { Write-Host $_ }
            throw "Core extended performance suite failed ($coreCode)"
        }
        $coreParsed = ConvertFrom-ExtendedPerformanceLog -Lines $coreLines -Group core
        $results.groups['core'] = $coreParsed
        Write-Host "[extended-perf] Core passed: $($coreParsed.case_count) case(s)." -ForegroundColor Green
    }

    if (-not $SkipApp) {
        $appFilter = Get-CellanExtendedAppFilter
        Write-Host "[extended-perf] Running app interaction performance suite ($appFilter)..." -ForegroundColor Cyan
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $appLines = @(& cargo.exe test @appTarget -- --exact @appNames --ignored --nocapture --test-threads=1 2>&1 | ForEach-Object { $_.ToString() })
            $appCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevPref
        }
        if ($appCode -ne 0) {
            $appLines | ForEach-Object { Write-Host $_ }
            throw "App extended interaction performance suite failed ($appCode)"
        }
        $appParsed = ConvertFrom-ExtendedPerformanceLog -Lines $appLines -Group app
        $results.groups['app'] = $appParsed
        Write-Host "[extended-perf] App passed: $($appParsed.case_count) case(s)." -ForegroundColor Green
    }

    if ($OutJson) {
        $dir = Split-Path -Parent $OutJson
        if ($dir) { [void][IO.Directory]::CreateDirectory($dir) }
        [IO.File]::WriteAllText($OutJson, ($results | ConvertTo-Json -Depth 8) + "`n", [Text.UTF8Encoding]::new($false))
    }
    Write-Host '[extended-perf] All requested extended performance suites passed.' -ForegroundColor Green
} finally {
    foreach ($k in $prior.Keys) {
        if ($null -eq $prior[$k]) {
            Remove-Item -LiteralPath "Env:$k" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($k, $prior[$k], 'Process')
        }
    }
}
