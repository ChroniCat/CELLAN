#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$OutDirectory,
    [string]$ExpectedCommit,
    [string]$FixedBaseline,
    [string]$StableBaseline,
    # Main release machine only: explain loudly when relative comparisons are void because the
    # machine, Windows build, Rust toolchain or build flags changed. Never turns ENVIRONMENT into NO-GO.
    [switch]$RequireSameEnvironment
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'performance-report.ps1')
Ensure-CellanCargoPath
$repo = Split-Path -Parent $PSScriptRoot
$sha = & git -C $repo rev-parse --verify HEAD
if ($LASTEXITCODE -or $sha -cnotmatch '^[0-9a-f]{40}$') { throw 'Cannot identify performance candidate' }
$dirty = [bool](& git -C $repo status --porcelain=v1 --untracked-files=all)
if ($LASTEXITCODE -or ($ExpectedCommit -and ($dirty -or $sha -cne $ExpectedCommit))) {
    throw 'Performance admission requires the clean candidate commit'
}
if ($ExpectedCommit -and ($FixedBaseline -or $StableBaseline)) { throw 'Admission uses project references only' }
if (!$OutDirectory) {
    $OutDirectory = Join-Path $repo ('target\performance\' + $sha + '\' + [guid]::NewGuid().ToString('N'))
}
$out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDirectory)
if (Test-Path -LiteralPath $out) { throw "Use a fresh performance output directory: $out" }
[void][IO.Directory]::CreateDirectory($out)
Write-Host "Performance reports in $out"

# Confirmation runs measure only the parts with first-run outliers. Other parts carry the first run
# unchanged, so their median equals the measured value and they cannot produce TRANSIENT or FAIL.
function Invoke-PerformanceSample([int]$Index, [string[]]$Parts = @('wave','shared','blindspot'), $First = $null) {
    $metrics = [ordered]@{}
    $carried = @()
    $wavePath = Join-Path $out "wave-$Index.json"
    $sharedPath = Join-Path $out "shared-$Index.json"
    $blindspotPath = Join-Path $out "blindspot-$Index.json"
    if ('wave' -cnotin $Parts) {
        $carried += 'wave'
        foreach ($p in $First.metrics.PSObject.Properties) { if ((Get-CellanMetricPart $p.Name) -ceq 'wave') { $metrics.Add($p.Name, $p.Value) } }
    } else {
    $script:phase = "wave-$Index"
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'arch-baseline.ps1') -Mode Perf -OutJson $wavePath |
        Out-Host
    if ($LASTEXITCODE) { throw "Performance benchmarks or assertions failed ($LASTEXITCODE)" }
    $wave = Get-Content -LiteralPath $wavePath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($wave.commit -cne $sha -or $wave.mode -ne 'Perf') { throw 'Wrong performance sample commit or mode' }
    $coreBlindspot = @($wave.perf.core_perf_regressions | Where-Object { $_.suite -ceq 'sheetcore::release::perf_blindspot_regressions' })
    if ($coreBlindspot.Count -ne 1 -or $coreBlindspot[0].status -cne 'PASS' -or
        [int]$coreBlindspot[0].failed -ne 0 -or [int]$coreBlindspot[0].ignored -ne 0 -or [int]$coreBlindspot[0].passed -lt 5) {
        throw 'Missing or failed core anti-blind-spot performance regressions (perf_blindspot_regressions)'
    }
    foreach ($p in (Get-CellanWaveMetrics $wave).GetEnumerator()) { $metrics.Add($p.Key, $p.Value) }
    }

    if ('shared' -cnotin $Parts) {
        $carried += 'shared'
        $shared = [pscustomobject]@{ metrics = $First.shared }
        foreach ($p in $First.metrics.PSObject.Properties) { if ((Get-CellanMetricPart $p.Name) -ceq 'shared') { $metrics.Add($p.Name, $p.Value) } }
    } else {
    $script:phase = "shared-$Index"
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'test-shared-performance.ps1') -OutJson $sharedPath |
        Out-Host
    if ($LASTEXITCODE) { throw "Shared workbook tests or timing limits failed ($LASTEXITCODE)" }
    $shared = Get-Content -LiteralPath $sharedPath -Raw -Encoding UTF8 | ConvertFrom-Json
    Add-CellanSharedMetrics $metrics $shared
    if ($shared.metrics.join_peak_ms -gt 50 -or $shared.metrics.frame_p95_ms -gt 50) {
        throw 'Shared workbook measurements exceed the 50 ms admission limit'
    }
    }

    if ('blindspot' -cnotin $Parts) {
        $carried += 'blindspot'
        $blindspot = $First.blindspot
        Add-CellanBlindspotMetrics $metrics $blindspot
    } else {
    $script:phase = "blindspot-$Index"
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'test-blindspot-performance.ps1') -OutJson $blindspotPath |
        Out-Host
    if ($LASTEXITCODE) { throw "Anti-blind-spot performance gate failed ($LASTEXITCODE)" }
    $blindspot = Get-Content -LiteralPath $blindspotPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($blindspot.schema_version -ne 1 -or !$blindspot.passed -or [int]$blindspot.case_count -lt 7) {
        throw 'Incomplete or failed anti-blind-spot performance sample'
    }
    Add-CellanBlindspotMetrics $metrics $blindspot
    }

    $script:phase = "comparison-$Index"
    [pscustomobject]@{index=$Index; metrics=[pscustomobject]$metrics; shared=$shared.metrics; blindspot=$blindspot; carried=$carried}
}

# Keep the official Release profile unchanged outside this child process.
$overrides = Get-CellanPerformanceOverrides
$prior = @{}
$phase = 'references'
try {
    $prior['CARGO_TARGET_DIR'] = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
    $verifyTarget = Resolve-CellanVerifyTargetDir $repo
    [void][IO.Directory]::CreateDirectory($verifyTarget)
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $verifyTarget, 'Process')
    foreach ($key in $overrides.Keys) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, $overrides[$key], 'Process')
    }
    $machine = Get-CellanPerformanceEnvironment
    if (!$FixedBaseline) { $FixedBaseline = Join-Path $repo 'docs\performance-fixed.json' }
    $fixed = Read-CellanPerformanceReference $FixedBaseline
    Assert-CellanReferenceCoverage $fixed
    $stable = if ($StableBaseline) { Read-CellanPerformanceReference $StableBaseline } else { Get-CellanPreviousRelease $repo }
    if ($stable) {
        # v2.5 predates shared_perf_tests. All subsequent archived reports must have both groups.
        $legacy = $stable.commit -eq '02da6ea5a49867532e792210a845c59880f86256'
        Assert-CellanReferenceCoverage $stable -WaveOnly:$legacy
    }
    if (!$stable) { Write-Warning 'No measured reference for the archived version. Stable comparison unavailable.' }
    $alert = Get-CellanEnvironmentAlert $machine $fixed $stable
    if ($alert) {
        if ($RequireSameEnvironment) { Write-CellanEnvironmentAlert $alert }
        else {
            $diffList = @($alert.references | ForEach-Object { $_.kind }) -join ', '
            $sameList = @(Get-CellanOptionalValue $alert 'comparable') -join ', '
            if ($sameList) {
                Write-Warning "Performance environment differs from $diffList reference ($diffList comparison is ENVIRONMENT only); $sameList reference still matches and remains comparable."
            } else {
                Write-Warning "Performance environment differs from $diffList reference; relative comparisons are ENVIRONMENT only."
            }
        }
    }
    $rules = @(Read-CellanCalibrations (Join-Path $repo 'docs\performance-calibration.json'))
    $runs = @(Invoke-PerformanceSample 1)
    $report = New-CellanPerformanceReport $sha $dirty $machine $runs $fixed $stable $rules
    if ($report.needs_confirmation) {
        $parts = @(Get-CellanRecheckParts $report)
        Write-Host "Repeating first-run outliers twice ($($parts -join ', ')). All raw samples will be retained."
        $runs += @(Invoke-PerformanceSample 2 $parts $runs[0]; Invoke-PerformanceSample 3 $parts $runs[0])
        $report = New-CellanPerformanceReport $sha $dirty $machine $runs $fixed $stable $rules
    }
    if ($alert) { $report | Add-Member -NotePropertyName environment_alert -NotePropertyValue $alert }
    $phase = 'candidate'
    $head = & git -C $repo rev-parse --verify HEAD
    if ($LASTEXITCODE -or $head -cne $sha) { throw 'HEAD changed during performance tests' }
    $changed = [bool](& git -C $repo status --porcelain=v1 --untracked-files=all)
    if ($LASTEXITCODE -or ($changed -and !$dirty)) { throw 'Candidate changed during performance tests' }
    $phase = 'report'
    Write-CellanPerformanceReport $report $out
    foreach ($kind in 'fixed','stable') {
        $comparison = $report.comparisons[$kind]
        Write-Host ("[performance] {0} {1}: compared={2}, alerts={3}, missing or incomparable={4}" -f $kind, $comparison.commit,
            $comparison.compared, $comparison.warnings, $comparison.unverified)
    }
    $severe = @(foreach ($kind in 'fixed','stable') { $report.comparisons[$kind].rows | Where-Object state -eq 'SEVERE' | ForEach-Object { "$kind $($_.metric) $($_.change_pct)%" } })
    if ($severe.Count) {
        Write-Warning ("[performance] Confirmed uncalibrated regressions above 50% need manual review: " + ($severe -join '; '))
    }
    Write-Host "[performance] $($report.verdict) $sha"
} catch {
    $failure = [ordered]@{schema_version=1; commit=$sha; verdict='NO-GO'; failed_phase=$phase}
    $utf8 = [Text.UTF8Encoding]::new($false)
    [IO.File]::WriteAllText((Join-Path $out 'failure.json'), ($failure | ConvertTo-Json), $utf8)
    $reason = "# CELLAN NO-GO`n`nCommit $sha`n`nFailed during $phase. See the command output and completed samples.`n"
    [IO.File]::WriteAllText((Join-Path $out 'report.md'), $reason, $utf8)
    throw
} finally {
    foreach ($key in $prior.Keys) {
        if ($null -eq $prior[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $prior[$key], 'Process')
        }
    }
}
if ($report.verdict -eq 'NO-GO') { exit 2 }
exit 0
