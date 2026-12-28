#requires -Version 5.1
# Exercise both launch paths without compiling the application or running admission.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'arch-baseline.ps1'), [ref]$null, [ref]$errors)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
foreach ($fn in 'Split-AppTestBatch','Invoke-PrebuiltTestSuite','Invoke-CargoTestSuite') {
    $node = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -ceq $fn }, $false)
    . ([scriptblock]::Create($node.Extent.Text))
}

function Assert-Rejected([string[]]$Lines, [string]$Why) {
    try { [void](Split-AppTestBatch $filters $Lines 1.0) }
    catch { return }
    throw "Accepted invalid batch: $Why"
}

$filters = @('arch_guard_tests', 'm6_', 'tx_exec::tests')
$summary = 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.01s'
$sample = @('test arch_guard_tests::m6_one ... ok', 'test tx_exec::tests::m6_two ... ok',
    'test tx_exec::tests::three ... ok', $summary)
function Invoke-FixtureTests {
    if (($args -join ' ') -cne '--test-threads=1 arch_guard_tests m6_ tx_exec::tests') { throw "Wrong arguments: $args" }
    $sample
}
$cargo = 'Invoke-FixtureTests'
$LASTEXITCODE = 0
$records = [System.Collections.Generic.List[string]]::new()
$gate = @(Invoke-PrebuiltTestSuite -Name fixture -TargetKey app-bin -TargetInfo @{exe=$cargo;dir=$PSScriptRoot} `
    -TestArgs '--test-threads=1' -AppFilters $filters -PassedCollector $records)
$fast = @(Invoke-CargoTestSuite -Name fixture -CargoArgs '--test-threads=1' -AppFilters $filters)
foreach ($group in @($gate, $fast)) {
    if (($group.suite -join ',') -cne 'app::arch_guard_tests,app::m6_,app::tx_exec::tests' -or
        ($group.passed -join ',') -cne '1,2,2' -or ($group.reused -join ',') -cne '0,1,1') {
        throw 'Incorrect suite results'
    }
}
if ($records.Count -ne 3 -or $records[0] -cne "app-bin`tarch_guard_tests::m6_one") { throw 'Incorrect handoff' }
Assert-Rejected $sample[0..2] 'missing summary'
Assert-Rejected ($sample + $summary) 'duplicate summary'
Assert-Rejected ($sample -replace '3 passed','4 passed') 'missing result'
Assert-Rejected ($sample -replace '0 failed','1 failed') 'failed'
Assert-Rejected ($sample -replace '0 ignored','1 ignored') 'ignored'
Assert-Rejected ($sample -replace 'm6_', 'M6_') 'empty filter or case mismatch'
Assert-Rejected ($sample -replace 'tx_exec::tests::three','other') 'unmatched name'
Assert-Rejected ($sample -replace 'three','m6_two') 'duplicate name'
# A single matching case can be the entire intersection of two logical suites.
$one = @(Split-AppTestBatch @('m3c_protocol_', 'm4_e2e_invariant_tests') @(
    'test m4_e2e_invariant_tests::m3c_protocol_case ... ok', ($summary -replace '3 passed','1 passed')) 0)
if ($one.Count -ne 2 -or $one[1].reused -ne 1) { throw 'Lost protocol overlap' }

# A successful-looking summary must not override a failed process exit.
$LASTEXITCODE = 1
$rejected = $false
try { [void](Invoke-CargoTestSuite -Name fixture -CargoArgs '--test-threads=1' -AppFilters $filters) }
catch { $rejected = $_.Exception.Message -like '*exit=1*' }
if (!$rejected) { throw 'Ignored nonzero Cargo exit' }
$LASTEXITCODE = 0
Write-Host 'App batch tests passed.'
