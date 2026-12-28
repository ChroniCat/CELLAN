# Offline synthetic decision tests. No GitHub calls, signing or product data.
#requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'performance-report.ps1')
# Windows PowerShell started below PowerShell 7 may lack this command: no check may depend on it.
function Get-FileHash { throw 'Get-FileHash is not available' }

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
    'scripts/pgo-profile.ps1','scripts/candidate-state.ps1','scripts/pgo_collect.ps1',
    'scripts/test-shared-performance.ps1','scripts/test-data-integrity.ps1','scripts/publish.ps1','scripts/update-service.ps1','scripts/integrity-manifests/app-arch-ui.txt','scripts/arch-baseline.ps1','docs/performance-calibration.json') {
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
function New-Sample([double]$Time, [double]$Memory = 100, [double]$Small = 1.4, [double]$Zero = 0.9) {
    [pscustomobject]@{
        index=1; metrics=[pscustomobject]@{
            'example.ms'=$Time; 'example.small_ms'=$Small; 'example.zero_ms'=$Zero; 'shared.rss_peak_mb'=$Memory; 'example.rss_delta_mb'=4
        }
        shared=[pscustomobject]@{join_peak_ms=2; pairs=12; frames=24; gt50=0; frame_peak_ms=5; frame_p95_ms=3; converge_p95_ms=5; rss_peak_mb=$Memory}
    }
}
$normal = New-Sample 110 115
$slow = New-Sample 111
$fast = New-Sample 90
$ok = New-CellanPerformanceReport $commit $false $machine @($normal) $base $base
Assert-ReportTest ($ok.verdict -ceq 'GO' -and $ok.comparisons.fixed.compared -eq 4) 'exact thresholds'
Assert-ReportTest ($ok.comparisons.fixed.rows.state -notcontains 'SMALL' -and $ok.comparisons.fixed.rows.state -contains 'NONPOSITIVE') 'joint floor compares sub-millisecond and zero baselines'
$warn = New-CellanPerformanceReport $commit $false $machine @((New-Sample 111 116)) $base $null
Assert-ReportTest ($warn.verdict -ceq 'GO_WITH_WARNINGS' -and $warn.needs_confirmation -and $warn.comparisons.fixed.warnings -eq 2) 'uncalibrated outliers are rechecked'
Assert-ReportTest (@(Get-CellanRecheckParts $warn) -join ',' -ceq 'wave,shared') 'recheck only the parts with outliers'
# F65: sub-millisecond and zero baselines can no longer regress without bound.
$smallSlow = New-Sample 100 100 1.6 1.1
$floorFirst = New-CellanPerformanceReport $commit $false $machine @($smallSlow) $base $base
Assert-ReportTest ($floorFirst.needs_confirmation -and @($floorFirst.comparisons.fixed.rows | Where-Object state -eq 'RECHECK').Count -eq 2) 'small and zero baselines exceed the 1 ms floor'
Assert-ReportTest ((@(Get-CellanRecheckParts $floorFirst) -join ',') -ceq 'wave') 'wave-only recheck'
$floorEdge = New-CellanPerformanceReport $commit $false $machine @((New-Sample 100 100 1.5 1.0)) $base $base
Assert-ReportTest ($floorEdge.verdict -ceq 'GO' -and !$floorEdge.needs_confirmation) 'joint floor equality is not a regression'
$severe = New-CellanPerformanceReport $commit $false $machine @($smallSlow,$smallSlow,$smallSlow) $base $base
$severeRow = $severe.comparisons.fixed.rows | Where-Object metric -eq 'example.small_ms'
Assert-ReportTest ($severe.verdict -ceq 'GO_WITH_WARNINGS' -and $severeRow.state -ceq 'SEVERE' -and $severe.comparisons.fixed.severe -eq 1) 'confirmed large uncalibrated regression is SEVERE, not NO-GO'
$zeroRow = $severe.comparisons.fixed.rows | Where-Object metric -eq 'example.zero_ms'
Assert-ReportTest ($zeroRow.state -ceq 'WARN' -and $null -eq $zeroRow.change_pct) 'zero baseline bounded by the floor'
$moderate = New-CellanPerformanceReport $commit $false $machine @((New-Sample 120),(New-Sample 125),(New-Sample 140)) $base $base
Assert-ReportTest (($moderate.comparisons.fixed.rows | Where-Object metric -eq 'example.ms').state -ceq 'WARN' -and $moderate.verdict -ceq 'GO_WITH_WARNINGS') 'moderate uncalibrated regression warns'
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
$base.metrics.'example.ms' = 12.0
$edge = New-Sample 13.2
$above = New-Sample 13.201
$exact = New-CellanPerformanceReport $commit $false $machine @($edge,$edge,$edge) $base $base @($rule)
Assert-ReportTest ($exact.verdict -eq 'GO' -and $exact.comparisons.fixed.rows[0].change_pct -eq 10) 'fractional threshold equality'
$justAbove = New-CellanPerformanceReport $commit $false $machine @($above,$above,$above) $base $base @($rule)
Assert-ReportTest ($justAbove.verdict -eq 'NO-GO') 'fractional threshold exceeded'
$base.metrics.'example.ms' = 100
# F69: blindspot ms/MiB measurements join the relative comparison; counts stay hard limits only.
$bsMetrics = [ordered]@{}
Add-CellanBlindspotMetrics $bsMetrics ([pscustomobject]@{ cases=@([pscustomobject]@{ case='ctrl_a_axis_anti_explosion'; metrics=[pscustomobject]@{ elapsed_ms=58.9; rss_delta_mb=3; explicit_tail_styles=0 } }) })
Assert-ReportTest (($bsMetrics.Keys -join ',') -ceq 'blindspot_ctrl_a_axis_anti_explosion.elapsed_ms,blindspot_ctrl_a_axis_anti_explosion.rss_delta_mb') 'blindspot metric names'
Assert-ReportTest ((Get-CellanMetricPart 'blindspot_x.frame_p95_ms') -ceq 'blindspot' -and (Get-CellanMetricPart 'shared.frame_p95_ms') -ceq 'shared' -and (Get-CellanMetricPart 'sort_200k_x10.total_ms') -ceq 'wave') 'metric parts'
# F64: an environment change is explained, never turned into NO-GO.
$moved = [pscustomobject]@{ id=('e' * 64); cpu='Test'; processors=8; ram_gib=16; os='Other'; rustc='compiler'; build='test' }
$alert = Get-CellanEnvironmentAlert $moved $base $null
Assert-ReportTest ($alert -and $alert.references[0].kind -ceq 'fixed' -and @($alert.references[0].differences.field) -contains 'os') 'environment alert lists differing fields'
Assert-ReportTest ($null -eq (Get-CellanEnvironmentAlert $machine $base $base)) 'no alert on the same environment'
$movedReport = New-CellanPerformanceReport $commit $false $moved @((New-Sample 500)) $base $base
Assert-ReportTest ($movedReport.verdict -ceq 'GO_WITH_WARNINGS' -and !$movedReport.needs_confirmation) 'ENVIRONMENT never blocks'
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
$rule.metrics = @('shared.frame_p95_ms', 'blindspot_ctrl_a_axis_anti_explosion.elapsed_ms', 'autofilter_50k_x6.filter_apply_ms', 'app_real_single_edit_30frames.frame_p95_ms')
Write-TestRules @($rule)
Assert-ReportTest (@(Read-CellanCalibrations $calibration).Count -eq 1) 'valid calibration (core/shared/blindspot/extended)'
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
# Verify SEVERE table includes source column and environment_alert renders cleanly
$severe | Add-Member -NotePropertyName environment_alert -NotePropertyValue $alert
Write-CellanPerformanceReport $severe $root
$severeMd = Get-Content -LiteralPath (Join-Path $root 'report.md') -Raw -Encoding UTF8
Assert-ReportTest ($severeMd -match '## 需人工复核的大幅退化' -and $severeMd -match '\| 固定 \| example\.small_ms \|' -and $severeMd -match '\| 稳定 \| example\.small_ms \|') 'SEVERE table separates fixed and stable sources'
Assert-ReportTest ($severeMd -match '## 环境变更提醒' -and $severeMd -match 'os') 'Markdown environment alert section'
# F64: test-performance-ab.ps1 dry-run and same-commit rejection
function Invoke-ScriptExpectFailure([string]$ScriptPath, [string[]]$ScriptArgs, [string]$Expected) {
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ScriptPath @ScriptArgs 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
    }
    $text = ($out | Out-String)
    Assert-ReportTest ($code -ne 0 -and $text -match $Expected) "expected failure '$Expected' for $(Split-Path -Leaf $ScriptPath) (exit=$code, out=$text)"
}
$abOut = Join-Path $root 'ab-dryrun'
$abScript = Join-Path $PSScriptRoot 'test-performance-ab.ps1'
& powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $abScript -BaseRef 'HEAD~1' -HeadRef 'HEAD' -OutDirectory $abOut -DryRun | Out-Null
Assert-ReportTest ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath (Join-Path $abOut 'plan.json') -PathType Leaf)) 'A/B dry-run writes plan.json'
$abPlan = Get-Content -LiteralPath (Join-Path $abOut 'plan.json') -Raw -Encoding UTF8 | ConvertFrom-Json
Assert-ReportTest ($abPlan.mode -ceq 'same_host_ab' -and $abPlan.base_commit -cne $abPlan.head_commit) 'A/B plan resolves distinct commits'
$abSameOut = Join-Path $root 'ab-same'
Invoke-ScriptExpectFailure $abScript @('-BaseRef', 'HEAD', '-HeadRef', 'HEAD', '-OutDirectory', $abSameOut, '-DryRun') 'same commit'
# F71: publish.ps1 enforces -SkipReason with -SkipAdmission
$pubScript = Join-Path $PSScriptRoot 'publish.ps1'
Invoke-ScriptExpectFailure $pubScript @('-SkipAdmission') '-SkipAdmission requires -SkipReason'
Invoke-ScriptExpectFailure $pubScript @('-SkipReason', 'urgent') '-SkipReason is only valid together with -SkipAdmission'
Invoke-ScriptExpectFailure $pubScript @('-NoSkipLabel') '-NoSkipLabel is only valid together with -SkipAdmission'
# Syntax parse verification for modified PowerShell scripts
foreach ($psName in 'arch-baseline.ps1','performance-inventory.ps1','performance-report.ps1','test-performance.ps1','test-performance-ab.ps1','verify-main.ps1','publish.ps1','update-service.ps1') {
    $parseErrs = $null
    [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $psName), [ref]$null, [ref]$parseErrs)
    Assert-ReportTest ($parseErrs.Count -eq 0) "PowerShell syntax check failed for $psName"
}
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
# F70/F71: a release published without admission names the stable commit it carried forward.
$unmeasured = 'c' * 40
[IO.File]::WriteAllText($archive, "CELLAN v9.99`nGit: $unmeasured`nAdmission: SKIPPED`nPerformanceStable: $commit`n")
$carried = Get-CellanPreviousRelease $root
Assert-ReportTest ($carried.commit -ceq $commit -and $carried.carried_for -ceq $unmeasured) 'follow the explicit stable pointer'
$carriedReport = New-CellanPerformanceReport $commit $false $machine @((New-Sample 100)) $base $carried
Assert-ReportTest ($carriedReport.comparisons.stable.carried_pointer -ceq $unmeasured) 'report names the unmeasured release'
[IO.File]::WriteAllText($archive, "CELLAN v9.99`nGit: $unmeasured`nAdmission: SKIPPED`nPerformanceStable: $($base.commit)`n")
Assert-ReportTest ($null -eq (Get-CellanPreviousRelease $root)) 'pointer without a scorecard stays unavailable'
[IO.File]::WriteAllText($archive, "CELLAN v9.99`nGit: $unmeasured`n")
Assert-ReportTest ($null -eq (Get-CellanPreviousRelease $root)) 'no pointer, no fallback to the newest report'
$bundled = @(Get-CellanBundledStableReferences (Join-Path $PSScriptRoot '..'))
Assert-ReportTest ($bundled.Count -eq 2 -and $bundled[0].commit -ceq '0059d6773fe97fbc4a28563063ab2ccf96118b66') 'bundled default is the archived v2.11 scorecard'
Assert-CellanReferenceCoverage $bundled[0]

$abc = Join-Path $root 'abc.txt'
[IO.File]::WriteAllText($abc, 'abc')
Assert-ReportTest ((Get-CellanFileSha256 $abc) -ceq 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad') 'SHA-256 of a known text'

# Per-worktree verification target resolution & cargo PATH helper checks
$expectedVerifyTarget = [IO.Path]::GetFullPath((Join-Path $root 'target'))
Assert-ReportTest ((Get-CellanWorktreeTargetDir $root) -ceq $expectedVerifyTarget) 'verify target stays in the worktree'
Assert-ReportTest ((Get-CellanWorktreeTargetDir "$root-b") -cne $expectedVerifyTarget) 'worktrees never share a verify target'
$publishText = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'publish.ps1'))
Assert-ReportTest ($publishText -notmatch 'release-cache\\(verify|dist)-target') 'publish builds the package in its own worktree'
$savedTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
try {
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $null, 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq $expectedVerifyTarget) 'default worktree verify target when unset'
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', '   ', 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq $expectedVerifyTarget) 'default worktree verify target when whitespace'
    $customTarget = Join-Path $root 'custom-target'
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', ($customTarget -replace '\\', '/'), 'Process')
    Assert-ReportTest ((Resolve-CellanVerifyTargetDir $root) -ceq ([IO.Path]::GetFullPath($customTarget))) 'explicit CARGO_TARGET_DIR override'
    foreach ($foreignTarget in "$root-b\target", (Join-Path $root '.worktrees\.release-cache\verify-target')) {
        [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $foreignTarget, 'Process')
        $foreignWarning = @()
        $resolved = Resolve-CellanVerifyTargetDir $root -WarningVariable foreignWarning -WarningAction SilentlyContinue
        Assert-ReportTest ($resolved -ceq [IO.Path]::GetFullPath($foreignTarget) -and $foreignWarning.Count -eq 1) "warn about $foreignTarget"
    }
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
function Test-PublishBuildPlan {
    function Ensure-CellanCargoPath {}
    function Get-ItemProperty { [pscustomobject]@{ProcessorNameString='Test CPU'} }
    function Get-CimInstance { [pscustomobject]@{TotalPhysicalMemory=16GB} }
    function rustc { $global:LASTEXITCODE=0; 'rustc test' }
    $original = Save-AndClearCargoBuildEnv
    try {
        $env:CARGO_PROFILE_RELEASE_OPT_LEVEL='1'
        $expected = Get-CellanAdmissionEnvironment
        [void](Save-AndClearCargoBuildEnv)
        $overrides = Get-CellanPerformanceOverrides
        Assert-ReportTest ($overrides.Count -eq 4) 'performance overrides'
        foreach ($entry in $overrides.GetEnumerator()) {
            [Environment]::SetEnvironmentVariable($entry.Key,$entry.Value,'Process')
        }
        $actual = Get-CellanPerformanceEnvironment
        Assert-ReportTest ($actual.id -ceq $expected.id) 'publish projects the real scorecard settings'
        $env:CARGO_PROFILE_RELEASE_OPT_LEVEL='1'
        $other = Get-CellanPerformanceEnvironment
        Assert-ReportTest ($other.id -cne $expected.id) 'measurements with inherited options are distinct'
        return $expected.id
    } finally { Restore-CargoBuildEnv $original }
}
$expectedBuild = Test-PublishBuildPlan
$admissionMachine = [pscustomobject][ordered]@{ id=$expectedBuild; cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc test' }
function Write-TestGate([string]$Path, [string]$Commit, [string]$Base, [string]$FailedSuite = '') {
    $suites = @(
        [ordered]@{suite='sheetcore (compile gate tests)';status='BUILD_OK';passed=0;failed=0;ignored=0}
        [ordered]@{suite='app::arch_guard_tests';status='PASS';passed=27;failed=0;ignored=0}
        [ordered]@{suite='app::m6_';status='PASS';passed=21;failed=0;ignored=0}
        [ordered]@{suite='scripts/test-data-integrity.ps1';status='PASS';passed=207;failed=0;ignored=0}
        [ordered]@{suite='synthetic-a';status='PASS';passed=5;failed=0;ignored=0}
        [ordered]@{suite='synthetic-b';status='PASS';passed=3;failed=0;ignored=0;reused=2}
        [ordered]@{suite='app::find_navigation';status='PASS';passed=8;failed=0;ignored=1;
                   ignored_names=@('find_navigation::tests::benchmark_large_replace_ui_commit')}
    )
    for ($i=1; $i -le 24; $i++) {
        $suites += [ordered]@{suite="synthetic-$i";status='PASS';passed=10;failed=0;ignored=0}
    }
    $totals = Get-CellanGateTotals $suites
    Assert-ReportTest ($totals.total_suites_passed -eq 30 -and $totals.total_passed -eq 509 -and
        $totals.total_ignored -eq 1) 'sum only executions and named ignores'
    if ($FailedSuite) { $suites += [ordered]@{ suite=$FailedSuite; status='FAIL'; passed=1; failed=1; ignored=0 } }
    $gate = [ordered]@{ schema_version=1; mode='Gate'; commit=$Commit; diff_base=$Base; gate=[ordered]@{
        strict_ratchet=$true; total_suites_passed=30; total_passed=509; total_ignored=1; suites=$suites } }
    [IO.File]::WriteAllText($Path, ($gate | ConvertTo-Json -Depth 8))
}
$gatePath = Join-Path $root 'gate.json'
Write-TestGate $gatePath $candidate $mainTip
function Test-RejectedGate([scriptblock]$Change) {
    $raw = [IO.File]::ReadAllText($gatePath) | ConvertFrom-Json
    $g = $raw.gate
    $rows = $g.suites
    & $Change
    $other = Join-Path $root 'inconsistent.json'
    [IO.File]::WriteAllText($other,($raw | ConvertTo-Json -Depth 8))
    Assert-ReportFailure { Assert-CellanGateReport $other $candidate $mainTip } ''
}
Test-RejectedGate { $rows[0].passed=1 }
Test-RejectedGate { $rows[4] | Add-Member -NotePropertyName ignored_names -NotePropertyValue @('x') }
Test-RejectedGate { $rows[5].reused=$null }
Test-RejectedGate { $g.strict_ratchet='true' }
Test-RejectedGate { $g.total_passed='509' }
Test-RejectedGate { $g.total_passed=511 }
Test-RejectedGate { $g.total_ignored=0 }
Test-RejectedGate { $g.suites=$rows[0..3] }
Test-RejectedGate { $rows[2].suite=$rows[1].suite }
Test-RejectedGate { $rows[3].ignored=1; $g.total_ignored=2 }
Test-RejectedGate { $rows[6].ignored_names='x' }
Test-RejectedGate { $rows[4].failed=$false }
Test-RejectedGate { $rows[4].passed=5.4 }
Test-RejectedGate { $rows[5].reused=4; $g.total_passed=507 }
Test-RejectedGate { $rows[5].reused=-1; $g.total_passed=512 }
Test-RejectedGate { $rows[5].reused='2' }
Test-RejectedGate { $rows[6].ignored_names=@('wrong') }
Test-RejectedGate { $g.total_suites_passed=31 }
Test-RejectedGate { $rows[2].passed=20; $g.total_passed=508 }

$scorecard = Join-Path $root 'candidate-report.json'
$roundtrip.commit = $candidate
$roundtrip.environment = [pscustomobject][ordered]@{
    id=$expectedBuild; cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc test'; build='test'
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
$otherBuild = $admissionMachine | Select-Object *
$otherBuild.id='a'*64
$buildMiss = Find-TestAdmission -Machine $otherBuild
Assert-ReportTest ($buildMiss -and !$buildMiss.PerformanceReport) 'wrong performance settings remeasure performance only'
$otherBuild.PSObject.Properties.Remove('id')
$unknownBuild = Find-TestAdmission -Machine $otherBuild
Assert-ReportTest ($unknownBuild -and !$unknownBuild.PerformanceReport) 'unknown performance settings'
$unknownStable = Find-TestAdmission -Stable ''
Assert-ReportTest ($unknownStable -and !$unknownStable.PerformanceReport) 'missing stable reference'

Assert-ReportTest ($null -eq (Find-TestAdmission -RequiredBase ('c' * 40))) 'requested diff base differs'
$newer = Find-TestAdmission -Stable ('d' * 40)
Assert-ReportTest ($newer -and !$newer.PerformanceReport) 'remeasure after a newer stable release'
$otherToolchain = [pscustomobject][ordered]@{ cpu='Test CPU'; processors=8; ram_gib=16; os='Test OS'; rustc='rustc other' }
Assert-ReportTest ($null -eq (Find-TestAdmission -Machine $otherToolchain)) 'other Rust toolchain'
$storedGate = Join-Path $recordDir 'gate.json'
$intact = [IO.File]::ReadAllText($storedGate)
[IO.File]::WriteAllText($storedGate, $intact + ' ')
Assert-ReportTest ([IO.File]::ReadAllText($storedGate) -cne $intact) 'hash fixture changed'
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
