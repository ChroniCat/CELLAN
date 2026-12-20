#requires -Version 5.1
# F67: Parser and validator for the extended ignored performance suite
# (synthetic bench_data_ops_corpus + 6 app perf_interaction_tests).
# Dot-sourcing never executes tests.

function Get-CellanExtendedPerformanceCases {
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
                test = 'perf_interaction_tests::perf_v24_smooth_target'
                marker = 'AUDIT scroll '
            }
            [ordered]@{
                name = 'perf_v24_live_preview'
                test = 'perf_interaction_tests::perf_v24_live_preview'
                marker = 'AUDIT preview '
            }
            [ordered]@{
                name = 'perf_v24_receive_ops'
                test = 'perf_interaction_tests::perf_v24_receive_ops'
                marker = 'AUDIT receive '
            }
            [ordered]@{
                name = 'perf_v24_formula_commit'
                test = 'perf_interaction_tests::perf_v24_formula_commit'
                marker = 'AUDIT formula '
            }
            [ordered]@{
                name = 'perf_v24_cse_commit'
                test = 'perf_interaction_tests::perf_v24_cse_commit'
                marker = 'AUDIT cse '
            }
            [ordered]@{
                name = 'perf_v24_scatter_hover'
                test = 'perf_interaction_tests::perf_v24_scatter_hover'
                marker = 'AUDIT scatter '
            }
        )
    }
}

function ConvertFrom-ExtendedPerformanceLog {
    param(
        [Parameter(Mandatory)][string[]]$Lines,
        [Parameter(Mandatory)][ValidateSet('core','app')][string]$Group
    )
    $specs = (Get-CellanExtendedPerformanceCases)[$Group]
    $expectedTests = @($specs | ForEach-Object { $_.test })
    $specByTest = @{}
    foreach ($s in $specs) { $specByTest[$s.test] = $s }

    $seenTests = @()
    $markerCounts = @{}
    foreach ($s in $specs) { $markerCounts[$s.test] = 0 }
    $activeTest = ''
    $summaryOk = $false

    foreach ($line in $Lines) {
        if ($line -cmatch '^test (\S+) \.\.\. ?(.*)$') {
            $activeTest = $Matches[1]
            if ($summaryOk -or $activeTest -cnotin $expectedTests -or $activeTest -cin $seenTests) {
                throw "Unexpected or repeated extended performance test '$activeTest' in group '$Group'"
            }
            $seenTests += $activeTest
            $rest = $Matches[2]
            if ($rest -cmatch '^(?:FAILED|ignored)(?:,.*)?$') {
                throw "Extended performance test did not pass: '$activeTest'"
            }
            continue
        }
        if ($activeTest -and $line -cmatch '^(?:FAILED|ignored)(?:,.*)?$') {
            throw "Extended performance test did not pass: '$activeTest'"
        }
        if ($line -cmatch '^test result:') {
            if ($summaryOk -or $seenTests.Count -ne $expectedTests.Count -or
                $line -cnotmatch "^test result: ok\. $($expectedTests.Count) passed; 0 failed; 0 ignored;") {
                throw "Invalid extended performance test summary for '$Group': $line"
            }
            $summaryOk = $true
            $activeTest = ''
            continue
        }
        if ($activeTest -and $specByTest.ContainsKey($activeTest)) {
            $marker = $specByTest[$activeTest].marker
            if ($line.Contains($marker)) {
                if ($marker -ceq 'PERF_EXTENDED_JSON:') {
                    if ($line -cmatch 'PERF_EXTENDED_JSON:\s*(\{.*\})\s*$') {
                        $rec = $Matches[1] | ConvertFrom-Json -ErrorAction Stop
                        if ($rec.passed -isnot [bool] -or !$rec.passed) {
                            throw "Extended performance case '$activeTest' reported passed=$($rec.passed)"
                        }
                    } else {
                        throw "Malformed PERF_EXTENDED_JSON line for '$activeTest'"
                    }
                }
                $markerCounts[$activeTest]++
            }
        }
    }

    if (!$summaryOk) {
        throw "Missing passing test summary for extended performance group '$Group'"
    }
    $cases = @()
    foreach ($s in $specs) {
        if ($markerCounts[$s.test] -lt 1) {
            throw "Missing required output marker '$($s.marker)' for '$($s.test)'"
        }
        $cases += [pscustomobject][ordered]@{
            name = $s.name
            test = $s.test
            passed = $true
            records = $markerCounts[$s.test]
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
