#requires -Version 5.1
# Offline unit tests for scripts/extended-performance-results.ps1 (F67).
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'extended-performance-results.ps1')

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

$cases = Get-CellanExtendedPerformanceCases
Assert-ExtTest ($cases.core.Count -eq 1 -and $cases.app.Count -eq 6) 'expected 1 core + 6 app cases'

$coreOk = @(
    'running 1 test'
    'test bench_data_ops_corpus ... '
    'PERF_EXTENDED_JSON: {"case":"bench_data_ops_corpus","passed":true,"workbooks":2,"pivots":1,"search_hits":25000}'
    'ok'
    'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out'
)
$coreParsed = ConvertFrom-ExtendedPerformanceLog -Lines $coreOk -Group core
Assert-ExtTest ($coreParsed.passed -and $coreParsed.case_count -eq 1 -and $coreParsed.cases[0].records -eq 1) 'valid core log'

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

$appOk = New-Object System.Collections.Generic.List[string]
foreach ($s in $cases.app) {
    $appOk.Add("test $($s.test) ... ")
    $appOk.Add("$($s.marker)ok")
}
$appOk.Add('test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 100 filtered out')
$appParsed = ConvertFrom-ExtendedPerformanceLog -Lines $appOk.ToArray() -Group app
Assert-ExtTest ($appParsed.passed -and $appParsed.case_count -eq 6) 'valid app interaction log'

$appMissingOne = @($appOk | Where-Object { $_ -notmatch 'perf_v24_scatter_hover' -and $_ -notmatch 'AUDIT scatter' })
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $appMissingOne -Group app } 'Invalid extended performance test summary'

$appUnknown = @('test perf_interaction_tests::unknown_case ... ok', 'test result: ok. 1 passed; 0 failed; 0 ignored;')
Assert-ExtFailure { ConvertFrom-ExtendedPerformanceLog -Lines $appUnknown -Group app } 'Unexpected or repeated'

# Syntax check on runner script
$parseErrs = $null
[void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'test-extended-performance.ps1'), [ref]$null, [ref]$parseErrs)
Assert-ExtTest ($parseErrs.Count -eq 0) 'test-extended-performance.ps1 syntax valid'

Write-Host "Extended performance result checks passed ($($PSVersionTable.PSVersion))"
