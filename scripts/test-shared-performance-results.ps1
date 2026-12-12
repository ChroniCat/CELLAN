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

# Resource samples are optional for old logs. A sampled run has an initial
# reading plus one matching observation for every completed edit window.
if ($report.PSObject.Properties['resources']) { throw 'Unexpected resources in a legacy report' }
$baseline = 'SHARED_RESOURCE pairs=0 rss_bytes=128974848 private_bytes=150000000 threads=12 handles=221 calc_queued=3 calc_running=1 calc_finished=10 calc_withdrawn=0 silent_snapshots=2 disposed_batches=7'
$mid = 'SHARED_RESOURCE pairs=10 rss_bytes=129000000 private_bytes=170000000 threads=15 handles=225 calc_queued=6 calc_running=2 calc_finished=17 calc_withdrawn=1 silent_snapshots=3 disposed_batches=8'
$last = 'SHARED_RESOURCE pairs=12 rss_bytes=104857600 private_bytes=145000000 threads=11 handles=220 calc_queued=0 calc_running=0 calc_finished=21 calc_withdrawn=1 silent_snapshots=0 disposed_batches=11'
$head = $first + $second + @('ok', "test $liveName ... $baseline")
$window1 = $live[1].Substring("test $liveName ... ".Length)
$sampled = $head + @($window1, $mid, $live[2], $last) + $end
$sampleReport = ConvertFrom-SharedPerformanceLog $sampled 4099 2 31 -RequireResources |
    ConvertTo-Json -Depth 6 | ConvertFrom-Json
$points = $sampleReport.resources.samples
$stats = $sampleReport.resources.summary
if ($points.Count -ne 3 -or $points[0].seconds -ne 0 -or $points[1].seconds -ne 30.01 -or
    $points[2].pairs -ne 12 -or $stats.private_bytes.delta -ne -5000000 -or
    $stats.private_bytes.peak -ne 170000000 -or $stats.handles.last -ne 220 -or
    $stats.calc_queued.initial -ne 3 -or $stats.calc_finished.delta -ne 11 -or
    $stats.disposed_batches.delta -ne 4 -or $stats.silent_snapshots.last -ne 0) {
    throw 'Invalid sampled resource trend'
}
foreach ($name in $expected.Keys) {
    if ($sampleReport.metrics.$name -ne $expected[$name]) { throw "Sampling changed $name" }
}
# A six-round smoke run has just one window. Keep byte counters and signed
# differences above 32-bit range exact, even with a comma decimal separator.
$largeBaseline = $head -creplace 'private_bytes=150000000', 'private_bytes=12884901888'
$shortWindow = $window1.Replace('pairs=10 seconds=30.01', 'pairs=6 seconds=0.12')
$shortLast = $last.Replace('pairs=12', 'pairs=6').Replace('private_bytes=145000000', 'private_bytes=4294967296')
try {
    [Threading.Thread]::CurrentThread.CurrentCulture = [cultureinfo]'de-DE'
    $oneWindow = ConvertFrom-SharedPerformanceLog ($largeBaseline + @($shortWindow, $shortLast) + $end) 4099 2 0 -RequireResources
    if ($oneWindow.resources.samples.Count -ne 2 -or $oneWindow.resources.samples[1].seconds -ne 0.12d -or
        $oneWindow.resources.summary.private_bytes.delta -ne -8589934592) {
        throw 'Incorrect single-window or large-counter trend'
    }
} finally {
    [Threading.Thread]::CurrentThread.CurrentCulture = $prior
}
$badSamples = @(
    @{ lines = $lines; required = $true }
    @{ lines = $head + @($window1, $live[2], $last) + $end }
    @{ lines = $head + @($window1, $mid, $live[2]) + $end }
    @{ lines = $head + @($window1, $mid, $mid, $live[2], $last) + $end }
    @{ lines = $lines[0..($lines.Count - 3)] + @($last) + $end }
    @{ lines = $sampled -creplace 'pairs=12 rss_bytes', 'pairs=11 rss_bytes' }
    @{ lines = $sampled -creplace 'handles=220', 'handles=0' }
    @{ lines = $sampled -creplace 'threads=12 ', '' }
    @{ lines = $sampled -creplace 'calc_finished=21', 'calc_finished=16' }
    @{ lines = $sampled -creplace 'calc_withdrawn=1', 'calc_withdrawn=-1' }
    @{ lines = $sampled -creplace 'private_bytes=145000000', 'private_bytes=NaN' }
)
foreach ($case in $badSamples) {
    try {
        [void](ConvertFrom-SharedPerformanceLog $case.lines 4099 2 31 -RequireResources:([bool]$case['required']))
    } catch { continue }
    throw "Invalid resource log accepted: $($case.lines -join ' ')"
}
Write-Host "Resource trend checks passed (including $($badSamples.Count) invalid sample sets)"

# The current suite has a second independent editor run and a correctness-only test.
$guard = 'shared_perf_tests::delegated_cell_batch_cannot_cover_an_earlier_local_only_change'
$delegate = 'shared_perf_tests::three_shared_originals_delegate_autosave_and_reopen'
$guardLine = "test $guard ... ok"
$delegatedLines = @("test $delegate ... $baseline", ($window1 -creplace 'p95_ms=4\.00', 'p95_ms=5.00'),
    $mid, $live[2], $last, 'ok')
$remaining = $sampled -creplace '2 passed;', '4 passed;'
$current = @($guardLine) + $delegatedLines + $remaining
$both = ConvertFrom-SharedPerformanceLog $current 4099 2 31 -RequireDelegated -RequireResources |
    ConvertTo-Json -Depth 6 | ConvertFrom-Json
if ($both.tests.Count -ne 4 -or $both.metrics.frame_p95_ms -ne 4 -or $both.delegated.metrics.frame_p95_ms -ne 5 -or
    $both.windows.Count -ne 2 -or $both.delegated.windows.Count -ne 2 -or
    $both.resources.samples.Count -ne 3 -or $both.delegated.resources.samples.Count -ne 3) {
    throw 'Shared editor runs must be reported independently'
}
$badSuites = @(
    @{ lines = $sampled }
    @{ lines = $delegatedLines + $remaining }
    @{ lines = @($guardLine) + $remaining }
    @{ lines = @($guardLine) + $current }
    @{ lines = $current -creplace '4 passed;', '2 passed;' }
    @{ lines = $current -creplace "$guard \.\.\. ok", "$guard ... FAILED" }
    @{ lines = @($guardLine, $window1) + $delegatedLines + $remaining }
    @{ lines = @($guardLine, "test $delegate ... ok") + $remaining }
    @{ lines = @($guardLine) + $delegatedLines[0..3] + $remaining }
    @{ lines = @($guardLine) + ($delegatedLines -creplace 'seconds=31.02', 'seconds=30.99') + $remaining }
)
foreach ($case in $badSuites) {
    try { [void](ConvertFrom-SharedPerformanceLog $case.lines 4099 2 31 -RequireDelegated -RequireResources) } catch { continue }
    throw "Invalid delegated suite accepted: $($case.lines -join ' ')"
}
Write-Host "Delegated autosave checks passed (including $($badSuites.Count) invalid suites)"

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
