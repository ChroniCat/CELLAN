# Offline tests use read-only M0/v2 snapshots and in-memory mutations.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'performance-inventory.ps1')

function Assert-CellanRejection {
    param([scriptblock]$Action, [string]$Expected)
    try { & $Action }
    catch {
        if ($_.Exception.Message -notlike "*$Expected*") { throw }
        return
    }
    throw "Expected rejection containing '$Expected'"
}

$contractPath = Join-Path $PSScriptRoot '..\docs\architecture-baseline-m0.json'
$raw = Get-Content -LiteralPath $contractPath -Raw -Encoding UTF8
function Assert-CellanInvalidSample {
    param([scriptblock]$Mutate, [string]$Expected)
    $sample = ($raw | ConvertFrom-Json).perf
    & $Mutate $sample
    Assert-CellanRejection { Assert-CellanPerformanceInventory -Performance $sample } $Expected
}

$m0 = ($raw | ConvertFrom-Json).perf
$v2 = (Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\docs\architecture-baseline-v2.json') -Raw -Encoding UTF8 |
    ConvertFrom-Json).perf
if (@(Assert-CellanPerformanceInventory -Performance $m0).Count -or
    @(Assert-CellanPerformanceInventory -Performance $v2 -ContractPath $contractPath).Count) {
    throw 'Inventory checks must not emit pipeline output'
}

# Reconstruct the in-memory types returned by arch-baseline.ps1 before serialization.
$live = [ordered]@{}
$units = @{ ms = 0; mb = 0 }
foreach ($section in @('core_wave_benches','app_wave_benches')) {
    $table = [ordered]@{}
    foreach ($prop in $m0.$section.PSObject.Properties) {
        $record = [pscustomobject]@{ bench = $prop.Name; metrics = $prop.Value }
        if (@(Add-CellanBenchmark -Table $table -Record $record -Section $section).Count) {
            throw 'Benchmark insertion must not emit pipeline output'
        }
        foreach ($key in $prop.Value.PSObject.Properties.Name) {
            $unit = Get-CellanMetricUnit -Name $key
            if ($unit) { $units[$unit]++ }
        }
    }
    Assert-CellanRejection { Add-CellanBenchmark -Table $table -Record $record -Section $section } 'Duplicate benchmark'
    $live[$section] = $table
}
if ($units.ms -ne 47 -or $units.mb -ne 4) { throw 'Incorrect M0 metric classification' }
$live.core_perf_regressions = @(foreach ($suite in $m0.core_perf_regressions) {
    $entry = [ordered]@{}
    foreach ($prop in $suite.PSObject.Properties) { $entry[$prop.Name] = $prop.Value }
    $entry.ignored_names = @(if ($entry.ignored) { 'bench_data_ops_corpus' })
    $entry
})
Assert-CellanPerformanceInventory -Performance $live
$live.core_perf_regressions[-1].ignored_names = @('different_test')
Assert-CellanRejection { Assert-CellanPerformanceInventory -Performance $live } 'Unexpected ignored'
$live.core_perf_regressions[-1].Remove('ignored_names')
Assert-CellanRejection { Assert-CellanPerformanceInventory -Performance $live } 'Incomplete ignored_names'
$live.core_perf_regressions[-1].ignored_names = @('bench_data_ops_corpus')
$live.core_perf_regressions[0].passed++
$live.core_wave_benches.cell_memory_1m_num.rss_delta_mb = -0.1
$live.app_wave_benches.app_startup_and_1440_frames.idle_repaint_delay_ms = -1
$live.core_wave_benches.date_format_100k | Add-Member -NotePropertyName extra_ms -NotePropertyValue 0
$extra = '{"bench":"extra","metrics":{"elapsed_ms":0.01}}' | ConvertFrom-Json
Add-CellanBenchmark -Table $live.app_wave_benches -Record $extra -Section app_wave_benches
Assert-CellanPerformanceInventory -Performance $live

$live.app_wave_benches.Remove('app_chart_scroll_50frames')
Assert-CellanRejection { Assert-CellanPerformanceInventory -Performance $live -SkipApp } 'Missing benchmark'
$live.app_wave_benches.Clear()
Assert-CellanPerformanceInventory -Performance $live -SkipApp
Assert-CellanRejection { Assert-CellanPerformanceInventory -Performance $live } 'Missing benchmark'

foreach ($bad in @('{"bench":"","metrics":{}}','{"metrics":{"ms":1}}','{"bench":"test"}')) {
    $record = $bad | ConvertFrom-Json
    Assert-CellanRejection { Add-CellanBenchmark -Table $table -Record $record -Section app_wave_benches } 'Invalid benchmark'
}
Assert-CellanRejection { Add-CellanBenchmark $table @{bench='x';metrics=@{}} app_wave_benches } 'Empty metrics'
Assert-CellanRejection { Add-CellanBenchmark $table @{bench='x';metrics=@(1)} app_wave_benches } 'Expected an object'
foreach ($bad in @($null, $true, '0', [double]::NaN, [double]::PositiveInfinity, [double]::NegativeInfinity)) {
    Assert-CellanRejection { Add-CellanBenchmark $table @{bench='x';metrics=@{ms=$bad}} app_wave_benches } 'Invalid number'
}
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.PSObject.Properties.Remove('date_format_100k') } 'Missing benchmark'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.date_format_100k.PSObject.Properties.Remove('ms') } 'Missing metric'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.date_format_100k.n = 100 } 'Changed workload'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.spilled_set_cow_100k.spilled_len = 0 } 'Changed workload'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_styles_3000_open_save.styles = 1 } 'Changed workload'
Assert-CellanInvalidSample { param($p) $p.app_wave_benches.app_ai_set_cells_footprint_500x1500styles.styles = 1 } 'Changed workload'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.date_format_100k.total_len = 1.5 } 'Invalid metric type'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_styles_3000_open_save.used_delta = 1 } 'Invalid metric type'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_styles_3000_open_save.used_delta = $false } 'Expected incremental save'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_open_save_delta_200k_x10.edit_used_delta = $false } 'Expected incremental save'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_open_save_delta_200k_x10.edit_used_delta = 'true' } 'Invalid metric type'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.xlsx_styles_3000_open_save.used_delta = 'true' } 'Invalid metric type'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.cell_memory_1m_num.payload_mb = -1 } 'Negative metric'
Assert-CellanInvalidSample { param($p) $p.core_wave_benches.date_format_100k.ms = -0.1 } 'Negative metric'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions = $p.core_perf_regressions[1..4] } 'Missing regression'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions += $p.core_perf_regressions[0] } 'duplicate suite'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions[0].passed = 5 } 'failed inventory'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions[0].passed = '6' } 'Invalid passed'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions[0].ignored = 1 } 'failed inventory'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions[0].failed = 1 } 'failed inventory'
Assert-CellanInvalidSample { param($p) $p.core_perf_regressions[0].status = 'FAIL' } 'failed inventory'
Write-Host "CELLAN performance inventory tests passed on PowerShell $($PSVersionTable.PSVersion)"
