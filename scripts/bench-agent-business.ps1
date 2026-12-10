# Windows PowerShell 5.1+.
# Run in release by default. Use -DebugBuild for a quick, non-comparable development run.
# Every exact test starts its own host and worker. Do not parallelize samples.
[CmdletBinding()]
param(
    [ValidateSet('all', 'photos_by_id', 'summarize_books', 'clean_rows', 'split_exports')]
    [string]$Case = 'all',
    [ValidateRange(1, 30)]
    [int]$Repeat = 1,
    [switch]$DebugBuild,
    [string]$OutJson
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
if (-not $OutJson) {
    $OutJson = Join-Path $root ('target\agent-business-{0}.json' -f (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
}
$reportPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutJson)
$oldPath = $env:PATH
$oldScale = $env:CELLAN_AGENT_BUSINESS_BENCH
$expected = [ordered]@{
    photos_by_id = 1000
    summarize_books = 100
    clean_rows = 100000
    split_exports = 10000
}
$names = @($expected.Keys | Where-Object { $Case -eq 'all' -or $Case -eq $_ })
$build = if ($DebugBuild) { 'debug' } else { 'release' }
$records = [System.Collections.Generic.List[object]]::new()
Push-Location -LiteralPath $root
try {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
    $env:CELLAN_AGENT_BUSINESS_BENCH = 'full'
    $revision = & git rev-parse HEAD
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the benchmark revision.' }
    $changes = @(& git status --porcelain)
    if ($LASTEXITCODE -ne 0) { throw 'Cannot determine worktree state.' }
    $cargo = (Get-Command cargo.exe -CommandType Application).Source
    $baseArgs = @('test', '--offline', '--locked', '-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app')
    if (-not $DebugBuild) { $baseArgs += '--release' }
    for ($i = 1; $i -le $Repeat; $i++) {
        foreach ($name in $names) {
            Write-Host ("[agent-bench] {0} {1}/{2} ({3})" -f $name, $i, $Repeat, $build)
            $testName = "ai_agent::business_bench::$name"
            $testArgs = $baseArgs + @($testName, '--', '--exact', '--nocapture', '--test-threads=1')
            $lines = @(& $cargo @testArgs)
            if ($LASTEXITCODE -ne 0) {
                $lines | ForEach-Object { Write-Host $_ }
                throw "Benchmark failed: $testName"
            }
            $found = @(
                foreach ($line in $lines) {
                    if ($line -match 'AGENT_BUSINESS_JSON (\{.*\})') {
                        $Matches[1] | ConvertFrom-Json
                    }
                }
            )
            if ($found.Count -ne 1) {
                $lines | ForEach-Object { Write-Host $_ }
                throw "Expected one benchmark record from $testName, got $($found.Count)."
            }
            $sample = $found[0]
            if ($sample.case -ne $name -or $sample.scale -ne 'full' -or
                $sample.mode -ne 'offline_fixed_python' -or $sample.model_calls -ne 0 -or
                $sample.checks_total -ne $expected[$name] -or $sample.checks_correct -ne $sample.checks_total -or
                $sample.execution_ms -le 0 -or $sample.host_calls -le 0 -or $sample.scripts -le 0 -or
                $sample.host_peak_working_set_bytes -le 0 -or $sample.worker_job_peak_commit_bytes -le 0) {
                throw "Invalid or incomplete benchmark result: $($sample | ConvertTo-Json -Compress -Depth 6)"
            }
            $sample | Add-Member -NotePropertyName iteration -NotePropertyValue $i
            $records.Add($sample)
            Write-Host ('  {0}/{1} checks, {2:N1} ms, host peak {3:N1} MiB, worker peak {4:N1} MiB' -f
                $sample.checks_correct, $sample.checks_total, $sample.execution_ms,
                ($sample.host_peak_working_set_bytes / 1MB), ($sample.worker_job_peak_commit_bytes / 1MB))
        }
    }

    $summary = @(
        foreach ($name in $names) {
            $runs = @($records | Where-Object { $_.case -eq $name })
            $times = @($runs | ForEach-Object { $_.execution_ms } | Sort-Object)
            $mid = [int][Math]::Floor($times.Count / 2)
            $median = if ($times.Count % 2) { $times[$mid] } else { ($times[$mid-1] + $times[$mid]) / 2 }
            [ordered]@{
                case = $name
                samples = $runs.Count
                checks_correct = ($runs | Measure-Object checks_correct -Sum).Sum
                checks_total = ($runs | Measure-Object checks_total -Sum).Sum
                median_execution_ms = $median
                min_execution_ms = $times[0]
                max_execution_ms = $times[-1]
                max_host_peak_working_set_bytes = ($runs | Measure-Object host_peak_working_set_bytes -Maximum).Maximum
                max_worker_job_peak_commit_bytes = ($runs | Measure-Object worker_job_peak_commit_bytes -Maximum).Maximum
                model_calls = ($runs | Measure-Object model_calls -Sum).Sum
            }
        }
    )
    $report = [ordered]@{
        schema_version = 1
        generated_at_utc = [DateTime]::UtcNow.ToString('o')
        revision = $revision
        dirty_worktree = ($changes.Count -gt 0)
        profile = $build
        os = [Environment]::OSVersion.VersionString
        logical_processors = [Environment]::ProcessorCount
        repeat = $Repeat
        methodology = [ordered]@{
            mode = 'Offline fixed Python scripts, real warm sandbox subprocess and WorkbookBridge commits. No model, UI, network, or scheduler.'
            fixtures = 'Deterministic synthetic PNG and XLSX files in TestEnv. Each sample has a fresh host and worker process.'
            execution_ms = 'Worker startup through script execution, host operations, app commits and persisted outputs. Fixture setup and reopen validation excluded.'
            sandbox_ms = 'Subset of execution_ms including IPC and host callbacks. host_callback_ms is a subset of sandbox_ms.'
            host_peak_working_set_bytes = 'Windows host process lifetime peak working set through output persistence, including setup, before validation.'
            worker_job_peak_commit_bytes = 'Windows sandbox job peak committed bytes through the final script. Different memory metric from host; do not sum.'
            checks = 'Per SKU: exact embedded PNG bytes. Per book: file name, row count and cents. Per cleaned row: original and normalized text. Per exported row: department, order and invoice. All output workbooks are reopened.'
        }
        summary = $summary
        samples = $records.ToArray()
    }
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($reportPath))
    [IO.File]::WriteAllText($reportPath, ($report | ConvertTo-Json -Depth 10), [Text.UTF8Encoding]::new($false))
    Write-Host "[agent-bench] Report: $reportPath"
}
finally {
    $env:PATH = $oldPath
    $env:CELLAN_AGENT_BUSINESS_BENCH = $oldScale
    Pop-Location
}
