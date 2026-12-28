#requires -Version 5.1
<#
.SYNOPSIS
Run on the current clean checkout to capture a baseline, then compare a prepared
candidate worktree. Both worktrees must already contain the dependency changes
they intend to test. No lockfile updates, downloads, or publication take place.
.EXAMPLE
.\scripts\verify-monty-upgrade.ps1 -OutJson .\target\before.json
.\scripts\verify-monty-upgrade.ps1 -CandidateRoot .\.worktrees\monty-update -BaselineJson .\target\before.json -OutJson .\target\after.json -FailOnRegression
#>
[CmdletBinding()]
param(
    [string]$CandidateRoot,
    [string]$BaselineJson,
    [string]$OutJson,
    [ValidateRange(1, 30)][int]$Repeat = 3,
    [switch]$DebugBuild,
    [switch]$Development,
    [ValidateRange(0, 10000)][double]$PerfTimeWarnPct = 10,
    [ValidateRange(0, 10000)][double]$PerfMemWarnPct = 15,
    [switch]$FailOnRegression
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'registered-tests.ps1')
if (!$CandidateRoot) { $CandidateRoot = Split-Path -Parent $PSScriptRoot }
$root = (Resolve-Path -LiteralPath $CandidateRoot).Path
$run = Join-Path $root ('target\monty-' + [guid]::NewGuid().ToString('N'))
if (!$OutJson) { $OutJson = Join-Path $run 'report.json' }
$outPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutJson)
if ([IO.Path]::GetExtension($outPath) -ne '.json' -or (Test-Path -LiteralPath $outPath)) {
    throw "Choose a new .json report file. Existing files will not be overwritten: $outPath"
}
if ($Development -and $BaselineJson) { throw 'Development results are diagnostic only. Use a clean worktree for comparison.' }
if ($FailOnRegression -and !$BaselineJson) { throw '-FailOnRegression requires -BaselineJson.' }
$baseline = if ($BaselineJson) { Get-Content -LiteralPath $BaselineJson -Raw -Encoding UTF8 | ConvertFrom-Json }
$profile = if ($DebugBuild) { 'debug' } else { 'release' }
$expected = [ordered]@{ photos_by_id = 1000; summarize_books = 100; clean_rows = 100000; split_exports = 10000 }
$probe = 'ai_sandbox::runtime::tests::monty_capability_report'
$required = @(
    'ai_sandbox::runtime::tests::monty_checkpoint_and_values_roundtrip'
    'ai_sandbox::core_tests::core_protocol_defaults_progress_and_serde_compat'
    'ai_sandbox::core_tests::core_warm_session_persists_state_recovers_script_error_and_dies_on_timeout'
    'ai_sandbox::core_tests::core_warm_session_rolls_back_failed_and_rejected_snippets_without_replaying_host_calls'
    'ai_sandbox::tests::warm_sandbox_session_persistence_error_recovery_timeouts_cancel_and_zero_orphans'
    'ai_sandbox::tests::wb_insert_images_parallel_batch_order_fits_limits_xlsx_roundtrip_and_undo'
    'ai_sandbox::host_ops::image_batch_tests::embedded_batch_rejects_conflict_and_preserves_existing_assets'
    'ai_sandbox::host_ops::image_batch_tests::embedded_batch_room_sync_undo_redo_and_guest_rejection'
    'ai_agent::turn::python_run::tests::python_failed_retry_and_rejected_commit_restore_variables_and_exports'
    'ai_runtime::sandbox_backend::tests::monty_slices_retry_pressure_at_committed_cursor_without_replay'
    'ai_runtime::sandbox_backend::tests::monty_slices_keep_failed_export_receipts_and_stop_on_file_mismatch'
    'ai_agent::workflow_tests::monty_slices_recalculate_before_the_next_batch_reads_formulas'
    'ai_agent::workflow_tests::codex_internalized_slice_batching_and_rollout_resume_e2e'
    'ai_agent::native_plan::tests::key_index_preserves_order_and_excludes_every_ambiguous_row'
    'ai_agent::workflow_tests::business_skills_separate_preview_and_export_without_copying_user_text'
    'ai_sandbox::preflight::tests::preflight_compiles_without_running_and_checks_literal_arguments'
    'ai_agent::turn::tests::python_preflight_refuses_invalid_script_before_confirmation'
    'ai_agent::turn::tests::match_keys_runs_in_real_worker_and_preserves_ambiguous_rows'
)
if ($required.Count -lt 18) { throw 'At least 18 Monty regressions are required.' }

function Get-Checkout {
    $sha = git rev-parse HEAD
    if ($LASTEXITCODE -or $sha -cnotmatch '^[a-f0-9]{40}$') { throw 'Unable to resolve Git revision.' }
    $changes = @(git status --porcelain --untracked-files=all)
    if ($LASTEXITCODE -or (!$Development -and $changes.Count)) { throw 'A clean committed worktree is required.' }
    return $sha
}

function Get-ResolvedVersions {
    # Direct dependency identities from the same locked package graph as the tests.
    $lines = @(& $cargo tree @package --depth 1 --prefix none --format '{p}')
    if ($LASTEXITCODE) { throw 'Unable to resolve the offline, locked dependency graph.' }
    $versions = [ordered]@{}
    foreach ($name in 'monty', 'monty-types', 'monty-fs') {
        $rows = @($lines -cmatch "^$name v")
        if ($rows.Count -ne 1 -or $rows[0] -cnotmatch '^[-a-z]+ v([0-9]+\.[0-9]+\.[0-9]+(?:[-+]\S+)?)$') {
            throw "Missing, ambiguous or non-registry dependency: $name"
        }
        $versions[$name] = $Matches[1]
    }
    return $versions
}

function Get-CapabilityMap($caps) {
    $map = [Collections.Generic.Dictionary[string,bool]]::new([StringComparer]::Ordinal)
    foreach ($group in 'syntax', 'modules', 'builtins') {
        $properties = @($caps.$group.PSObject.Properties)
        if (!$properties.Count) { throw "Empty probe group: $group" }
        foreach ($p in $properties) {
            if ($p.Value -isnot [bool]) { throw "Non-boolean probe: $group.$($p.Name)" }
            $map.Add("$group.$($p.Name)", $p.Value)
        }
    }
    return $map
}

function Get-ProbeDigest($map) {
    # Verify each report against its own inventory. An upgrade may add probes.
    [string[]]$keys = @($map.Keys)
    [array]::Sort($keys, [StringComparer]::Ordinal)
    $records = foreach ($key in $keys) { "$($key.Length):$key=$([int]$map[$key])" }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes(($records -join "`n")))) }
    finally { $sha.Dispose() }
}

function Get-Measurements($bench) {
    if ($bench.schema_version -ne 1 -or $bench.summary.Count -ne $expected.Count -or
        $bench.samples.Count -ne $expected.Count * $Repeat -or
        $bench.profile -ne $profile -or $bench.repeat -ne $Repeat) { throw 'Incompatible benchmark parameters.' }
    $metrics = [ordered]@{}
    foreach ($case in $expected.Keys) {
        $rows = @($bench.summary | Where-Object case -CEQ $case)
        if ($rows.Count -ne 1 -or $rows[0].samples -ne $Repeat -or $rows[0].model_calls -ne 0 -or
            $rows[0].checks_total -ne $expected[$case] * $Repeat -or $rows[0].checks_correct -ne $rows[0].checks_total) {
            throw "Incorrect or incomplete business checks: $case"
        }
        $samples = @($bench.samples | Where-Object case -CEQ $case | Sort-Object iteration)
        if ($samples.Count -ne $Repeat) { throw "Missing benchmark samples: $case" }
        for ($i = 0; $i -lt $Repeat; $i++) {
            $s = $samples[$i]
            if ($s.iteration -ne ($i + 1) -or $s.scale -cne 'full' -or $s.mode -cne 'offline_fixed_python' -or
                $s.checks_total -ne $expected[$case] -or $s.checks_correct -ne $expected[$case] -or
                $s.accuracy -ne 1 -or $s.model_calls -ne 0 -or $s.host_calls -le 0 -or $s.scripts -le 0 -or
                $s.execution_ms -le 0 -or $s.host_peak_working_set_bytes -le 0 -or $s.worker_job_peak_commit_bytes -le 0) {
                throw "Incorrect or incomplete sample: $case, iteration $($i + 1)"
            }
            $f = $s.fixtures
            $valid = switch ($case) {
                'photos_by_id'    { $f.png_files -eq 1000 -and $f.sku_rows -eq 1000 }
                'summarize_books' { $f.xlsx_files -eq 100 -and $f.rows_per_book -eq 100 }
                'clean_rows'      { $f.source_xlsx_rows -eq 100000 }
                'split_exports'   { $f.source_xlsx_rows -eq 10000 -and $f.output_xlsx_files -eq 20 -and $s.files_exported -eq 20 }
            }
            if (!$valid) { throw "Wrong fixture scale: $case" }
        }
        $times = @($samples | ForEach-Object { [double]$_.execution_ms } | Sort-Object)
        $mid = [int][Math]::Floor($Repeat / 2)
        $median = if ($Repeat % 2) { $times[$mid] } else { ($times[$mid-1] + $times[$mid]) / 2 }
        $measured = @{
            median_execution_ms = $median
            max_host_peak_working_set_bytes = ($samples | Measure-Object host_peak_working_set_bytes -Maximum).Maximum
            max_worker_job_peak_commit_bytes = ($samples | Measure-Object worker_job_peak_commit_bytes -Maximum).Maximum
        }
        foreach ($stat in 'median_execution_ms', 'max_host_peak_working_set_bytes', 'max_worker_job_peak_commit_bytes') {
            $value = [double]$rows[0].$stat
            if ($value -le 0 -or [double]::IsInfinity($value) -or [double]::IsNaN($value)) { throw "Invalid metric: $case.$stat" }
            if ([math]::Abs($value - $measured[$stat]) -gt 0.000001) { throw "Inconsistent benchmark summary: $case.$stat" }
            $metrics["$case.$stat"] = $measured[$stat]
        }
    }
    return $metrics
}

function Compare-Results($old, $current) {
    if ($old.schema_version -ne 2 -or $old.stage -cne 'complete' -or $old.verdict -cnotin 'PASS', 'WARN' -or
        $old.development -ne $false -or $old.profile -ne $profile -or $old.repeat -ne $Repeat -or
        $old.benchmark.dirty_worktree -ne $false -or $old.benchmark.revision -ne $old.revision -or
        $old.capabilities.version -ne $old.versions.monty -or $old.versions.'monty-types' -ne $old.versions.monty -or
        $old.versions.'monty-fs' -ne $old.versions.monty) { throw 'Invalid or unverified baseline.' }
    if ($old.tests_passed.Count -ne $required.Count) { throw 'Incomplete baseline regression suite.' }
    foreach ($name in $required) {
        if (@($old.tests_passed -ceq $name).Count -ne 1) { throw "Missing baseline test: $name" }
    }
    foreach ($field in 'machine', 'rustc', 'fixture_hash', 'runner_hash') {
        if ($old.$field -cne $current.$field) { throw "Baseline and candidate use different $field." }
    }
    $prior = Get-CapabilityMap $old.capabilities
    if ($old.probe_count -ne $prior.Count -or $old.probes_sha256 -cne (Get-ProbeDigest $prior)) {
        throw 'Incomplete or altered baseline capability inventory. Regenerate the baseline.'
    }
    $now = Get-CapabilityMap $current.capabilities
    $lost = @($prior.Keys | Where-Object { $prior[$_] -and (!$now.ContainsKey($_) -or !$now[$_]) } | Sort-Object)
    $gained = @($now.Keys | Where-Object { $now[$_] -and (!$prior.ContainsKey($_) -or !$prior[$_]) } | Sort-Object)
    $missing = @($prior.Keys | Where-Object { !$now.ContainsKey($_) } | Sort-Object)
    $before = Get-Measurements $old.benchmark
    $after = Get-Measurements $current.benchmark
    $deltas = @(
        foreach ($key in $before.Keys) {
            $limit = if ($key.EndsWith('_ms')) { $PerfTimeWarnPct } else { $PerfMemWarnPct }
            $delta = ($after[$key] - $before[$key]) * 100 / $before[$key]
            [ordered]@{
                metric = $key; baseline = $before[$key]; candidate = $after[$key]
                delta_pct = [math]::Round($delta, 2); threshold_pct = $limit; regression = $delta -gt $limit
            }
        }
    )
    return [ordered]@{
        revision = $old.revision; versions = $old.versions
        lost = $lost; gained = $gained; missing_probes = $missing
        metrics = $deltas; performance_warnings = @($deltas | Where-Object { $_.regression }).Count
    }
}

$report = [ordered]@{
    schema_version = 2; generated_at_utc = [DateTime]::UtcNow.ToString('o')
    development = [bool]$Development; verdict = 'FAIL'; stage = 'checkout'
    profile = $profile; repeat = $Repeat; comparison = $null
}
$priorEnv = @{}
Push-Location -LiteralPath $root
try {
    $report.revision = Get-Checkout
    foreach ($key in 'PATH', 'TEMP', 'TMP', 'LOCALAPPDATA', 'CELLAN_AGENT_BUSINESS_BENCH', 'CARGO_TARGET_DIR') {
        $priorEnv[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
    }
    foreach ($key in 'TEMP', 'TMP', 'LOCALAPPDATA') {
        $dir = [IO.Directory]::CreateDirectory((Join-Path $run $key)).FullName
        [Environment]::SetEnvironmentVariable($key, $dir, 'Process')
    }
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
    $env:CELLAN_AGENT_BUSINESS_BENCH = $null
    $env:CARGO_TARGET_DIR = Join-Path $root 'target'
    $cargo = (Get-Command cargo.exe -CommandType Application).Source
    $package = @('--locked','--offline','-p','app','--no-default-features','--features','glow')
    $target = $package + @('--bin','app')
    if (!$DebugBuild) { $target += '--release' }
    $report.stage = 'dependencies'
    $report.versions = Get-ResolvedVersions
    if (@($report.versions.Values | Select-Object -Unique).Count -ne 1) {
        throw 'Monty, monty-types and monty-fs must use matching versions for this integration.'
    }
    $report.rustc = rustc --version
    if ($LASTEXITCODE) { throw 'Cannot verify the Rust compiler.' }
    $machine = "$env:COMPUTERNAME/$env:PROCESSOR_IDENTIFIER/$([Environment]::ProcessorCount)/$([Environment]::OSVersion.VersionString)"
    $report.machine = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash([Text.Encoding]::UTF8.GetBytes($machine)))
    $report.fixture_hash = (Get-FileHash -LiteralPath 'crates/app/src/ai_agent/business_bench.rs').Hash
    $report.runner_hash = (Get-FileHash -LiteralPath 'scripts/bench-agent-business.ps1').Hash

    $report.stage = 'build'
    Write-Host "[monty] $($report.versions.monty) $($report.revision) $profile"
    & $cargo build @target
    if ($LASTEXITCODE) { throw 'App build failed.' }
    $report.stage = 'registration'
    $businessTests = @($expected.Keys | ForEach-Object { "ai_agent::business_bench::$_" })
    Confirm-CellanTestRegistration -CargoTarget $target -Names ($required + $probe + $businessTests)
    $report.stage = 'capabilities'
    $lines = @(& $cargo test @target -- --exact --nocapture --test-threads=1 $probe)
    $rc = $LASTEXITCODE
    $found = @(foreach ($line in $lines) {
        if ($line -cmatch 'CELLAN_MONTY_JSON (\{.*\})') { $Matches[1] | ConvertFrom-Json }
    })
    if ($rc -or $found.Count -ne 1 -or $found[0].version -cne $report.versions.monty -or
        @($lines -cmatch '^test result:').Count -ne 1 -or
        !($lines -cmatch '^test result: ok\. 1 passed; 0 failed; 0 ignored;')) {
        $lines | ForEach-Object { Write-Host $_ }
        throw 'Missing, failed or version-mismatched runtime probe.'
    }
    $report.capabilities = $found[0]
    $map = Get-CapabilityMap $report.capabilities
    $report.probe_count = $map.Count
    $report.probes_sha256 = Get-ProbeDigest $map
    Write-Host "[monty] $($map.Count) runtime probes"

    $report.stage = 'regressions'
    $lines = @(& $cargo test @target -- --exact --test-threads=1 @required)
    if ($LASTEXITCODE -or @($lines -cmatch '^test result:').Count -ne 1 -or
        !($lines -cmatch "^test result: ok\. $($required.Count) passed; 0 failed; 0 ignored;")) {
        $lines | ForEach-Object { Write-Host $_ }
        throw 'Monty regression tests failed or were omitted.'
    }
    foreach ($name in $required) {
        if (@($lines -ceq "test $name ... ok").Count -ne 1) { throw "Missing passing test: $name" }
    }
    $report.tests_passed = $required
    Write-Host "[monty] $($required.Count) regression tests passed"

    $report.stage = 'business'
    $benchPath = Join-Path $run 'business.json'
    & .\scripts\bench-agent-business.ps1 -DebugBuild:$DebugBuild -Repeat $Repeat -OutJson $benchPath
    $report.benchmark = Get-Content -LiteralPath $benchPath -Raw -Encoding UTF8 | ConvertFrom-Json
    $null = Get-Measurements $report.benchmark
    if ($report.benchmark.revision -ne $report.revision -or (!$Development -and $report.benchmark.dirty_worktree) -or
        (Get-Checkout) -ne $report.revision) { throw 'Candidate changed during verification.' }

    $report.stage = 'comparison'
    if ($BaselineJson) {
        $diff = Compare-Results $baseline $report
        $report.comparison = $diff
        Write-Host "[monty] $($diff.versions.monty) -> $($report.versions.monty), gained $($diff.gained.Count), lost $($diff.lost.Count), missing $($diff.missing_probes.Count), performance warnings $($diff.performance_warnings)"
        if ($diff.lost.Count -or $diff.missing_probes.Count) { throw 'Runtime capabilities or required probes disappeared.' }
        if ($diff.performance_warnings -and $FailOnRegression) { throw 'Performance regression threshold exceeded.' }
    }
    $report.stage = 'complete'
    $report.verdict = if ($Development) { 'DEVELOPMENT' } elseif ($BaselineJson -and $diff.performance_warnings) { 'WARN' } else { 'PASS' }
} catch {
    $report.error = $_.Exception.Message
    throw
} finally {
    foreach ($key in $priorEnv.Keys) { [Environment]::SetEnvironmentVariable($key, $priorEnv[$key], 'Process') }
    Pop-Location
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($outPath))
    [IO.File]::WriteAllText($outPath, ($report | ConvertTo-Json -Depth 16), [Text.UTF8Encoding]::new($false))
    Write-Host "[monty] $($report.verdict) at $($report.stage), report $outPath"
}
