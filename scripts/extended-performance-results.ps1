#requires -Version 5.1
# F67: Parser and validator for the extended ignored performance suite
# (synthetic bench_data_ops_corpus + 6 app interaction tests).
# Dot-sourcing never executes tests.

function Get-CellanExtendedAppFilter {
    # The Rust module path is different from the filename perf_interaction_tests.rs.
    'perf_stateful_workflow_tests::interactions::'
}

function Get-CellanExtendedPerformanceCases {
    $appFilter = Get-CellanExtendedAppFilter
    [ordered]@{
        core = @(
            [ordered]@{
                name = 'bench_data_ops_corpus'
                test = 'bench_data_ops_corpus'
                marker = 'PERF_EXTENDED_JSON:'
            }
        )
        app = @(
            [ordered]@{
                name = 'perf_v24_smooth_target'
                test = $appFilter + 'perf_v24_smooth_target'
                marker = 'AUDIT scroll '
                samples = @('reachable','clamp')
                repeats = 1
            }
            [ordered]@{
                name = 'perf_v24_live_preview'
                test = $appFilter + 'perf_v24_live_preview'
                marker = 'AUDIT preview '
                samples = @('100000 idle','100000 single','100000 range','1000000 idle','1000000 single','1000000 range')
                repeats = 1
            }
            [ordered]@{
                name = 'perf_v24_receive_ops'
                test = $appFilter + 'perf_v24_receive_ops'
                marker = 'AUDIT receive '
                samples = @('10000','100000','250000')
                repeats = 3
            }
            [ordered]@{
                name = 'perf_v24_formula_commit'
                test = $appFilter + 'perf_v24_formula_commit'
                marker = 'AUDIT formula '
                samples = @('100000','500000')
                repeats = 3
            }
            [ordered]@{
                name = 'perf_v24_cse_commit'
                test = $appFilter + 'perf_v24_cse_commit'
                marker = 'AUDIT cse '
                samples = @('10000 false','10000 true','20000 false','20000 true','50000 false','50000 true')
                repeats = 3
            }
            [ordered]@{
                name = 'perf_v24_scatter_hover'
                test = $appFilter + 'perf_v24_scatter_hover'
                marker = 'AUDIT scatter '
                samples = @('20000 control','20000 legend','20000 plot','100000 control','100000 legend','100000 plot')
                repeats = 1
            }
        )
    }
}

function ConvertFrom-ExtendedPerformanceLog {
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string[]]$Lines,
        [Parameter(Mandatory)][ValidateSet('core','app')][string]$Group
    )
    $specs = (Get-CellanExtendedPerformanceCases)[$Group]
    $expectedTests = @($specs | ForEach-Object { $_.test })
    $specByTest = @{}
    foreach ($s in $specs) { $specByTest[$s.test] = $s }

    $seenTests = @()
    $observations = @{}
    $sampleCounts = @{}
    foreach ($s in $specs) { $observations[$s.test] = [Collections.Generic.List[string]]::new() }
    $activeTest = ''
    $summaryOk = $false

    foreach ($raw in $Lines) {
        if ([string]::IsNullOrWhiteSpace($raw)) { continue }
        $line = $raw.Trim()
        if ($line -cmatch '^test (\S+) \.\.\. ?(.*)$') {
            $previous = $activeTest
            $activeTest = $Matches[1]
            if ($summaryOk -or $activeTest -cnotin $expectedTests -or $activeTest -cin $seenTests) {
                throw "Unexpected or repeated extended performance test '$activeTest' in group '$Group'"
            }
            if ($previous) { throw "Missing passing result for '$previous'" }
            $seenTests += $activeTest
            # With --nocapture the first println! can follow the title on this same line.
            $line = $Matches[2].Trim()
        }
        if ($line -cmatch '^(?:FAILED|ignored)(?:[ ,].*)?$') {
            throw "Extended performance test did not pass: '$activeTest'"
        }
        if ($line -cmatch '^running (\d+) tests?$' -and [int]$Matches[1] -ne $expectedTests.Count) {
            throw "Invalid extended performance test summary for '$Group': $line"
        }
        if ($line -cmatch '^test result:') {
            if ($activeTest -or $summaryOk -or $seenTests.Count -ne $expectedTests.Count -or
                $line -cnotmatch "^test result: ok\. $($expectedTests.Count) passed; 0 failed; 0 ignored;") {
                throw "Invalid extended performance test summary for '$Group': $line"
            }
            $summaryOk = $true
            $activeTest = ''
            continue
        }
        if ($line -ceq 'ok') {
            if (!$activeTest) { throw "Invalid extended performance test summary for '$Group': unexpected ok" }
            $activeTest = ''
            continue
        }
        if ($line -cnotmatch '^(?:PERF_EXTENDED_JSON:|AUDIT )') { continue }
        $spec = $specByTest[$activeTest]
        if (!$spec -or !$line.StartsWith($spec.marker, [StringComparison]::Ordinal)) {
            throw "Unexpected measurement for '$activeTest': $line"
        }
        if ($Group -eq 'core') {
            if ($line -cnotmatch '^PERF_EXTENDED_JSON:\s*(\{.*\})$') {
                throw "Malformed PERF_EXTENDED_JSON line for '$activeTest'"
            }
            $rec = $Matches[1] | ConvertFrom-Json -ErrorAction Stop
            if ($rec.passed -isnot [bool] -or !$rec.passed) {
                throw "Extended performance case '$activeTest' reported passed=$($rec.passed)"
            }
            if ($rec.case -cne $activeTest) {
                throw "Unexpected extended performance case '$($rec.case)' for '$activeTest'"
            }
            foreach ($field in 'workbooks','pivots','search_hits') {
                $value = $rec.$field
                if (($value -isnot [int] -and $value -isnot [long]) -or $value -le 0) {
                    throw "Invalid corpus measurement: $field"
                }
            }
        } else {
            if ($line -cmatch ' ok=false(?: |$)') {
                throw "Extended performance test did not pass: '$activeTest'"
            }
            $payload = $line.Substring($spec.marker.Length)
            $key = ''
            foreach ($sample in $spec.samples) {
                if ($payload.StartsWith("$sample ", [StringComparison]::Ordinal)) {
                    $key = "$activeTest $sample"
                    break
                }
            }
            if (!$key) { throw "Unexpected measurement for '$activeTest': $line" }
            $value = $payload.Substring($sample.Length + 1)
            switch -CaseSensitive ($spec.name) {
                'perf_v24_receive_ops' { $valid = $value -cmatch '^[0-9]+(?:\.[0-9]+)?$' }
                'perf_v24_formula_commit' { $valid = $value -cmatch '^[0-9]+(?:\.[0-9]+)? ok=true pending=(true|false) tail=.+' }
                'perf_v24_cse_commit' { $valid = $value -cmatch '^[0-9]+(?:\.[0-9]+)? ok=true arrays=[0-9]+ tail=.+' }
                'perf_v24_live_preview' { $valid = ($value | ConvertFrom-Json -ErrorAction Stop).frames -eq 30 }
                'perf_v24_smooth_target' {
                    $valid = $value -cmatch '^start=\S+ current=\S+ remaining=.+ active=\d+ immediate=\d+ stats=(\{.+\})$' -and
                        ($Matches[1] | ConvertFrom-Json -ErrorAction Stop).frames -eq 180
                }
                'perf_v24_scatter_hover' {
                    $scatter = $value | ConvertFrom-Json -ErrorAction Stop
                    $valid = $scatter.overlay.count -eq 30 -and $scatter.tess.count -eq 30
                }
                default { throw "Missing observation check for '$activeTest'" }
            }
            if (!$valid) { throw "Invalid measurement for '$key': $value" }
            $sampleCounts[$key] = 1 + [int]$sampleCounts[$key]
        }
        # Retain each synthetic observation, including the first one on the title line.
        $observations[$activeTest].Add($line)
    }

    if (!$summaryOk) {
        throw "Missing passing test summary for extended performance group '$Group'"
    }
    $cases = @()
    foreach ($s in $specs) {
        if ($observations[$s.test].Count -lt 1) {
            throw "Missing required output marker '$($s.marker)' for '$($s.test)'"
        }
        if ($Group -eq 'core') {
            if ($observations[$s.test].Count -ne 1) { throw "Invalid record count for '$($s.test)'" }
        } else {
            foreach ($sample in $s.samples) {
                $key = "$($s.test) $sample"
                $count = [int]$sampleCounts[$key]
                if ($count -ne $s.repeats) {
                    throw "Invalid record count for '$key': expected $($s.repeats), got $count"
                }
            }
        }
        $cases += [pscustomobject][ordered]@{
            name = $s.name
            test = $s.test
            passed = $true
            records = $observations[$s.test].Count
            observations = $observations[$s.test].ToArray()
        }
    }
    return [pscustomobject][ordered]@{
        schema_version = 1
        group = $Group
        passed = $true
        case_count = $cases.Count
        cases = $cases
    }
}
