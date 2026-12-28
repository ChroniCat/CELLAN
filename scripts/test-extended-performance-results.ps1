#requires -Version 5.1
# Offline unit tests for scripts/extended-performance-results.ps1 (F67).
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'extended-performance-results.ps1')
. (Join-Path $PSScriptRoot 'registered-tests.ps1')

function Assert-ExtTest($Condition, [string]$Message) {
    if (!$Condition) { throw "Extended performance test failed: $Message" }
}

function Assert-ExtFailure([scriptblock]$Action, [string]$Expected) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -notlike "*$Expected*") { throw }
        return
    }
    throw "Expected failure containing '$Expected'"
}

Assert-CellanSelectedTests -Names 'unit' -Listed 'unit' -Optional @()
Assert-CellanSelectedTests -Names 'bench' -Listed 'bench' -Optional 'bench' -Ignored
Assert-ExtFailure { Assert-CellanSelectedTests -Names @() -Listed @() -Optional @() } 'No tests selected'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'old' -Listed @() -Optional @() } 'Missing registered'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'a','a' -Listed 'a' -Optional @() } 'duplicate expected'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'a' -Listed 'a','a' -Optional @() } 'duplicate or unexpected'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'Test' -Listed 'test' -Optional @() } 'unexpected registered'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'a' -Listed 'a' -Optional 'a' } 'Unexpected ignored'
Assert-ExtFailure { Assert-CellanSelectedTests -Names 'a' -Listed 'a' -Optional @() -Ignored } 'ordinary test'

$cases = Get-CellanExtendedPerformanceCases
Assert-ExtTest ($cases.core.Count -eq 1 -and $cases.app.Count -eq 6) 'expected 1 core + 6 app cases'

$coreOk = @(
    ''
    'running 1 test'
    'test bench_data_ops_corpus ... '
    'PERF_EXTENDED_JSON: {"case":"bench_data_ops_corpus","passed":true,"workbooks":2,"pivots":1,"search_hits":25000}'
    'ok'
    ''
    'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out'
    ''
)
$coreParsed = ConvertFrom-ExtendedPerformanceLog -Lines $coreOk -Group core
Assert-ExtTest ($coreParsed.passed -and $coreParsed.case_count -eq 1 -and $coreParsed.cases[0].records -eq 1) 'valid core log'
$coreJoined = @($coreOk[1], ($coreOk[2] + $coreOk[3]), 'ok', $coreOk[6])
$joined = ConvertFrom-ExtendedPerformanceLog -Lines $coreJoined -Group core
Assert-ExtTest ($joined.cases[0].records -eq 1) 'core JSON on the test title'

$coreMissingMarker = @(
    'test bench_data_ops_corpus ... ok'
    'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
)
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $coreMissingMarker -Group core } 'Missing required output marker'

$coreBadPassed = @(
    'test bench_data_ops_corpus ... '
    'PERF_EXTENDED_JSON: {"case":"bench_data_ops_corpus","passed":false}'
    'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
)
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $coreBadPassed -Group core } 'reported passed=False'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($coreJoined -replace 'true','false') -Group core } 'reported passed=False'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($coreJoined -replace '"case":"bench_data_ops_corpus"','"case":"other"') -Group core } 'Unexpected extended performance case'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines (@($coreOk[1..3]) + $coreOk[3..6]) -Group core } 'record count'

# The names and measurements here are independent of the parser. Keep the
# registered names and order from a serial --ignored --nocapture run.
$prefix = 'perf_stateful_workflow_tests::interactions::'
$measurements = [ordered]@{
    perf_v24_cse_commit = @(
        foreach ($n in 10000,20000,50000) {
            foreach ($connected in 'false','true') {
                1..3 | ForEach-Object { "AUDIT cse $n $connected 1.302 ok=true arrays=1 tail=Empty" }
            }
        }
    )
    perf_v24_formula_commit = @(
        foreach ($n in 100000,500000) {
            1..3 | ForEach-Object { "AUDIT formula $n 0.910 ok=true pending=true tail=Empty" }
        }
    )
    perf_v24_live_preview = @(
        foreach ($n in 100000,1000000) {
            foreach ($kind in 'idle','single','range') { 'AUDIT preview {0} {1} {{"frames":30}}' -f $n,$kind }
        }
    )
    perf_v24_receive_ops = @(
        foreach ($n in 10000,100000,250000) {
            1..3 | ForEach-Object { "AUDIT receive $n 0.918" }
        }
    )
    perf_v24_scatter_hover = @(
        foreach ($n in 20000,100000) {
            foreach ($kind in 'control','legend','plot') { 'AUDIT scatter {0} {1} {{"shapes_max":666,"overlay":{{"count":30}},"tess":{{"count":30}}}}' -f $n,$kind }
        }
    )
    perf_v24_smooth_target = @(
        'AUDIT scroll reachable start=60 current=120 remaining=None active=16 immediate=17 stats={"frames":180}'
        'AUDIT scroll clamp start=539.5198 current=539.5198 remaining=None active=0 immediate=0 stats={"frames":180}'
    )
}
$appOk = New-Object System.Collections.Generic.List[string]
$appJoined = New-Object System.Collections.Generic.List[string]
foreach ($log in $appOk,$appJoined) {
    $log.Add('')
    $log.Add('running 6 tests')
}
foreach ($name in $measurements.Keys) {
    $heading = "test $prefix$name ... "
    $appOk.Add($heading)
    $first = $true
    foreach ($sample in $measurements[$name]) {
        $appOk.Add($sample)
        if ($first) { $appJoined.Add($heading + $sample) } else { $appJoined.Add($sample) }
        $first = $false
    }
    $appOk.Add('ok')
    $appJoined.Add('ok')
}
foreach ($log in $appOk,$appJoined) {
    $log.Add('')
    $log.Add('test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 100 filtered out')
    $appParsed = ConvertFrom-ExtendedPerformanceLog -Lines $log.ToArray() -Group app
    Assert-ExtTest ($appParsed.passed -and $appParsed.case_count -eq 6) 'valid app interaction log'
    foreach ($case in $appParsed.cases) {
        Assert-ExtTest (($case.observations -join '|') -ceq ($measurements[$case.name] -join '|')) "values for $($case.name)"
        Assert-ExtTest ($case.test -ceq ($prefix + $case.name)) 'registered interaction name'
        Assert-ExtTest ($case.records -eq $measurements[$case.name].Count) "all samples for $($case.name)"
    }
    Assert-ExtTest (($appParsed.cases | Measure-Object records -Sum).Sum -eq 47) '47 app measurements'
}

$appMissingOne = @($appOk | Where-Object { $_ -notmatch 'perf_v24_scatter_hover' -and $_ -notmatch 'AUDIT scatter' })
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $appMissingOne -Group app } 'Invalid extended performance test summary'

$appUnknown = @('test perf_interaction_tests::unknown_case ... ok', 'test result: ok. 1 passed; 0 failed; 0 ignored;')
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $appUnknown -Group app } 'Unexpected or repeated'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace $prefix,'perf_interaction_tests::') -Group app } 'Unexpected or repeated'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines @('running 0 tests','test result: ok. 0 passed; 0 failed; 0 ignored;') -Group app } 'Invalid extended performance test summary'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines @('',' ') -Group app } 'Missing passing test summary'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appOk -notmatch 'scroll reachable') -Group app } 'record count'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace 'scroll reachable','scroll clamp') -Group app } 'record count'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace 'ok=true','ok=false') -Group app } 'did not pass'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace 'AUDIT cse','AUDIT formula') -Group app } 'Unexpected measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appOk -replace 'perf_v24_formula_commit','perf_v24_cse_commit') -Group app } 'Unexpected or repeated'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace 'AUDIT scroll reachable.*','ignored, profiling') -Group app } 'did not pass'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appOk -replace '^ok$','FAILED') -Group app } 'did not pass'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appOk -replace '0 failed','1 failed') -Group app } 'Invalid extended performance test summary'

$withoutBlanks = @($appJoined | Where-Object { $_.Trim() })
foreach ($rows in $withoutBlanks,(@('') + $withoutBlanks)) {
    $parsed = ConvertFrom-ExtendedPerformanceLog -Lines $rows -Group app
    Assert-ExtTest (($parsed.cases | Measure-Object records -Sum).Sum -eq 47) 'blank line invariance'
}
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($coreJoined -replace '"pivots":1','"pivots":0') -Group core } 'Invalid corpus measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -notmatch '^ok$') -Group app } 'Missing passing result'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace '0\.918','NaN') -Group app } 'Invalid measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace 'ok=true ','') -Group app } 'Invalid measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace '"frames":30','"frames":0') -Group app } 'Invalid measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appJoined -replace '"count":30','"count":29') -Group app } 'Invalid measurement'
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines ($appOk.ToArray() + $appOk.ToArray()) -Group app } 'Unexpected or repeated'

# Syntax check on runner script
$parseErrs = $null
[void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'test-extended-performance.ps1'), [ref]$null, [ref]$parseErrs)
Assert-ExtTest ($parseErrs.Count -eq 0) 'test-extended-performance.ps1 syntax valid'

Write-Host "Extended performance result checks passed ($($PSVersionTable.PSVersion))"
