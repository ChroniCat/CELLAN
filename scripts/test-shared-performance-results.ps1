# Synthetic parser tests only. No cargo, network or workbooks.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'shared-performance-results.ps1')

$joinName = 'shared_perf_tests::three_shared_books_join_and_check_every_cell'
$liveName = 'shared_perf_tests::two_editors_three_tabs_converge_and_reopen'
$first = @(
    "test $joinName ... SHARED_JOIN round=1 rooms=3 rows=4099 changed=0 wall=25.01 poll_total=6.00 poll_peak=4.01 final_polls=[(1, 0.50), (2, 1.00)]"
    'SHARED_JOIN round=1 rooms=3 rows=4099 changed=1 wall=15.00 poll_total=4.00 poll_peak=2.00 final_polls=[(3, 1.00)]'
    'SHARED_JOIN round=1 rooms=3 rows=4099 changed=2049 wall=21.00 poll_total=5.00 poll_peak=3.00 final_polls=[(3, 0.50)]'
    'SHARED_JOIN round=1 rooms=3 rows=4099 changed=4099 wall=31.00 poll_total=8.00 poll_peak=6.00 final_polls=[(3, 2.00)]'
)
$second = $first -creplace "^test $joinName \.\.\. ", '' -creplace 'round=1', 'round=2' -creplace '25\.01', '15.00' -creplace '4\.01', '2.00'
$live = @(
    'ok'
    "test $liveName ... SHARED_LIVE pairs=10 seconds=30.01 frames=40 p95_ms=4.00 peak_ms=52.50 switch_peak_ms=1.15 edit_peak_ms=1.00 converge_p95_ms=9.01 gt50=1 rss_mib=123 process_cpu_ms=7500"
    'SHARED_LIVE pairs=12 seconds=31.02 frames=22 p95_ms=2.12 peak_ms=53.00 switch_peak_ms=1.15 edit_peak_ms=1.32 converge_p95_ms=10.20 gt50=1 rss_mib=100 process_cpu_ms=400'
)
$end = @('ok', 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 3000 filtered out; finished in 34.10s')
$lines = @('fixture C:\private\ignored-path', 'running 2 tests') + $first + $second + $live + $end
$prior = [Threading.Thread]::CurrentThread.CurrentCulture
try {
    [Threading.Thread]::CurrentThread.CurrentCulture = [cultureinfo]'de-DE'
    $json = ConvertFrom-SharedPerformanceLog $lines 4099 2 31 | ConvertTo-Json -Depth 6
    $report = $json | ConvertFrom-Json
} finally {
    [Threading.Thread]::CurrentThread.CurrentCulture = $prior
}
if ($json -match 'ignored-path' -or $report.schema_version -ne 1 -or $report.rows -ne 4099 -or
    $report.rounds -ne 2 -or $report.seconds -ne 31 -or $report.tests.Count -ne 2 -or
    $report.joins.Count -ne 8 -or $report.joins[0].final_polls[1].rooms -ne 2 -or
    $report.windows.Count -ne 2 -or $report.windows[1].process_cpu_ms -ne 400) { throw 'Invalid report layout' }
$expected = @{
    full_peak_ms = 3.005; one_peak_ms = 2; bulk_peak_ms = 3; all_peak_ms = 6
    full_wall_ms = 20.005; one_wall_ms = 15; bulk_wall_ms = 21; all_wall_ms = 31
    join_peak_ms = 6; frame_p95_ms = 4; converge_p95_ms = 10.20; frame_peak_ms = 53; switch_peak_ms = 1.15
    edit_peak_ms = 1.32; rss_peak_mb = 123; frames = 62; gt50 = 2; pairs = 12
}
foreach ($name in $expected.Keys) {
    if ($report.metrics.$name -ne $expected[$name]) { throw "Incorrect $name" }
}

# A short run has one window, and an odd number of rounds needs no averaging.
$short = $live[0..1] -creplace 'pairs=10 seconds=30\.01', 'pairs=6 seconds=0.12'
$third = $second -creplace 'round=2', 'round=3'
$odd = ConvertFrom-SharedPerformanceLog ($first + $second + $third + $short + $end) 4099 3 0
if ($odd.metrics.full_peak_ms -ne 2 -or $odd.windows.Count -ne 1 -or $odd.metrics.pairs -ne 6) { throw 'Invalid short run' }
$large = $first -creplace "^test $joinName \.\.\. ", '' -creplace '4099', '250000' -creplace '2049', '100000'
$single = ConvertFrom-SharedPerformanceLog (@("test $joinName ...") + $large + $short + $end) 250000 1 0
if ($single.metrics.bulk_peak_ms -ne 3 -or $single.joins.Count -ne 4) { throw 'Invalid one-round run' }

# Each mutation independently invalidates the otherwise valid two-round log.
$mutations = [ordered]@{
    $joinName = 'shared_perf_tests::renamed'
    $liveName = $joinName
    'test result:' = 'missing summary'
    '0 ignored' = '1 ignored'
    'round=1' = 'round=0'
    'round=2' = 'round=1'
    'changed=2049' = 'changed=1'
    'rows=4099' = 'rows=4098'
    'rooms=3' = 'rooms=2'
    '(2, 1.00)' = '(1, 1.00)'
    '(3, 2.00)' = '(3, 7.00)'
    'poll_peak=4.01' = 'poll_peak=NaN'
    'wall=21.00' = 'wall=21,00'
    'seconds=31.02' = 'seconds=30.99'
    'seconds=30.01' = 'seconds=29.00'
    'pairs=12' = 'pairs=10'
    'frames=22' = 'frames=2'
    'peak_ms=52.50' = 'peak_ms=49.99'
    'gt50=1' = 'gt50=41'
    'peak_ms=53.00' = 'peak_ms=52.00'
    'p95_ms=2.12' = 'p95_ms=Infinity'
    'rss_mib=100' = 'rss_mib=-1'
    'process_cpu_ms=400' = 'process_cpu_ms=999999999999999999999'
    ' process_cpu_ms=400' = ''
    'process_cpu_ms=7500' = 'process_cpu_ms=7500 process_cpu_ms=1'
}
$text = [string]::Join([Environment]::NewLine, $lines)
foreach ($case in $mutations.GetEnumerator()) {
    $bad = $text.Replace($case.Key, $case.Value) -split '\r?\n'
    try { [void](ConvertFrom-SharedPerformanceLog $bad 4099 2 31) } catch { continue }
    throw "Unexpected pass after changing '$($case.Key)'"
}
Write-Host "Shared performance results tests passed (including $($mutations.Count) invalid logs)"
