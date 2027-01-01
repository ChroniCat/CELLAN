#requires -Version 5.1
# Shared admission, comparison and archiving helpers. Dot-sourcing never runs tests.
. (Join-Path $PSScriptRoot 'candidate-state.ps1')
. (Join-Path $PSScriptRoot 'performance-inventory.ps1')
. (Join-Path $PSScriptRoot 'blindspot-performance-results.ps1')

function Invoke-CellanPerformanceAdmission {
    param([string]$Commit, [string]$Directory, [switch]$RequireSameEnvironment)
    $ErrorActionPreference = 'Stop'
    foreach ($name in @('test-candidate-state','test-pgo-profile','test-performance-targets','test-performance-inventory','test-shared-performance-results','test-blindspot-performance-results','test-extended-performance-results','test-performance-report','test-update-service')) {
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "$name.ps1") | Out-Host
        if ($LASTEXITCODE) { throw "Performance checks failed: $name" }
    }
    $perfArgs = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $PSScriptRoot 'test-performance.ps1'), '-ExpectedCommit', $Commit, '-OutDirectory', $Directory)
    if ($RequireSameEnvironment) { $perfArgs += '-RequireSameEnvironment' }
    & powershell.exe @perfArgs | Out-Host
    if ($LASTEXITCODE) { throw "Performance admission failed. See $Directory" }
    return (Assert-CellanPerformanceAdmissionReport $Commit (Join-Path $Directory 'report.json')).verdict
}

function Assert-CellanPerformanceAdmissionReport([string]$Commit, [string]$ReportPath) {
    $result = Read-CellanPerformanceReference $ReportPath
    Assert-CellanReferenceCoverage $result
    if ($result.commit -cne $Commit -or $result.needs_confirmation -or !$result.runs.Count -or
        !$result.metrics.PSObject.Properties['shared.frame_p95_ms']) {
        throw 'Incomplete performance admission'
    }
    return $result
}

function Test-CellanPerformanceImpact([string[]]$Paths) {
    foreach ($path in $Paths) {
        # Both sides of a rename are supplied by git diff --no-renames.
        if ($path -match '^(crates/|vendor/|assets/|\.cargo/|Cargo\.(toml|lock)$|rust-toolchain|scripts/(arch-baseline|verify-main|publish|candidate-state|pgo_collect|pgo-profile|(test-)?update-service|test-data-integrity|.*performance.*)\.ps1$|scripts/integrity-manifests/[^/]+\.txt$|docs/(architecture-baseline-m0|performance-.*)\.json$)') {
            return $true
        }
    }
    return $false
}

function Save-AndClearCargoBuildEnv {
    $pattern = '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
    $saved = [ordered]@{}
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match $pattern })) {
        $saved[$item.Name] = $item.Value
        Remove-Item -LiteralPath "Env:$($item.Name)" -ErrorAction SilentlyContinue
    }
    return $saved
}

function Restore-CargoBuildEnv([System.Collections.IDictionary]$Saved) {
    $pattern = '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match $pattern })) {
        if (-not $Saved.Contains($item.Name)) {
            Remove-Item -LiteralPath "Env:$($item.Name)" -ErrorAction SilentlyContinue
        }
    }
    foreach ($entry in $Saved.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, "Process")
    }
}

function Ensure-CellanCargoPath {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if (!(Test-Path -LiteralPath $cargoBin)) { return }
    $current = [Environment]::GetEnvironmentVariable('PATH', 'Process')
    $parts = @()
    if ($current) {
        $parts = @($current -split [IO.Path]::PathSeparator | Where-Object { $_ })
    }
    $normBin = [IO.Path]::GetFullPath($cargoBin).TrimEnd('\', '/')
    foreach ($p in $parts) {
        try {
            if ([IO.Path]::GetFullPath($p).TrimEnd('\', '/').Equals($normBin, [System.StringComparison]::OrdinalIgnoreCase)) {
                return
            }
        } catch {
            if ($p.TrimEnd('\', '/').Equals($normBin, [System.StringComparison]::OrdinalIgnoreCase)) {
                return
            }
        }
    }
    $next = if ($current) { "$cargoBin$([IO.Path]::PathSeparator)$current" } else { $cargoBin }
    [Environment]::SetEnvironmentVariable('PATH', $next, 'Process')
}

function Get-CellanPerformanceOverrides {
    return @{
        CARGO_PROFILE_RELEASE_LTO='off'; CARGO_PROFILE_RELEASE_CODEGEN_UNITS='32'
        CARGO_PROFILE_BENCH_LTO='off'; CARGO_PROFILE_BENCH_CODEGEN_UNITS='32'
    }
}

function Get-CellanPerformanceEnvironment([switch]$ReleasePlan) {
    Ensure-CellanCargoPath
    $cpu = (Get-ItemProperty -LiteralPath 'HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0' -Name ProcessorNameString).ProcessorNameString.Trim()
    $memory = (Get-CimInstance -ClassName Win32_ComputerSystem -Property TotalPhysicalMemory -ErrorAction Stop).TotalPhysicalMemory
    $rust = & rustc --version
    if ($LASTEXITCODE -or !$rust -or !$cpu -or !$memory) { throw 'Cannot establish performance environment' }
    $data = [ordered]@{
        cpu = $cpu
        processors = [Environment]::ProcessorCount
        ram_gib = [math]::Round($memory / 1GB)
        os = [Environment]::OSVersion.VersionString
        rustc = [string]$rust
        build = 'wave-release+shared-bench/glow/lto-off/codegen-32/v1'
    }
    # Compare build inputs without exporting paths, flags, host names or other environment variables.
    if ($ReleasePlan) {
        # Release clears inherited overrides before the scorecard sets its own.
        $plan = Get-CellanPerformanceOverrides
        $flags = @($plan.Keys | Sort-Object | ForEach-Object { $_ + '=' + $plan[$_] })
    } else {
        $flags = @(Get-ChildItem Env: | Where-Object {
            $_.Name -match '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
        } | Sort-Object Name | ForEach-Object { $_.Name + '=' + $_.Value })
    }
    $signature = (@($data.Values) + $flags) -join "`n"
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $data.id = [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($signature))).Replace('-', '').ToLowerInvariant()
    } finally { $sha.Dispose() }
    [pscustomobject]$data
}

function Get-CellanWaveMetrics($Wave) {
    Assert-CellanPerformanceInventory -Performance $Wave.perf
    $metrics = [ordered]@{}
    foreach ($group in 'core_wave_benches','app_wave_benches') {
        foreach ($bench in $Wave.perf.$group.PSObject.Properties) {
            foreach ($field in $bench.Value.PSObject.Properties) {
                if (Get-CellanMetricUnit -Name $field.Name) {
                    $metrics.Add(($bench.Name + '.' + $field.Name), [double]$field.Value)
                }
            }
        }
    }
    return $metrics
}

function Get-CellanSharedMetricNames {
    @(
        'full_peak_ms','one_peak_ms','bulk_peak_ms','all_peak_ms',
        'full_wall_ms','one_wall_ms','bulk_wall_ms','all_wall_ms',
        'frame_p95_ms','converge_p95_ms','frame_peak_ms','switch_peak_ms','edit_peak_ms','rss_peak_mb'
    )
}

function Add-CellanSharedMetrics([Collections.IDictionary]$Metrics, $Shared) {
    if ($Shared.schema_version -ne 1 -or $Shared.rows -ne 250000 -or $Shared.rounds -ne 5 -or $Shared.seconds -ne 60) {
        throw 'Different shared performance workload'
    }
    foreach ($name in (Get-CellanSharedMetricNames)) {
        $value = $Shared.metrics.$name
        if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -lt 0 -or
            [double]::IsNaN($value) -or [double]::IsInfinity($value)) { throw "Invalid shared metric $name" }
        $Metrics.Add("shared.$name", [double]$value)
    }
}

function Get-CellanRequiredMetricNames([switch]$WaveOnly) {
    $contract = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\docs\architecture-baseline-m0.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $required = @((Get-CellanWaveMetrics $contract).Keys)
    if (!$WaveOnly) { $required += @(Get-CellanSharedMetricNames | ForEach-Object { "shared.$_" }) }
    $required
}

function Assert-CellanReferenceCoverage($Reference, [switch]$WaveOnly) {
    $required = @(Get-CellanRequiredMetricNames -WaveOnly:$WaveOnly)
    $names = @(Get-CellanInventoryKeys $Reference.metrics 'reference metrics')
    foreach ($key in $required) {
        if ($key -cnotin $names) { throw "Missing required reference metric $key" }
    }
    foreach ($key in $names) {
        $n = $Reference.metrics.$key
        if ($key -cnotmatch '^[a-z0-9_]+\.[a-z0-9_]+$' -or
            ($n -isnot [int] -and $n -isnot [long] -and $n -isnot [double] -and $n -isnot [decimal]) -or
            ($n -lt 0 -and $key -notlike '*.rss_delta_mb') -or [double]::IsNaN($n) -or [double]::IsInfinity($n)) {
            throw "Invalid reference metric $key"
        }
    }
}

function Read-CellanPerformanceReference([string]$Path) {
    $ref = Get-Content -LiteralPath $Path -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    if ($ref.PSObject.Properties['perf']) {
        # M0 was assembled in two commits. Its historical machine metadata is incomplete.
        $id = if ($ref.PSObject.Properties['perf_baseline_commit']) { $ref.perf_baseline_commit } else { $ref.commit }
        $ref = [pscustomobject]@{
            commit = $id
            environment = [pscustomobject]@{id='legacy'}
            metrics = [pscustomobject](Get-CellanWaveMetrics $ref)
            legacy_wave_only = $true
        }
    } elseif ($ref.schema_version -ne 1 -or $ref.environment.id -cnotmatch '^[0-9a-f]{64}$') {
        throw "Invalid performance reference $Path"
    } elseif ($ref.PSObject.Properties['reference_runs']) {
        if ($ref.reference_runs -ne 3 -or $ref.measured_utc.Count -ne 3) { throw "Incomplete reference $Path" }
    } elseif ($ref.dirty -isnot [bool] -or $ref.dirty -or $ref.verdict -cnotin 'GO','GO_WITH_WARNINGS' -or
              $ref.needs_confirmation -isnot [bool] -or $ref.needs_confirmation -or
              $ref.runs -isnot [array] -or $ref.runs.Count -notin 1,3) {
        throw "Unsuccessful or unfinished performance report $Path"
    }
    if ($ref.commit -cnotmatch '^[0-9a-f]{40}$' -or !$ref.metrics) { throw "Missing reference identity or metrics in $Path" }
    return $ref
}

function Get-CellanPerformanceRoot([string]$Repo) {
    $common = & git -C $Repo rev-parse --path-format=absolute --git-common-dir
    if ($LASTEXITCODE -or !$common) { throw 'Cannot locate the main checkout' }
    return Split-Path -Parent $common
}

# Every worktree builds into its own target directory. Cargo gives a workspace crate the same artifact
# name in every worktree and judges freshness by file times alone, so in a shared directory one worktree
# silently links and tests the sheetcore of another.
function Get-CellanWorktreeTargetDir([string]$Repo) {
    return [IO.Path]::GetFullPath((Join-Path $Repo 'target'))
}

function Resolve-CellanVerifyTargetDir {
    [CmdletBinding()]
    param([string]$Repo)
    $current = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
    if (![string]::IsNullOrWhiteSpace($current)) {
        $explicit = [IO.Path]::GetFullPath($current)
        $own = [IO.Path]::GetFullPath($Repo).TrimEnd('\') + '\'
        if (!$explicit.StartsWith($own, [StringComparison]::OrdinalIgnoreCase) -or $explicit.StartsWith("$own.worktrees\", [StringComparison]::OrdinalIgnoreCase)) {
            Write-Warning "CARGO_TARGET_DIR is outside this worktree: $explicit. If another worktree builds there too, this run may test its code."
        }
        return $explicit
    }
    return Get-CellanWorktreeTargetDir $Repo
}

# Bundled stable references for checkouts without a local release archive. The first is the default.
function Get-CellanBundledStableReferences([string]$Repo) {
    foreach ($name in 'performance-stable-v2.11.json','performance-stable-v2.5.json') {
        $path = Join-Path $Repo "docs\$name"
        if (Test-Path -LiteralPath $path -PathType Leaf) { Read-CellanPerformanceReference $path }
    }
}

function Resolve-CellanStableCommit([string]$Repo, [string]$Root, [string]$Id) {
    $registered = Join-Path $Root "dist\performance\$Id.json"
    if (Test-Path -LiteralPath $registered -PathType Leaf) {
        $saved = Read-CellanPerformanceReference $registered
        if ($saved.commit -cne $Id) { throw 'Archived performance report belongs to another commit' }
        return $saved
    }
    foreach ($saved in @(Get-CellanBundledStableReferences $Repo)) {
        if ($saved.commit -ceq $Id) { return $saved }
    }
}

function Get-CellanPreviousRelease([string]$Repo) {
    # The official release workflow archives dist/CELLAN after acceptance.
    # Select only that SHA, never the newest development report or file timestamp.
    # A release published with -SkipAdmission has no scorecard. publish.ps1 then records, in the same
    # version file, the stable commit it was itself compared with ("PerformanceStable:"). Only that
    # explicit pointer is followed; a missing pointer leaves the stable comparison unavailable.
    $root = Get-CellanPerformanceRoot $Repo
    $version = Join-Path $root 'dist\CELLAN\版本.txt'
    if (!(Test-Path -LiteralPath $version -PathType Leaf)) {
        $default = @(Get-CellanBundledStableReferences $Repo) | Select-Object -First 1
        if ($default) { $default | Add-Member -NotePropertyName bundled_fallback -NotePropertyValue $true }
        return $default
    }
    $info = [IO.File]::ReadAllText($version)
    if ($info -cnotmatch '(?m)^Git: ([a-f0-9]{40})\r?$') { throw 'Missing Git commit in the release archive' }
    $id = $Matches[1]
    $saved = Resolve-CellanStableCommit $Repo $root $id
    if ($saved) { return $saved }
    if ($info -cmatch '(?m)^PerformanceStable: ([a-f0-9]{40})\r?$') {
        $pointer = $Matches[1]
        $saved = Resolve-CellanStableCommit $Repo $root $pointer
        if ($saved) {
            $saved | Add-Member -NotePropertyName carried_for -NotePropertyValue $id
            return $saved
        }
    }
}

function Save-CellanReleasePerformance([string]$Repo, [string]$Commit, [string]$ReportPath) {
    $sample = Read-CellanPerformanceReference $ReportPath
    Assert-CellanReferenceCoverage $sample
    if ($sample.commit -cne $Commit -or $sample.needs_confirmation) { throw 'Publication and performance report differ' }
    $store = Join-Path (Get-CellanPerformanceRoot $Repo) 'dist\performance'
    [void][IO.Directory]::CreateDirectory($store)
    $archived = Join-Path $store "$Commit.json"
    if (!(Test-Path -LiteralPath $archived)) {
        $temp = "$archived.$([guid]::NewGuid().ToString('N')).tmp"
        [IO.File]::Copy($ReportPath, $temp, $false)
        if ((Get-CellanFileSha256 $temp) -cne (Get-CellanFileSha256 $ReportPath)) { throw 'Performance archive copy failed' }
        [IO.File]::Move($temp, $archived)
    }
    $existing = Read-CellanPerformanceReference $archived
    Assert-CellanReferenceCoverage $existing
    if ($existing.commit -cne $Commit) { throw 'Existing archive commit mismatch' }
    Write-Host "Release performance reference: $archived"
}

function Get-CellanOptionalValue($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($property) { return $property.Value }
    return $null
}

function Assert-CellanMetricsReport([string]$MetricsPath, [string]$Commit) {
    $snapshot = Get-Content -LiteralPath $MetricsPath -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    if ((Get-CellanOptionalValue $snapshot 'commit') -cne $Commit) { throw "Metrics report belongs to another commit: $MetricsPath" }
}

# The writer and all consumers count executions the same way. A suite can
# also match tests already executed by an earlier filter in its shared batch.
function Get-CellanGateTotals($Suites) {
    Set-StrictMode -Version 3
    if ($Suites -isnot [array]) { throw 'Missing admission suites' }
    $optionalProbes = @{
        'sheetcore::biff8_rich_source' = 'biff8_rich_source::enabling_office_still_opens_supported_character_formats_natively'
        'sheetcore::biff8_validation' = 'biff8_validation::excel_structural_save_of_validation_workbook_preserves_real_ole_properties'
        'app::find_navigation' = 'find_navigation::tests::benchmark_large_replace_ui_commit'
        'app::ai_sandbox::tests' = 'ai_sandbox::tests::release_binary_real_subprocess_smoke_security_and_oom'
    }
    $seen = @{}
    $passed = 0L
    $ignored = 0L
    $count = 0L
    foreach ($row in $Suites) {
        $name = $row.suite
        if ($name -isnot [string] -or [string]::IsNullOrWhiteSpace($name) -or $seen.ContainsKey($name)) {
            throw "Invalid or duplicate admission suite '$name'"
        }
        $seen[$name] = $true
        $fields = if ($row -is [Collections.IDictionary]) { $row.Keys } else { $row.PSObject.Properties.Name }
        $reused = 0
        if ($fields -contains 'reused') { $reused = $row.reused }
        foreach ($value in @($row.passed,$row.failed,$row.ignored,$reused)) {
            if (($value -isnot [int] -and $value -isnot [long]) -or $value -lt 0 -or $value -gt [int]::MaxValue) {
                throw "Invalid count for $name"
            }
        }
        if ($row.status -isnot [string] -or $row.status -cnotin 'PASS','BUILD_OK' -or $row.failed -ne 0) {
            throw "Admission report contains failed suites: $name"
        }
        if ($reused -gt $row.passed -or ($row.status -ceq 'PASS' -and !$row.passed) -or
            ($row.status -ceq 'BUILD_OK' -and ($row.passed -or $row.ignored))) {
            throw "Inconsistent suite counts: $name"
        }
        $probes = @()
        if ($fields -contains 'ignored_names') { $probes = $row.ignored_names }
        if ($probes -isnot [array] -or $probes.Count -ne $row.ignored -or
            ($row.ignored -and ($row.ignored -ne 1 -or $optionalProbes.Keys -cnotcontains $name -or
             $probes[0] -isnot [string] -or $probes[0] -cne $optionalProbes[$name]))) {
            throw "Unexpected ignored tests in $name"
        }
        if ($row.status -ceq 'PASS') {
            $count++
            $passed += $row.passed - $reused
            $ignored += $row.ignored
        }
    }
    return [ordered]@{total_suites_passed=$count; total_passed=$passed; total_ignored=$ignored}
}

# The strict Gate shape accepted by verify-main and publish.
function Assert-CellanGateReport([string]$GatePath, [string]$Commit, [string]$DiffBase) {
    Set-StrictMode -Version 3
    $report = Get-Content -LiteralPath $GatePath -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    $g = $report.gate
    if ($report.commit -cne $Commit -or $report.diff_base -cne $DiffBase -or $report.mode -cne 'Gate' -or
        $report.schema_version -ne 1 -or $g.strict_ratchet -isnot [bool] -or !$g.strict_ratchet) {
        throw "Invalid or incomplete admission report $GatePath"
    }
    $totals = Get-CellanGateTotals $g.suites
    foreach ($key in $totals.Keys) {
        $value = $g.$key
        if (($value -isnot [int] -and $value -isnot [long]) -or $value -ne $totals[$key]) {
            throw "Mismatched admission total $key"
        }
    }
    if ($totals.total_suites_passed -lt 30 -or $totals.total_ignored -gt 4) {
        throw "Invalid or incomplete admission report $GatePath"
    }
    $required = @{ 'app::arch_guard_tests'=27; 'app::m6_'=21; 'scripts/test-data-integrity.ps1'=207 }
    foreach ($key in $required.Keys) {
        $s = @($g.suites | Where-Object { $_.suite -ceq $key })
        if ($s.Count -ne 1 -or $s[0].status -cne 'PASS' -or $s[0].passed -lt $required[$key] -or $s[0].ignored) {
            throw "Missing or incomplete suite $key"
        }
    }
    return $g
}

# Passed admissions are kept per commit beside the shared caches. Deleting the folder only costs a rerun.
function Get-CellanAdmissionStore([string]$Repo) {
    return [IO.Path]::GetFullPath((Join-Path (Get-CellanPerformanceRoot $Repo) '.worktrees\.release-cache\admission'))
}

function Get-CellanAdmissionEnvironment {
    $machine = Get-CellanPerformanceEnvironment -ReleasePlan
    return [pscustomobject][ordered]@{
        id = $machine.id
        cpu = $machine.cpu; processors = $machine.processors; ram_gib = $machine.ram_gib; os = $machine.os; rustc = $machine.rustc
    }
}

function Test-CellanAdmissionEnvironment($Recorded, $Current) {
    foreach ($name in 'cpu','processors','ram_gib','os','rustc') {
        $left = Get-CellanOptionalValue $Recorded $name
        if ($null -eq $left -or [string]$left -cne [string](Get-CellanOptionalValue $Current $name)) { return $false }
    }
    return $true
}

# Windows PowerShell started below PowerShell 7 (through cmd, say) inherits its module path and then lacks Get-FileHash.
function Get-CellanFileSha256([string]$Path) {
    $stream = [IO.File]::OpenRead((Resolve-Path -LiteralPath $Path).ProviderPath)
    try {
        $sha = [Security.Cryptography.SHA256]::Create()
        try { return [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '').ToLowerInvariant() } finally { $sha.Dispose() }
    } finally { $stream.Dispose() }
}

# Call only after every step of the admission passed on the clean commit. The record lets publish.ps1
# skip a Gate and performance scorecard that already passed for exactly this commit on this machine.
function Save-CellanAdmissionRecord {
    param(
        [Parameter(Mandatory = $true)][string]$Store,
        [Parameter(Mandatory = $true)][string]$Commit,
        [Parameter(Mandatory = $true)][string]$DiffBase,
        [Parameter(Mandatory = $true)][string]$GatePath,
        [string]$PerformanceReport = '',
        [Parameter(Mandatory = $true)]$Environment,
        [Parameter(Mandatory = $true)][string]$Source,
        [int]$Keep = 40
    )
    if ($Commit -cnotmatch '^[0-9a-f]{40}$') { throw "Invalid admission commit $Commit" }
    $g = Assert-CellanGateReport $GatePath $Commit $DiffBase
    $performance = $null
    if ($PerformanceReport) {
        $result = Assert-CellanPerformanceAdmissionReport $Commit $PerformanceReport
        $comparisons = Get-CellanOptionalValue $result 'comparisons'
        $performance = [ordered]@{
            verdict = $result.verdict
            fixed_commit = [string](Get-CellanOptionalValue (Get-CellanOptionalValue $comparisons 'fixed') 'commit')
            stable_commit = [string](Get-CellanOptionalValue (Get-CellanOptionalValue $comparisons 'stable') 'commit')
        }
    }
    [void][IO.Directory]::CreateDirectory($Store)
    $final = Join-Path $Store $Commit
    $staging = "$final.$([guid]::NewGuid().ToString('N')).tmp"
    [void][IO.Directory]::CreateDirectory($staging)
    try {
        $files = [ordered]@{}
        Copy-Item -LiteralPath $GatePath -Destination (Join-Path $staging 'gate.json')
        $stagedGate = Join-Path $staging 'gate.json'
        $g = Assert-CellanGateReport $stagedGate $Commit $DiffBase
        $files['gate.json'] = Get-CellanFileSha256 $stagedGate
        if ($performance) {
            Copy-Item -LiteralPath $PerformanceReport -Destination (Join-Path $staging 'performance.json')
            $stagedPerformance = Join-Path $staging 'performance.json'
            [void](Assert-CellanPerformanceAdmissionReport $Commit $stagedPerformance)
            $files['performance.json'] = Get-CellanFileSha256 $stagedPerformance
        }
        $record = [ordered]@{
            schema_version = 1; commit = $Commit; diff_base = $DiffBase; source = $Source
            recorded_utc = [datetime]::UtcNow.ToString('o'); environment = $Environment
            gate = [ordered]@{ suites = [int]$g.total_suites_passed; checks = [int]$g.total_passed }
            performance = $performance; files = $files
        }
        [IO.File]::WriteAllText((Join-Path $staging 'admission.json'), ($record | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
        if (Test-Path -LiteralPath $final) {
            $old = "$final.$([guid]::NewGuid().ToString('N')).old"
            [IO.Directory]::Move($final, $old)
            Remove-Item -LiteralPath $old -Recurse -Force -ErrorAction SilentlyContinue
        }
        [IO.Directory]::Move($staging, $final)
    } finally {
        if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue }
    }
    $records = @(Get-ChildItem -LiteralPath $Store -Directory | Where-Object { $_.Name -cmatch '^[0-9a-f]{40}$' } | Sort-Object LastWriteTimeUtc -Descending)
    $leftovers = @(Get-ChildItem -LiteralPath $Store -Directory | Where-Object { $_.Name -match '\.(tmp|old)$' -and $_.LastWriteTimeUtc -lt [datetime]::UtcNow.AddDays(-1) })
    foreach ($stale in @($records | Select-Object -Skip $Keep) + $leftovers) {
        Remove-Item -LiteralPath $stale.FullName -Recurse -Force -ErrorAction SilentlyContinue
    }
    return $final
}

# Returns the stored admission of exactly this commit when publish.ps1 may reuse it, otherwise $null and the reason.
# The Gate is reusable when its files are intact and it ran on this machine and Rust toolchain against an ancestor.
# The scorecard is reusable only if it was also compared with the current stable release.
function Get-CellanReusableAdmission {
    param(
        [Parameter(Mandatory = $true)][string]$Store,
        [Parameter(Mandatory = $true)][string]$Repo,
        [Parameter(Mandatory = $true)][string]$Commit,
        [Parameter(Mandatory = $true)]$Environment,
        [string]$StableCommit = '',
        [string]$RequiredDiffBase = ''
    )
    $directory = Join-Path $Store $Commit
    $recordPath = Join-Path $directory 'admission.json'
    if (!(Test-Path -LiteralPath $recordPath -PathType Leaf)) {
        Write-Host "[admission] No passed admission recorded for $Commit."
        return $null
    }
    try {
        $record = Get-Content -LiteralPath $recordPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if ((Get-CellanOptionalValue $record 'schema_version') -ne 1 -or (Get-CellanOptionalValue $record 'commit') -cne $Commit) {
            throw 'record identity mismatch'
        }
        $base = [string](Get-CellanOptionalValue $record 'diff_base')
        if ($base -cnotmatch '^[0-9a-f]{40}$' -or $base -ceq $Commit) { throw "invalid diff base '$base'" }
        if ($RequiredDiffBase -and $base -cne $RequiredDiffBase) { throw "recorded diff base $base differs from requested $RequiredDiffBase" }
        & git -C $Repo merge-base --is-ancestor $base $Commit
        if ($LASTEXITCODE) { throw "diff base $base is not an ancestor of $Commit" }
        if (!(Test-CellanAdmissionEnvironment (Get-CellanOptionalValue $record 'environment') $Environment)) {
            throw 'recorded on another machine or Rust toolchain'
        }
        $files = Get-CellanOptionalValue $record 'files'
        if ($null -eq $files -or $null -eq $files.PSObject.Properties['gate.json']) { throw 'gate report missing' }
        foreach ($entry in $files.PSObject.Properties) {
            $path = Join-Path $directory $entry.Name
            if (!(Test-Path -LiteralPath $path -PathType Leaf) -or (Get-CellanFileSha256 $path) -cne [string]$entry.Value) {
                throw "$($entry.Name) is missing or modified"
            }
        }
        $gatePath = Join-Path $directory 'gate.json'
        $g = Assert-CellanGateReport $gatePath $Commit $base
    } catch {
        Write-Host "[admission] Not reusing the record for ${Commit}: $($_.Exception.Message)" -ForegroundColor Yellow
        return $null
    }
    $performancePath = $null
    $verdict = $null
    if ($null -ne $files.PSObject.Properties['performance.json']) {
        try {
            $candidate = Join-Path $directory 'performance.json'
            $result = Assert-CellanPerformanceAdmissionReport $Commit $candidate
            if (!(Test-CellanAdmissionEnvironment $result.environment $Environment)) { throw 'measured on another machine or Rust toolchain' }
            $stableUsed = [string](Get-CellanOptionalValue (Get-CellanOptionalValue (Get-CellanOptionalValue $result 'comparisons') 'stable') 'commit')
            $expected = Get-CellanOptionalValue $Environment 'id'
            $actual = Get-CellanOptionalValue $result.environment 'id'
            if ($expected -isnot [string] -or $expected -cnotmatch '^[a-f0-9]{64}$' -or
                $actual -isnot [string] -or $actual -cne $expected) { throw 'different performance build configuration' }
            if (!$StableCommit -or $stableUsed -cne $StableCommit) { throw "compared with stable '$stableUsed', current stable is '$StableCommit'" }
            $performancePath = $candidate
            $verdict = $result.verdict
        } catch {
            Write-Host "[admission] Not reusing the performance scorecard: $($_.Exception.Message)" -ForegroundColor Yellow
        }
    }
    return [pscustomobject]@{
        Directory = $directory; Source = [string](Get-CellanOptionalValue $record 'source'); DiffBase = $base
        GatePath = $gatePath; Gate = $g; PerformanceReport = $performancePath; PerformanceVerdict = $verdict
    }
}

function Get-CellanMedianMetrics([object[]]$Runs) {
    if ($Runs.Count -notin 1,3) { throw 'Expected one run or three confirmation runs' }
    $result = [ordered]@{}
    $names = $Runs[0].metrics.PSObject.Properties.Name
    foreach ($run in $Runs) {
        if ((($run.metrics.PSObject.Properties.Name | Sort-Object) -join ',') -cne (($names | Sort-Object) -join ',')) {
            throw 'Metric inventory changed across runs'
        }
    }
    foreach ($name in $names) {
        $values = @($Runs | ForEach-Object { [double]$_.metrics.$name } | Sort-Object)
        $result.Add($name, $values[[int][math]::Floor($values.Count / 2)])
    }
    [pscustomobject]$result
}


function Get-CellanBlindspotMetricNames {
    foreach ($case in @(Get-CellanBlindspotRequiredCases)) {
        foreach ($mName in $case.metrics.Keys) {
            if (Get-CellanMetricUnit -Name $mName) {
                'blindspot_' + $case.name + '.' + $mName
            }
        }
    }
}

function Get-CellanExtendedMetricNames {
    @(
        'autofilter_50k_x6.unique_values_ms',
        'autofilter_50k_x6.filter_apply_ms',
        'autofilter_50k_x6.cascading_choices_ms',
        'find_replace_50k_x6.search_hits_ms',
        'find_replace_50k_x6.replace_all_ms',
        'csv_roundtrip_50k_x8.export_ms',
        'csv_roundtrip_50k_x8.decode_parse_ms',
        'print_paginate_20k_x8.paginate_ms',
        'print_paginate_20k_x8.first_10_pages_ops_ms',
        'pdf_export_2k_x6.export_pdf_ms',
        'autofit_measure_100k.measure_ms',
        'app_real_single_edit_30frames.total_ms',
        'app_real_single_edit_30frames.avg_frame_ms',
        'app_real_single_edit_30frames.frame_p95_ms',
        'app_real_single_edit_30frames.tess_total_ms',
        'app_chart_scroll_real_50frames.total_ms',
        'app_chart_scroll_real_50frames.frame_p95_ms',
        'app_chart_scroll_real_50frames.tess_total_ms',
        'app_autofit_cols_50k.autofit_cols_ms'
    )
}

function Read-CellanCalibrations([string]$Path) {
    $cfg = Get-Content -LiteralPath $Path -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    if ($cfg.schema_version -ne 1 -or $cfg.rules -isnot [array]) { throw 'Invalid performance calibration file' }
    if (!$cfg.rules.Count) { return }
    $known = @(Get-CellanRequiredMetricNames) + @(Get-CellanBlindspotMetricNames) + @(Get-CellanExtendedMetricNames)
    $seen = @{}
    foreach ($rule in $cfg.rules) {
        if ($rule.environment -cnotmatch '^[0-9a-f]{64}$' -or $rule.commit -cnotmatch '^[0-9a-f]{40}$' -or
            $rule.metrics -isnot [array] -or !$rule.metrics.Count) { throw 'Invalid performance calibration rule' }
        foreach ($name in $rule.metrics) {
            if ($name -isnot [string] -or $name -cnotin $known) { throw "Unknown calibration metric: $name" }
            $key = "$($rule.commit)/$($rule.environment)/$name"
            if ($seen.ContainsKey($key)) { throw "Duplicate calibration metric: $key" }
            $seen[$key] = $true
        }
        $rule
    }
}

# Uncalibrated metrics whose regression exceeds this in every confirmation run are SEVERE (manual review, not NO-GO).
function Get-CellanSeverePercent { 50 }

function Compare-CellanPerformance {
    param($Metrics, $Environment, $Reference, [object[]]$Runs, [string[]]$Calibrated = @())
    $same = $null -ne $Reference -and $Reference.environment.id -ceq $Environment.id
    $severe = Get-CellanSeverePercent
    foreach ($property in $Metrics.PSObject.Properties) {
        $name = $property.Name
        $current = [double]$property.Value
        $unit = Get-CellanMetricUnit ($name.Split('.')[-1])
        if (!$unit) { throw "Unknown performance unit for $name" }
        $limit = if ($unit -eq 'mb') { 15 } else { 10 }
        $floor = Get-CellanPerformanceFloor $unit
        $before = $null
        $change = $null
        $state = 'NO_BASELINE'
        if ($null -ne $Reference -and $Reference.metrics.PSObject.Properties[$name]) {
            $value = $Reference.metrics.$name
            if ($null -eq $value -or $value -is [string] -or $value -is [bool] -or
                [double]::IsNaN($value) -or [double]::IsInfinity($value) -or
                ($value -lt 0 -and $name -notlike '*.rss_delta_mb')) {
                throw "Invalid baseline metric $name"
            }
            $before = [double]$value
            if (!$same) { $state = 'ENVIRONMENT' }
            elseif ($unit -eq 'mb' -and ($before -le 0 -or ($name -like '*.rss_delta_mb' -and $current -le 0))) { $state = 'NONPOSITIVE' }
            else {
                # Time metrics use max(base * 1.10, base + 1 ms), so sub-millisecond and zero baselines stay bounded.
                if ($before -gt 0) { $change = [math]::Round(100 * ($current - $before) / $before, 3) }
                $state = 'OK'
                # Use a strict decimal comparison on every trial, including 12.0 -> 13.2 ms.
                $over = @($Runs | Where-Object { Test-CellanPerformanceRegression $_.metrics.$name $before $limit $floor })
                if (Test-CellanPerformanceRegression $current $before $limit $floor) {
                    if ($Runs.Count -eq 1) { $state = 'RECHECK' }
                    elseif ($name -cin $Calibrated -and $over.Count -eq 3) { $state = 'FAIL' }
                    elseif ($name -cnotin $Calibrated -and $before -gt 0 -and
                            @($Runs | Where-Object { Test-CellanPerformanceRegression $_.metrics.$name $before $severe $floor }).Count -eq 3) {
                        $state = 'SEVERE'
                    } else { $state = 'WARN' }
                } elseif ($over.Count) {
                    $state = 'TRANSIENT'
                }
            }
        }
        [pscustomobject]@{
            metric=$name; unit=$unit; baseline=$before; current=$current; change_pct=$change
            limit_pct=$limit; floor=$floor; state=$state
        }
    }
}

function New-CellanPerformanceReport {
    param([string]$Commit, [bool]$Dirty, $Environment, [object[]]$Runs, $Fixed, $Stable, [array]$Calibrations = @())
    $metrics = Get-CellanMedianMetrics $Runs
    $comparisons = [ordered]@{}
    $verdict = 'GO'
    $confirm = $false
    foreach ($kind in 'fixed','stable') {
        $source = if ($kind -eq 'fixed') { $Fixed } else { $Stable }
        $id = if ($null -ne $source) { $source.commit } else { '' }
        $rules = @($Calibrations | Where-Object { $_.environment -ceq $Environment.id -and $_.commit -ceq $id })
        $enabled = @($rules | ForEach-Object { $_.metrics })
        foreach ($key in $enabled) {
            if (!$metrics.PSObject.Properties[$key] -or !$source.metrics.PSObject.Properties[$key]) {
                throw "Missing calibrated performance metric $kind $key"
            }
        }
        $rows = @(Compare-CellanPerformance $metrics $Environment $source $Runs $enabled)
        $warnings = @($rows | Where-Object state -in @('WARN','RECHECK','FAIL','SEVERE')).Count
        $severeRows = @($rows | Where-Object state -eq 'SEVERE').Count
        $transient = @($rows | Where-Object state -eq 'TRANSIENT').Count
        $incomplete = @($rows | Where-Object state -in @('NO_BASELINE','ENVIRONMENT')).Count
        # Any same-environment outlier of a single sample is measured twice more before it is reported.
        if ($rows.state -contains 'RECHECK') { $confirm = $true }
        if ($rows.state -contains 'FAIL') { $verdict = 'NO-GO' }
        if ($verdict -eq 'GO' -and ($warnings -or $transient -or $incomplete -or $Dirty)) { $verdict = 'GO_WITH_WARNINGS' }
        $comparisons[$kind] = [ordered]@{
            bundled_fallback=($null -ne $source -and $null -ne $source.PSObject.Properties['bundled_fallback'])
            carried_pointer=[string](Get-CellanOptionalValue $source 'carried_for')
            commit=$id; compared=@($rows | Where-Object { $_.state -in @('OK','WARN','RECHECK','FAIL','SEVERE','TRANSIENT') }).Count
            warnings=$warnings; severe=$severeRows; transient=$transient; unverified=$incomplete; rows=$rows
        }
    }
    [pscustomobject][ordered]@{
        schema_version=1; commit=$Commit; dirty=$Dirty; timestamp_utc=[datetime]::UtcNow.ToString('o')
        environment=$Environment; verdict=$verdict; needs_confirmation=$confirm
        metrics=$metrics; comparisons=$comparisons; runs=$Runs
    }
}

# Parts of a sample whose metrics must be measured again to confirm the first-run outliers.
function Get-CellanMetricPart([string]$Name) {
    if ($Name -clike 'shared.*') { return 'shared' }
    if ($Name -clike 'blindspot_*') { return 'blindspot' }
    return 'wave'
}

function Get-CellanRecheckParts($Report) {
    $parts = @()
    foreach ($kind in 'fixed','stable') {
        foreach ($row in @($Report.comparisons[$kind].rows | Where-Object state -eq 'RECHECK')) {
            $part = Get-CellanMetricPart $row.metric
            if ($part -cnotin $parts) { $parts += $part }
        }
    }
    @('wave','shared','blindspot' | Where-Object { $_ -cin $parts })
}

# Adds the ms/MiB measurements of the anti-blind-spot cases to the relative comparison.
function Add-CellanBlindspotMetrics([Collections.IDictionary]$Metrics, $Blindspot) {
    foreach ($case in @($Blindspot.cases)) {
        foreach ($field in $case.metrics.PSObject.Properties) {
            if (!(Get-CellanMetricUnit -Name $field.Name)) { continue }
            $value = $field.Value
            if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -lt 0 -or
                [double]::IsNaN($value) -or [double]::IsInfinity($value)) { throw "Invalid blindspot metric $($case.case).$($field.Name)" }
            $Metrics.Add(('blindspot_' + $case.case + '.' + $field.Name), [double]$value)
        }
    }
}

# Explains which relative comparisons are void due to environment differences. Reference environments
# lack the flag list, so an id mismatch with identical visible fields is attributed to build flags.
function Get-CellanEnvironmentAlert($Current, $Fixed, $Stable) {
    $items = @()
    $comparable = @()
    foreach ($pair in @(@('fixed', $Fixed), @('stable', $Stable))) {
        $kind = $pair[0]
        $ref = $pair[1]
        if ($null -eq $ref -or (Get-CellanOptionalValue $ref 'legacy_wave_only')) { continue }
        $env = Get-CellanOptionalValue $ref 'environment'
        if ($null -eq $env) { continue }
        if ([string](Get-CellanOptionalValue $env 'id') -ceq [string]$Current.id) {
            $comparable += $kind
            continue
        }
        $diff = @()
        foreach ($field in 'cpu','processors','ram_gib','os','rustc','build') {
            $before = [string](Get-CellanOptionalValue $env $field)
            $now = [string](Get-CellanOptionalValue $Current $field)
            if ($before -cne $now) { $diff += [pscustomobject][ordered]@{ field=$field; reference=$before; current=$now } }
        }
        if (!$diff.Count) { $diff += [pscustomobject][ordered]@{ field='build_flags'; reference='(hash)'; current='(hash)' } }
        $items += [pscustomobject][ordered]@{ kind=$kind; commit=[string]$ref.commit; differences=$diff }
    }
    if (!$items.Count) { return $null }
    $mismatched = @($items | ForEach-Object { $_.kind })
    $fixedMismatch = $mismatched -contains 'fixed'
    $stableMismatch = $mismatched -contains 'stable'
    $allIncomparable = ($comparable.Count -eq 0)
    $action = if ($fixedMismatch -and $stableMismatch) {
        'Both fixed and stable relative comparisons are ENVIRONMENT (incomparable). Re-anchor docs/performance-fixed.json on this quiet machine (three clean runs of the published fixed commit, independent review) and recalibrate docs/performance-calibration.json for the new environment id.'
    } elseif ($fixedMismatch -and ($comparable -contains 'stable')) {
        'Only the fixed reference is ENVIRONMENT (incomparable); the stable reference matches the current environment and remains comparable. Re-anchor docs/performance-fixed.json on this quiet machine (three clean runs of the published fixed commit, independent review) and recalibrate docs/performance-calibration.json for the new environment id.'
    } elseif ($fixedMismatch) {
        'The fixed reference is ENVIRONMENT (incomparable) and no same-environment stable reference is available. Re-anchor docs/performance-fixed.json on this quiet machine (three clean runs of the published fixed commit, independent review) and recalibrate docs/performance-calibration.json for the new environment id.'
    } elseif ($stableMismatch -and ($comparable -contains 'fixed')) {
        'Only the stable reference is ENVIRONMENT (incomparable); the fixed reference matches the current environment and remains comparable (triggers RECHECK/WARN/FAIL normally). Archiving the next release on this environment will restore same-environment stable comparison.'
    } else {
        'The stable reference is ENVIRONMENT (incomparable). Archiving the next release on this environment will restore same-environment stable comparison.'
    }
    [pscustomobject][ordered]@{
        references = $items
        mismatched = $mismatched
        comparable = $comparable
        all_incomparable = $allIncomparable
        needs_fixed_reanchor = $fixedMismatch
        action = $action
    }
}

function Write-CellanEnvironmentAlert($Alert) {
    Write-Host ''
    Write-Host '================ PERFORMANCE ENVIRONMENT CHANGED ================' -ForegroundColor Yellow
    foreach ($item in $Alert.references) {
        Write-Host ("{0} reference {1}:" -f $item.kind, $item.commit) -ForegroundColor Yellow
        foreach ($d in $item.differences) { Write-Host ("  {0}: '{1}' -> '{2}'" -f $d.field, $d.reference, $d.current) -ForegroundColor Yellow }
    }
    Write-Host $Alert.action -ForegroundColor Yellow
    Write-Host '==================================================================' -ForegroundColor Yellow
    Write-Host ''
}

function Format-CellanDelta($Row) {
    if ($null -eq $Row.baseline) { return '缺少样本' }
    $number = [string]$Row.baseline
    switch ($Row.state) {
        'ENVIRONMENT' { return "$number（环境不可比）" }
        'SMALL' { return "$number（小于 1 ms）" }
        'NONPOSITIVE' { return "$number（无有效比率）" }
    }
    if ($null -eq $Row.change_pct) { return ('{0}（基准为 0，上限 {1} {2}）{3}' -f $number, $Row.floor, $Row.unit, $Row.state) }
    return ('{0} ({1:+0.0##;-0.0##;0.0}%) {2}' -f $number, $Row.change_pct, $Row.state)
}

function Write-CellanPerformanceReport($Report, [string]$Directory) {
    $utf8 = [Text.UTF8Encoding]::new($false)
    $envInfo = $Report.environment
    $fixed = $Report.comparisons.fixed
    $stable = $Report.comparisons.stable
    $tree = if ($Report.dirty) { '有未提交修改，仅供诊断' } else { '工作树干净' }
    $stableLabel = if ($stable.bundled_fallback) { '内置稳定版参考（无本机发版记录）' }
        elseif ($stable.carried_pointer) { "上一有成绩单的稳定版（$($stable.carried_pointer.Substring(0, 8)) 未过准入，沿用指针）" }
        else { '上一稳定版' }
    $severeRows = @(
        foreach ($row in @($fixed.rows | Where-Object state -eq 'SEVERE')) { [pscustomobject]@{ source='固定'; row=$row } }
        foreach ($row in @($stable.rows | Where-Object state -eq 'SEVERE')) { [pscustomobject]@{ source='稳定'; row=$row } }
    )
    $highlights = [ordered]@{
        'xlsx_open_save_delta_200k_x10.load_ms' = '打开 20 万行 × 10 列 XLSX'
        'xlsx_open_save_delta_200k_x10.delta_save_ms' = '增量保存同一工作簿'
        'recalc_full_100k_mixed.recalc_ms' = '10 万个混合公式全量重算'
        'sort_200k_x10.total_ms' = '20 万行 × 10 列排序'
        'app_grid_single_edit_30frames.total_ms' = '连续单格编辑 30 帧'
        'app_chart_scroll_50frames.chart_shapes_50frames_ms' = '模拟滚动 50 帧的图表绘制准备'
        'shared.frame_p95_ms' = '两人三表帧耗时 P95'
        'shared.converge_p95_ms' = '两端数据一致耗时 P95'
    }
    $table = @(
        '# CELLAN 性能成绩单'
        ''
        "**$($Report.verdict)**　提交 $($Report.commit)　$tree"
        ''
        "生成时间（UTC）$($Report.timestamp_utc)　共 $($fixed.rows.Count) 项指标"
        ''
        "$($envInfo.cpu) · $($envInfo.ram_gib) GiB · $($envInfo.os) · $($envInfo.rustc)"
        ''
        "构建 $($envInfo.build)　环境 $($envInfo.id)"
        ''
        '## 对比范围'
        ''
        '| 基准 | 提交 | 可比较 | 中位数超限 | 单轮超限 | 仅列数值 | 缺样或环境不可比 |'
        '| --- | --- | ---: | ---: | ---: | ---: | ---: |'
        "| 固定 | $($fixed.commit) | $($fixed.compared) | $($fixed.warnings) | $($fixed.transient) | $($fixed.rows.Count - $fixed.compared - $fixed.unverified) | $($fixed.unverified) |"
        "| $stableLabel | $($stable.commit) | $($stable.compared) | $($stable.warnings) | $($stable.transient) | $($stable.rows.Count - $stable.compared - $stable.unverified) | $($stable.unverified) |"
        ''
        "共运行 $($Report.runs.Count) 轮。耗时超过 max(基准 × 1.10, 基准 + 1 ms) 或内存增长超过 15% 时预警；首轮任一同环境超限项都会再测两轮取中位数。TRANSIENT 表示单轮超限，中位数正常。SEVERE 表示未校准指标三轮均退化超过 50%，须人工复核。缺样、环境差异和无效内存比率单列。只有已校准的同环境指标连续三轮超限才按相对退化阻断。"
        if ($severeRows.Count) {
            ''
            '## 需人工复核的大幅退化'
            ''
            '| 基准来源 | 指标 | 基准 | 当前 | 变化 |'
            '| --- | --- | ---: | ---: | ---: |'
            foreach ($entry in $severeRows) { "| $($entry.source) | $($entry.row.metric) | $($entry.row.baseline) | $($entry.row.current) | $($entry.row.change_pct)% |" }
        }
        ''
        if ($Report.PSObject.Properties['environment_alert'] -and $Report.environment_alert) {
            $alertObj = $Report.environment_alert
            $mismatchedKinds = @($alertObj.references | ForEach-Object { $_.kind })
            $fixedMismatch = $mismatchedKinds -contains 'fixed'
            $stableMismatch = $mismatchedKinds -contains 'stable'
            $comparableKinds = @(Get-CellanOptionalValue $alertObj 'comparable')
            $alertSummaryZh = if ($fixedMismatch -and $stableMismatch) {
                '固定基准与稳定版参考的环境均与当前不一致，两组相对比较均为“环境不可比”。请在安静的本机重锚固定基准（docs/performance-fixed.json）并重新校准（docs/performance-calibration.json），见 docs/performance-governance.md。'
            } elseif ($fixedMismatch -and ($comparableKinds -contains 'stable')) {
                '仅固定基准与当前环境不一致（固定基准列为“环境不可比”）；稳定版参考与当前环境一致，仍正常参与比较与复测。请在安静的本机重锚固定基准（docs/performance-fixed.json）并重新校准（docs/performance-calibration.json），见 docs/performance-governance.md。'
            } elseif ($fixedMismatch) {
                '固定基准与当前环境不一致（固定基准列为“环境不可比”），且无同环境稳定版参考。请在安静的本机重锚固定基准（docs/performance-fixed.json）并重新校准（docs/performance-calibration.json），见 docs/performance-governance.md。'
            } elseif ($stableMismatch -and ($comparableKinds -contains 'fixed')) {
                '仅稳定版参考与当前环境不一致（稳定版列为“环境不可比”）；固定基准与当前环境一致，仍正常参与比较与复测。在本环境归档下一稳定版后即可恢复同环境稳定版对比，见 docs/performance-governance.md。'
            } else {
                '稳定版参考与当前环境不一致（稳定版列为“环境不可比”）。在本环境归档下一稳定版后即可恢复同环境稳定版对比，见 docs/performance-governance.md。'
            }
            '## 环境变更提醒'
            ''
            foreach ($item in $alertObj.references) {
                foreach ($d in $item.differences) { "- $($item.kind) $($item.commit)：$($d.field) '$($d.reference)' → '$($d.current)'" }
            }
            ''
            $alertSummaryZh
            ''
        }
        '## 重点操作'
        ''
        "| 操作 | 当前 ms | 固定基准与变化 | $($stableLabel)与变化 |"
        '| --- | ---: | ---: | ---: |'
        foreach ($name in $highlights.Keys) {
            $f = $fixed.rows | Where-Object metric -eq $name
            if (!$f) { continue }
            $s = $stable.rows | Where-Object metric -eq $name
            "| $($highlights[$name]) | $($f.current) | $(Format-CellanDelta $f) | $(Format-CellanDelta $s) |"
        }
        ''
        '## 两人三个共享文件'
        ''
        '同机回环，每份 25 万行，每轮测量包括四组加入，每组重复五次。轮询峰值与加入总时间分开统计。连续编辑 60 秒，帧 P95 取两端合并后各采样窗口的最大 P95。'
        ''
        '| 轮次 | 加入时最慢轮询 ms | 编辑轮数 | 帧数 | 超过 50 ms | 最慢帧 ms | 帧 P95 ms | 结果一致 P95 ms | 采样工作集峰值 MiB |'
        '| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |'
        foreach ($run in $Report.runs) {
            $m = $run.shared
            $label = if ($run.PSObject.Properties['carried'] -and @($run.carried) -contains 'shared') { "$($run.index)（沿用第 1 轮）" } else { $run.index }
            "| $label | $($m.join_peak_ms) | $($m.pairs) | $($m.frames) | $($m.gt50) | $($m.frame_peak_ms) | $($m.frame_p95_ms) | $($m.converge_p95_ms) | $($m.rss_peak_mb) |"
        }
        if ($Report.runs.Count -gt 0 -and $Report.runs[0].PSObject.Properties['blindspot'] -and $null -ne $Report.runs[0].blindspot) {
            ''
            '## 反盲区专项门禁'
            ''
            '覆盖 Core 5 组核心反盲区回归（`perf_blindspot_regressions`）与 App 7 组真实场景硬门禁（`perf_blindspot_tests`）；任一用例失败、缺项或超硬上限即直接 `NO-GO`。'
            ''
            '| 轮次 | 用例 | 场景 | 结果 | 关键实测指标 |'
            '| ---: | --- | --- | --- | --- |'
            foreach ($run in $Report.runs) {
                if (!$run.PSObject.Properties['blindspot'] -or $null -eq $run.blindspot) { continue }
                $bsLabel = if ($run.PSObject.Properties['carried'] -and @($run.carried) -contains 'blindspot') { "$($run.index)（沿用第 1 轮）" } else { $run.index }
                foreach ($c in $run.blindspot.cases) {
                    $pairs = @($c.metrics.PSObject.Properties | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ', '
                    $st = if ($c.passed) { 'PASS' } else { 'FAIL' }
                    "| $bsLabel | $($c.case) | $($c.label) | $st | $pairs |"
                }
            }
        }
        ''
        '## 指标明细'
        ''
        '当前列取全部运行的中位数。百分比为当前值相对该列基准的变化，正数表示耗时或占用增加。完整报告和逐轮原始数据保存在同一目录。'
        ''
        "| 指标 | 单位 | 当前 | 固定基准与变化 | $($stableLabel)与变化 |"
        '| --- | --- | ---: | ---: | ---: |'
        for ($i=0; $i -lt $fixed.rows.Count; $i++) {
            $f = $fixed.rows[$i]
            $displayUnit = if ($f.unit -eq 'mb') { 'MiB' } else { 'ms' }
            "| $($f.metric) | $displayUnit | $($f.current) | $(Format-CellanDelta $f) | $(Format-CellanDelta $stable.rows[$i]) |"
        }
    )
    [IO.File]::WriteAllText((Join-Path $Directory 'report.md'), ($table -join "`n") + "`n", $utf8)
    [IO.File]::WriteAllText((Join-Path $Directory 'report.json'), ($Report | ConvertTo-Json -Depth 10) + "`n", $utf8)
}
