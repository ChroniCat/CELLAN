# Offline synthetic decision tests. No GitHub calls, signing or product data.
#requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'performance-report.ps1')

function Assert-ReportTest($Condition, [string]$Message) {
    if (!$Condition) { throw "Performance test failed: $Message" }
}
function Assert-ReportFailure([scriptblock]$Action, [string]$Expected) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -notlike "*$Expected*") { throw }
        return
    }
    throw "Expected failure: $Expected"
}
foreach ($path in 'Cargo.toml','crates/app/src/main.rs','crates/core/src/model.rs','vendor/x','scripts/verify-main.ps1',
    'scripts/test-shared-performance.ps1','scripts/test-data-integrity.ps1','scripts/arch-baseline.ps1','docs/performance-calibration.json') {
    Assert-ReportTest (Test-CellanPerformanceImpact @('README.md',$path)) $path
}
Assert-ReportTest (!(Test-CellanPerformanceImpact @('AGENTS.md','docs/performance-governance.md'))) 'documentation only'
$legacy = Read-CellanPerformanceReference (Join-Path $PSScriptRoot '..\docs\architecture-baseline-m0.json')
Assert-ReportTest ($legacy.commit -eq '0ff7ad5ee6ed82fcf544fd2df945c4bcbdaf9fab') 'actual performance baseline'
Assert-ReportTest (@($legacy.metrics.PSObject.Properties).Count -eq 51) 'wave metric count'

Assert-CellanReferenceCoverage $legacy -WaveOnly
Assert-ReportFailure { Assert-CellanReferenceCoverage $legacy } 'Missing required reference metric shared.'
Assert-ReportTest (@(Get-CellanRequiredMetricNames).Count -eq 65) 'required metrics'

$machine = [pscustomobject]@{ id=('f' * 64); cpu='Test'; ram_gib=16; os='Test'; rustc='compiler'; build='test' }
$other = [pscustomobject]@{ id=('e' * 64) }
$commit = 'a' * 40
$base = [pscustomobject]@{ commit=('b' * 40); environment=$machine; metrics=[pscustomobject]@{
    'example.ms'=100; 'example.small_ms'=0.5; 'example.zero_ms'=0; 'shared.rss_peak_mb'=100; 'example.rss_delta_mb'=-5
}}
$rule = [pscustomobject]@{ environment=$machine.id; commit=$base.commit; metrics=@('example.ms') }
function New-Sample([double]$Time, [double]$Memory = 100) {
    [pscustomobject]@{
        index=1; metrics=[pscustomobject]@{
            'example.ms'=$Time; 'example.small_ms'=4; 'example.zero_ms'=2; 'shared.rss_peak_mb'=$Memory; 'example.rss_delta_mb'=4
        }
        shared=[pscustomobject]@{join_peak_ms=2; pairs=12; frames=24; gt50=0; frame_peak_ms=5; frame_p95_ms=3; converge_p95_ms=5; rss_peak_mb=$Memory}
    }
}
$normal = New-Sample 110 115
$slow = New-Sample 111
$fast = New-Sample 90
$ok = New-CellanPerformanceReport $commit $false $machine @($normal) $base $base
Assert-ReportTest ($ok.verdict -ceq 'GO' -and $ok.comparisons.fixed.compared -eq 2) 'exact thresholds'
Assert-ReportTest ($ok.comparisons.fixed.rows.state -contains 'SMALL' -and $ok.comparisons.fixed.rows.state -contains 'NONPOSITIVE') 'invalid divisors'
$warn = New-CellanPerformanceReport $commit $false $machine @((New-Sample 111 116)) $base $null
Assert-ReportTest ($warn.verdict -ceq 'GO_WITH_WARNINGS' -and !$warn.needs_confirmation -and $warn.comparisons.fixed.warnings -eq 2) 'uncalibrated warnings'
Assert-ReportTest ($warn.comparisons.stable.unverified -eq 5) 'missing previous release'
$diff = New-CellanPerformanceReport $commit $false $other @($slow) $base $base @($rule)
Assert-ReportTest ($diff.comparisons.fixed.compared -eq 0 -and $diff.comparisons.fixed.unverified -eq 5 -and !$diff.needs_confirmation) 'different hardware'
$first = New-CellanPerformanceReport $commit $false $machine @($slow) $base $base @($rule)
Assert-ReportTest ($first.needs_confirmation) 'repeat first calibrated outlier'
$noise = New-CellanPerformanceReport $commit $false $machine @($slow,$fast,$slow) $base $base @($rule)
Assert-ReportTest ($noise.verdict -ceq 'GO_WITH_WARNINGS' -and !$noise.needs_confirmation) 'non-reproducible outlier'
$failed = New-CellanPerformanceReport $commit $false $machine @($slow,(New-Sample 116),(New-Sample 119)) $base $base @($rule)
Assert-ReportTest ($failed.verdict -ceq 'NO-GO' -and $failed.metrics.'example.ms' -eq 116) 'three confirmed samples'
$transient = New-CellanPerformanceReport $commit $false $machine @($slow,$fast,$fast) $base $null @($rule)
Assert-ReportTest ($transient.comparisons.fixed.transient -eq 1 -and $transient.comparisons.fixed.rows[0].state -eq 'TRANSIENT') 'preserve initial outlier'
$base.metrics.'example.ms' = 1.20
$edge = New-Sample 1.32
$above = New-Sample 1.321
$exact = New-CellanPerformanceReport $commit $false $machine @($edge,$edge,$edge) $base $base @($rule)
Assert-ReportTest ($exact.verdict -eq 'GO' -and $exact.comparisons.fixed.rows[0].change_pct -eq 10) 'fractional threshold equality'
$justAbove = New-CellanPerformanceReport $commit $false $machine @($above,$above,$above) $base $base @($rule)
Assert-ReportTest ($justAbove.verdict -eq 'NO-GO') 'fractional threshold exceeded'
$base.metrics.'example.ms' = 100
$missing = New-Sample 100
$missing.metrics.PSObject.Properties.Remove('example.ms')
Assert-ReportFailure { New-CellanPerformanceReport $commit $false $machine @($missing) $base $base @($rule) } 'Missing calibrated'
Assert-ReportFailure { Get-CellanMedianMetrics @($normal,$normal,$missing) } 'inventory changed'

$root = Join-Path $PSScriptRoot ('..\target\perf-report-test-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($root)
function Get-CellanPerformanceRoot([string]$Repo) { return $Repo }
$calibration = Join-Path $root 'calibration.json'
function Write-TestRules($Rules) {
    [IO.File]::WriteAllText($calibration, (@{schema_version=1;rules=$Rules} | ConvertTo-Json -Depth 5))
}
Write-TestRules @()
Assert-ReportTest (@(Read-CellanCalibrations $calibration).Count -eq 0) 'no calibration'
Write-TestRules @($rule)
Assert-ReportFailure { Read-CellanCalibrations $calibration } 'Unknown calibration metric'
$rule.metrics = @('shared.frame_p95_ms')
Write-TestRules @($rule)
Assert-ReportTest (@(Read-CellanCalibrations $calibration).Count -eq 1) 'valid calibration'
Write-TestRules @($rule,$rule)
Assert-ReportFailure { Read-CellanCalibrations $calibration } 'Duplicate calibration'
$rule.environment = 'any'
Write-TestRules @($rule)
Assert-ReportFailure { Read-CellanCalibrations $calibration } 'Invalid performance calibration rule'

$summary = Join-Path $root 'report.json'
Write-CellanPerformanceReport $failed $root
Assert-ReportFailure { Read-CellanPerformanceReference $summary } 'Unsuccessful'
Write-CellanPerformanceReport $ok $root
$roundtrip = Read-CellanPerformanceReference $summary
Assert-ReportTest ($roundtrip.commit -ceq $commit -and $roundtrip.metrics.'example.ms' -eq 110) 'JSON roundtrip'
Assert-ReportTest ((Get-Content -LiteralPath (Join-Path $root 'report.md') -Raw -Encoding UTF8) -match 'example.ms') 'Markdown report'
$withBlindspot = New-Sample 110 115
$withBlindspot | Add-Member -NotePropertyName blindspot -NotePropertyValue ([pscustomobject]@{
    schema_version = 1
    passed = $true
    case_count = 1
    cases = @(
        [pscustomobject]@{
            case = 'rich_collab_host_idle_frames'
            label = '富对象协作 Host 空闲/悬停 60 帧零重哈希'
            passed = $true
            metrics = [pscustomobject]@{ frame_p95_ms = 2.4; frame_peak_ms = 6.1; idle_rehash_count = 0 }
        }
    )
})
$bsReport = New-CellanPerformanceReport $commit $false $machine @($withBlindspot) $base $base
Write-CellanPerformanceReport $bsReport $root
$bsMd = Get-Content -LiteralPath (Join-Path $root 'report.md') -Raw -Encoding UTF8
Assert-ReportTest ($bsMd -match '## 反盲区专项门禁' -and $bsMd -match 'rich_collab_host_idle_frames' -and $bsMd -match 'idle_rehash_count=0') 'Markdown blindspot gate section'
Write-CellanPerformanceReport $ok $root
Assert-ReportFailure { Save-CellanReleasePerformance $root $commit $summary } 'Missing required reference metric'
$complete = $legacy.metrics
foreach ($key in (Get-CellanSharedMetricNames)) { $complete | Add-Member -NotePropertyName "shared.$key" -NotePropertyValue 5 }
$roundtrip.metrics = $complete
$roundtrip.runs[0].metrics = $complete
[IO.File]::WriteAllText($summary, ($roundtrip | ConvertTo-Json -Depth 10))
Assert-ReportFailure { Save-CellanReleasePerformance $root $base.commit $summary } 'Publication and performance report differ'
Save-CellanReleasePerformance $root $commit $summary
Assert-ReportTest ($null -eq (Get-CellanPreviousRelease $root)) 'unpublished measurement not selected'
[void][IO.Directory]::CreateDirectory((Join-Path $root 'dist\CELLAN'))
$archive = Join-Path $root 'dist\CELLAN\版本.txt'
[IO.File]::WriteAllText($archive, "Git: $commit`n")
Assert-ReportTest ((Get-CellanPreviousRelease $root).commit -ceq $commit) 'select by archived commit'
[IO.File]::WriteAllText($archive, "Git: $($base.commit)`n")
Assert-ReportTest ($null -eq (Get-CellanPreviousRelease $root)) 'do not select another version'

# Shared verification target resolution & cargo PATH helper checks
$expectedVerifyTarget = [IO.Path]::GetFullPath((Join-Path $root '.worktrees\.release-cache\verify-target'))
Assert-ReportTest ((Get-CellanSharedVerifyTargetDir $root) -ceq $expectedVerifyTarget) 'shared verify target path'
$savedTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
try {
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $null, 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq $expectedVerifyTarget) 'default shared verify target when unset'
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', '   ', 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq $expectedVerifyTarget) 'default shared verify target when whitespace'
    $customTarget = Join-Path $root 'custom-target'
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', ($customTarget -replace '\\', '/'), 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq ([IO.Path]::GetFullPath($customTarget))) 'explicit CARGO_TARGET_DIR override'
} finally {
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $savedTargetDir, 'Process')
}
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path -LiteralPath $cargoBin) {
    $savedPath = [Environment]::GetEnvironmentVariable('PATH', 'Process')
    try {
        [Environment]::SetEnvironmentVariable('PATH', 'C:\Windows\System32', 'Process')
        Ensure-CellanCargoPath
        $afterFirst = [Environment]::GetEnvironmentVariable('PATH', 'Process')
        Assert-ReportTest ($afterFirst.StartsWith("$cargoBin;", [System.StringComparison]::OrdinalIgnoreCase)) 'Ensure-CellanCargoPath prepends .cargo\bin'
        Ensure-CellanCargoPath
        $afterSecond = [Environment]::GetEnvironmentVariable('PATH', 'Process')
        Assert-ReportTest ($afterSecond -ceq $afterFirst) 'Ensure-CellanCargoPath is idempotent'
    } finally {
        [Environment]::SetEnvironmentVariable('PATH', $savedPath, 'Process')
    }
}

# Admission records let publish.ps1 reuse a Gate and scorecard that passed for exactly the same commit.
$gitRepo = Join-Path $root 'admission-repo'
[void][IO.Directory]::CreateDirectory($gitRepo)
& git -C $gitRepo init -q
if ($LASTEXITCODE) { throw 'git init failed' }
foreach ($message in 'main','candidate') {
    & git -C $gitRepo -c user.name=cellan -c user.email=cellan@example.invalid -c commit.gpgsign=false commit -q --allow-empty -m $message
    if ($LASTEXITCODE) { throw 'git commit failed' }
}
$candidate = & git -C $gitRepo rev-parse HEAD
$mainTip = & git -C $gitRepo rev-parse HEAD~1
$store = Join-Path $root 'admission-store'
$admissionMachine = [pscustomobject][ordered]@{ cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc test' }
function Write-TestGate([string]$Path, [string]$Commit, [string]$Base, [string]$FailedSuite = '') {
    $suites = @(
        [ordered]@{ suite='sheetcore (compile gate tests)'; status='BUILD_OK'; passed=0; failed=0; ignored=0 }
        [ordered]@{ suite='app::arch_guard_tests'; status='PASS'; passed=27; failed=0; ignored=0 }
        [ordered]@{ suite='app::m6_'; status='PASS'; passed=21; failed=0; ignored=0 }
        [ordered]@{ suite='scripts/test-data-integrity.ps1'; status='PASS'; passed=207; failed=0; ignored=0 }
    )
    if ($FailedSuite) { $suites += [ordered]@{ suite=$FailedSuite; status='FAIL'; passed=1; failed=1; ignored=0 } }
    $gate = [ordered]@{ schema_version=1; mode='Gate'; commit=$Commit; diff_base=$Base; gate=[ordered]@{
        strict_ratchet=$true; total_suites_passed=30; total_passed=2035; total_ignored=4; suites=$suites } }
    [IO.File]::WriteAllText($Path, ($gate | ConvertTo-Json -Depth 8))
}
$gatePath = Join-Path $root 'gate.json'
Write-TestGate $gatePath $candidate $mainTip
$scorecard = Join-Path $root 'candidate-report.json'
$roundtrip.commit = $candidate
$roundtrip.environment = [pscustomobject][ordered]@{
    id=('f' * 64); cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc test'; build='test'
}
$roundtrip.comparisons.stable.commit = $base.commit
[IO.File]::WriteAllText($scorecard, ($roundtrip | ConvertTo-Json -Depth 10))
function Find-TestAdmission($Machine = $admissionMachine, [string]$Stable = $base.commit, [string]$RequiredBase = '') {
    Get-CellanReusableAdmission -Store $store -Repo $gitRepo -Commit $candidate -Environment $Machine -StableCommit $Stable -RequiredDiffBase $RequiredBase
}

Assert-ReportTest ($null -eq (Find-TestAdmission)) 'no admission recorded'
Assert-ReportFailure { Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $candidate -GatePath $gatePath -Environment $admissionMachine -Source test } 'Invalid or incomplete admission report'
Assert-ReportFailure { Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $mainTip -GatePath $gatePath -PerformanceReport $summary -Environment $admissionMachine -Source test } 'Incomplete performance admission'
$failedGate = Join-Path $root 'failed-gate.json'
Write-TestGate $failedGate $candidate $mainTip 'app::m4_e2e_invariant_tests'
Assert-ReportFailure { Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $mainTip -GatePath $failedGate -Environment $admissionMachine -Source test } 'failed suites'

$recordDir = Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $mainTip -GatePath $gatePath -PerformanceReport $scorecard -Environment $admissionMachine -Source test
Assert-ReportTest ($recordDir -ceq (Join-Path $store $candidate)) 'record stored per commit'
$reused = Find-TestAdmission
Assert-ReportTest ($reused -and $reused.DiffBase -ceq $mainTip -and $reused.Gate.total_suites_passed -eq 30) 'reuse the recorded Gate'
Assert-ReportTest ($reused.PerformanceReport -and $reused.PerformanceVerdict -ceq 'GO') 'reuse the recorded scorecard'
Assert-ReportTest ((Find-TestAdmission -RequiredBase $mainTip).PerformanceReport) 'requested diff base matches'
Assert-ReportTest ($null -eq (Find-TestAdmission -RequiredBase ('c' * 40))) 'requested diff base differs'
$newer = Find-TestAdmission -Stable ('d' * 40)
Assert-ReportTest ($newer -and !$newer.PerformanceReport) 'remeasure after a newer stable release'
$otherToolchain = [pscustomobject][ordered]@{ cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc other' }
Assert-ReportTest ($null -eq (Find-TestAdmission -Machine $otherToolchain)) 'other Rust toolchain'
$storedGate = Join-Path $recordDir 'gate.json'
$intact = [IO.File]::ReadAllText($storedGate)
[IO.File]::WriteAllText($storedGate, $intact.Replace('2035', '2036'))
Assert-ReportTest ($null -eq (Find-TestAdmission)) 'modified Gate report'
[IO.File]::WriteAllText($storedGate, $intact)
Assert-ReportTest ((Find-TestAdmission).PerformanceReport) 'restored Gate report'

$selfBased = Join-Path $root 'self-gate.json'
Write-TestGate $selfBased $candidate $candidate
[void](Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $candidate -GatePath $selfBased -Environment $admissionMachine -Source test)
Assert-ReportTest ($null -eq (Find-TestAdmission)) 'diff base must precede the commit'
[void](Save-CellanAdmissionRecord -Store $store -Commit $candidate -DiffBase $mainTip -GatePath $gatePath -Environment $admissionMachine -Source test)
$gateOnly = Find-TestAdmission
Assert-ReportTest ($gateOnly -and !$gateOnly.PerformanceReport) 'Gate without scorecard'

(Get-Item -LiteralPath $recordDir).LastWriteTimeUtc = [datetime]::UtcNow.AddDays(-2)
$olderGate = Join-Path $root 'older-gate.json'
Write-TestGate $olderGate $mainTip ('c' * 40)
[void](Save-CellanAdmissionRecord -Store $store -Commit $mainTip -DiffBase ('c' * 40) -GatePath $olderGate -Environment $admissionMachine -Source test -Keep 1)
Assert-ReportTest (!(Test-Path -LiteralPath $recordDir) -and (Test-Path -LiteralPath (Join-Path $store $mainTip))) 'keep only the newest records'
Assert-ReportTest (@(Get-ChildItem -LiteralPath $store -Directory).Count -eq 1) 'no staging leftovers'

Write-Host "Performance report checks passed ($($PSVersionTable.PSVersion))"
