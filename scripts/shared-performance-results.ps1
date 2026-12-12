# Parse only the counters and fixed-precision timings emitted by shared_perf_tests.rs.
# Decimal conversion is culture independent and rejects NaN, infinity and overflow.
function Read-SharedPerformanceFields([string]$Text, [string[]]$Counters, [string[]]$Timings) {
    $data = [ordered]@{}
    foreach ($field in $Text.Split(' ')) {
        $key, $value = $field -split '=', 2
        if ($data.Contains($key)) { throw "Duplicate shared performance field '$key'" }
        if ($key -cin $Counters -and $value -cmatch '^[0-9]+$') {
            $data[$key] = [long]$value
        } elseif ($key -cin $Timings -and $value -cmatch '^[0-9]+\.[0-9]{2}$') {
            $data[$key] = [decimal]::Parse($value, [cultureinfo]::InvariantCulture)
        } else {
            throw "Unexpected shared performance field or value '$key'"
        }
    }
    if ($data.Count -ne $Counters.Count + $Timings.Count) { throw 'Missing shared performance field' }
    return $data
}

function Get-SharedPerformanceMedian([decimal[]]$Values) {
    [array]::Sort($Values)
    $mid = $Values.Count -shr 1
    if ($Values.Count % 2) { return $Values[$mid] }
    return ($Values[$mid - 1] + $Values[$mid]) / 2
}

function ConvertFrom-SharedPerformanceLog(
    [string[]]$Lines, [int]$Rows, [int]$Rounds, [int]$Seconds, [switch]$RequireResources, [switch]$RequireDelegated
) {
    $joinTest = 'shared_perf_tests::three_shared_books_join_and_check_every_cell'
    $liveTest = 'shared_perf_tests::two_editors_three_tabs_converge_and_reopen'
    $delegated = 'shared_perf_tests::three_shared_originals_delegate_autosave_and_reopen'
    $localEdit = 'shared_perf_tests::delegated_cell_batch_cannot_cover_an_earlier_local_only_change'
    $expected = @($joinTest, $liveTest)
    $samplesByTest = @{ $liveTest = [Collections.Generic.List[string]]::new() }
    if ($RequireDelegated) {
        $expected += @($delegated, $localEdit)
        $samplesByTest[$delegated] = [Collections.Generic.List[string]]::new()
    }
    $tests = @()
    $active = ''
    $passed = $false
    $joins = [Collections.Generic.List[object]]::new()
    foreach ($line in $Lines) {
        # With --nocapture libtest may prefix the first sample on the same line.
        if ($line -cmatch '^test (\S+) \.\.\. ?(.*)$') {
            $active = $Matches[1]
            if ($passed -or $active -cnotin $expected -or $active -cin $tests) {
                throw "Unexpected or repeated shared performance test '$active'"
            }
            $tests += $active
            $line = $Matches[2]
        }
        if ($active -and $line -cmatch '^(?:FAILED|ignored)(?:,.*)?$') { throw "Test did not pass '$active'" }
        if ($line -cmatch '^test result:') {
            if ($passed -or $tests.Count -ne $expected.Count -or
                $line -cnotmatch "^test result: ok\. $($expected.Count) passed; 0 failed; 0 ignored;") {
                throw 'Invalid shared performance test summary'
            }
            $passed = $true
            $active = ''
        }
        if ($line -notmatch 'SHARED_') { continue }
        if ($active -ceq $joinTest -and $line -cmatch '^SHARED_JOIN (.+) final_polls=\[\((.+)\)\]$') {
            $polls = $Matches[2] -csplit '\), \('
            $join = Read-SharedPerformanceFields $Matches[1] @('round','rooms','rows','changed') @('wall','poll_total','poll_peak')
            if ($join.round -lt 1 -or $join.round -gt $Rounds -or $join.rows -ne $Rows -or $join.rooms -ne 3 -or
                $join.poll_peak -gt $join.poll_total -or $join.poll_total -gt $join.wall) {
                throw "Invalid shared join in round $($join.round)"
            }
            $ready = 0
            $join.final_polls = @(foreach ($poll in $polls) {
                if ($poll -cnotmatch '^([1-3]), ([0-9]+\.[0-9]{2})$') { throw 'Invalid final poll' }
                $ms = [decimal]::Parse($Matches[2], [cultureinfo]::InvariantCulture)
                if ($ms -gt $join.poll_peak) { throw 'Final poll exceeds peak' }
                $ready += [int]$Matches[1]
                [ordered]@{ rooms = [int]$Matches[1]; ms = $ms }
            })
            if ($ready -ne 3) { throw 'Missing or repeated room completion' }
            $joins.Add([pscustomobject]$join)
        } elseif ($samplesByTest.ContainsKey($active)) {
            $samplesByTest[$active].Add($line)
        } else {
            throw 'Malformed or misplaced shared performance measurement'
        }
    }
    if (!$passed) { throw 'Missing passing shared performance test summary' }
    if ($joins.Count -ne 4 * $Rounds) { throw 'Unexpected shared join sample count' }

    $groups = [ordered]@{ full = 0; one = 1; bulk = [Math]::Min(100000, ($Rows -shr 1)); all = $Rows }
    $metrics = [ordered]@{}
    foreach ($name in $groups.Keys) {
        $samples = @($joins | Where-Object changed -eq $groups[$name])
        if ($samples.Count -ne $Rounds -or @($samples.round | Sort-Object -Unique).Count -ne $Rounds) {
            throw "Missing or repeated shared join round in group '$name'"
        }
        $metrics[$name + '_peak_ms'] = Get-SharedPerformanceMedian $samples.poll_peak
        $metrics[$name + '_wall_ms'] = Get-SharedPerformanceMedian $samples.wall
    }
    $metrics.join_peak_ms = ($joins | Measure-Object poll_peak -Maximum).Maximum
    # The two workloads restart their clocks and counters independently.
    # Keep the historical in-memory metrics comparable with fixed references.
    $live = ConvertFrom-SharedLiveMeasurements $samplesByTest[$liveTest] $Seconds -RequireResources:$RequireResources
    foreach ($key in $live.metrics.Keys) { $metrics[$key] = $live.metrics[$key] }
    $report = [ordered]@{
        schema_version = 1; rows = $Rows; rounds = $Rounds; seconds = $Seconds
        metrics = $metrics; tests = $tests; joins = $joins.ToArray(); windows = $live.windows
    }
    if ($live.Contains('resources')) { $report.resources = $live.resources }
    if ($RequireDelegated) {
        $report.delegated = ConvertFrom-SharedLiveMeasurements $samplesByTest[$delegated] $Seconds -RequireResources:$RequireResources
    }
    return $report
}

function ConvertFrom-SharedLiveMeasurements([string[]]$Lines, [int]$Seconds, [switch]$RequireResources) {
    $windows = [Collections.Generic.List[object]]::new()
    $resources = [Collections.Generic.List[object]]::new()
    $gauges = @('rss_bytes','private_bytes','threads','handles','calc_queued','calc_running','silent_snapshots')
    $cumulative = @('calc_finished','calc_withdrawn','disposed_batches')
    $prev = $null

    foreach ($line in $Lines) {
        if ($line -cmatch '^SHARED_RESOURCE (.+)$') {
            $sample = Read-SharedPerformanceFields $Matches[1] (@('pairs') + $gauges + $cumulative) @()
            # One baseline before edits, then one sample directly following each window.
            if ($resources.Count -ne $windows.Count -or
                (!$prev -and $sample.pairs -ne 0) -or ($prev -and $sample.pairs -ne $prev.pairs)) {
                throw 'Missing, repeated or misplaced process resource sample'
            }
            foreach ($key in @('rss_bytes','private_bytes','threads','handles')) {
                if ($sample[$key] -lt 1) { throw "Invalid process resource counter '$key'" }
            }
            if ($resources.Count) {
                foreach ($key in $cumulative) {
                    if ($sample[$key] -lt $resources[$resources.Count - 1].$key) {
                        throw "Cumulative process counter '$key' decreased"
                    }
                }
            }
            $sample.seconds = if ($prev) { $prev.seconds } else { 0 }
            $resources.Add([pscustomobject]$sample)
        } elseif ($line -cmatch '^SHARED_LIVE (.+)$') {
            $window = Read-SharedPerformanceFields $Matches[1] @('pairs','frames','gt50','rss_mib','process_cpu_ms') @(
                'seconds','p95_ms','peak_ms','switch_peak_ms','edit_peak_ms','converge_p95_ms'
            )
            # Each new edit pair requires at least one frame on both clients.
            $delta = $window.pairs
            if ($prev) {
                $delta -= $prev.pairs
                if ($window.seconds -lt $prev.seconds -or $window.peak_ms -lt $prev.peak_ms -or
                    $window.switch_peak_ms -lt $prev.switch_peak_ms -or $window.edit_peak_ms -lt $prev.edit_peak_ms) {
                    throw 'Shared live cumulative counters decreased'
                }
            }
            if ($delta -lt 1 -or $window.frames % 2 -or $window.frames -lt 2 * $delta -or $window.gt50 -gt $window.frames -or
                ($window.gt50 -gt 0 -and $window.peak_ms -lt 50) -or
                $window.p95_ms -gt $window.peak_ms -or $window.switch_peak_ms -gt $window.peak_ms -or
                $window.edit_peak_ms -gt $window.peak_ms) {
                throw "Invalid shared live window at pair $($window.pairs)"
            }
            $windows.Add([pscustomobject]$window)
            $prev = $window
        } else {
            throw 'Malformed or misplaced shared performance measurement'
        }
    }
    if (!$prev -or $prev.pairs -lt 6 -or $prev.seconds -lt $Seconds) { throw 'Incomplete shared live run' }
    # The log has no sequence numbers or explicit end marker. Only the last
    # window may be short. Scheduling delays can change the number of windows.
    $start = 0
    for ($i = 0; $i -lt $windows.Count - 1; $i++) {
        $w = $windows[$i]
        if ($w.seconds - $start -lt 30 -or ($w.pairs -ge 6 -and $w.seconds -gt $Seconds)) {
            throw 'Invalid intermediate shared live window'
        }
        $start = $w.seconds
    }

    $metrics = [ordered]@{}
    $metrics.frame_p95_ms = ($windows | Measure-Object p95_ms -Maximum).Maximum
    $metrics.converge_p95_ms = ($windows | Measure-Object converge_p95_ms -Maximum).Maximum
    $metrics.frame_peak_ms = $prev.peak_ms
    $metrics.switch_peak_ms = $prev.switch_peak_ms
    $metrics.edit_peak_ms = $prev.edit_peak_ms
    $metrics.rss_peak_mb = ($windows | Measure-Object rss_mib -Maximum).Maximum
    $metrics.frames = [long]($windows | Measure-Object frames -Sum).Sum
    $metrics.gt50 = [long]($windows | Measure-Object gt50 -Sum).Sum
    $metrics.pairs = $prev.pairs
    $report = [ordered]@{ metrics = $metrics; windows = $windows.ToArray() }
    if ($RequireResources -or $resources.Count) {
        if ($resources.Count -ne $windows.Count + 1) { throw 'Incomplete process resource samples' }
        $summary = [ordered]@{}
        foreach ($key in ($gauges + $cumulative)) {
            $initial = $resources[0].$key
            $last = $resources[$resources.Count - 1].$key
            $peak = $initial
            foreach ($point in $resources) {
                if ($point.$key -gt $peak) { $peak = $point.$key }
            }
            $summary[$key] = [ordered]@{
                initial = $initial; last = $last; peak = $peak; delta = $last - $initial
            }
        }
        # Keep optional observations separate from the fixed performance metric inventory.
        $report.resources = [ordered]@{ samples = $resources.ToArray(); summary = $summary }
    }
    return $report
}
