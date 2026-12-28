#requires -Version 5.1
# No packaging, keys, services, network or real build. Exercise the exact build
# and M4 functions with local commands replaced by deterministic test doubles.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
. (Join-Path $PSScriptRoot 'candidate-state.ps1')
$repoRoot = Split-Path -Parent $PSScriptRoot
$releaseCommit = 'a'*40
$profileData = $null

function Read-TestFunctions([string]$File, [string[]]$Names) {
    $errs = $null
    $ast = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot $File), [ref]$null, [ref]$errs)
    if ($errs) { throw $errs[0] }
    $defs = @($ast.FindAll({
        param($a)
        $a -is [Management.Automation.Language.FunctionDefinitionAst] -and $a.Name -in $Names
    },$true))
    if ($defs.Count -ne $Names.Count) { throw "Missing functions from $File" }
    [scriptblock]::Create(($defs.Extent.Text -join [char]10))
}
. (Read-TestFunctions 'publish.ps1' @('Assert-ReleaseBuildInputs','Invoke-ReleaseCargoBuild','Save-ReleaseAdmission'))
. (Read-TestFunctions 'biff8_m4_gate.ps1' @('Assert-M4Candidate','Invoke-CargoStep','Parse-CargoTestSummary'))
function git {
    $global:LASTEXITCODE=0
    if ($args[2] -eq 'rev-parse') {
        $script:check++
        if ($check -eq $at) {
            if ($fault -eq 'query') { $global:LASTEXITCODE=128; return }
            if ($fault -eq 'empty') { return }
            if ($fault -eq 'commit') { return 'b'*40 }
        }
        return $releaseCommit
    }
    if ($args[2] -ne 'status' -or '--untracked-files=all' -notin $args) { throw 'Unexpected git command' }
    if ($check -eq $at) {
        if ($fault -eq 'status') { $global:LASTEXITCODE=128; return }
        if ($fault -eq 'dirty') { return '?? new.rs' }
    }
}
function cargo {
    if ('--locked' -notin $args) { throw 'Unlocked build' }
    $script:attempts++
    if ($args[0] -eq 'test') {
        'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.10s'
        $global:LASTEXITCODE=0
        return
    }
    if (($attempts -eq 1) -ne ('--offline' -in $args)) { throw 'Incorrect retry' }
    'stdout is not a success signal'
    $global:LASTEXITCODE=if ($attempts -le $failures) {101} else {0}
}
function Test-Refusal([scriptblock]$Code) {
    try { & $Code | Out-Null }
    catch {
        if ($_.Exception.Message -notmatch 'Cannot identify candidate|Cannot verify candidate|Candidate changed|Diagnostic inputs changed|PGO input changed') { throw }
        return
    }
    throw "Unexpected success ($fault at $at)"
}

$check=0
$at=-1
$gitState = Get-CellanCandidateState $repoRoot
foreach ($failures in 0,1,2) {
    $attempts=0; $check=0
    $ok = Invoke-ReleaseCargoBuild -AllowOnlineFallback
    if ($ok -isnot [bool] -or $ok -ne ($failures -lt 2) -or $attempts -ne [math]::Min(2,$failures+1) -or
        $check -ne 2*$attempts) { throw 'Wrong build retry or candidate check count' }
}
$attempts=0; $check=0
if ((Invoke-ReleaseCargoBuild) -or $attempts -ne 1 -or $check -ne 2) { throw 'Unwanted online build' }
function Test-OfflineStep {
    Invoke-CargoStep -Label 'test' -Group 'unit' -CargoArgs @('test','--locked','--offline') -RequirePositivePassed $true
}
$check=0
$initial = Test-OfflineStep
if ($check -ne 2) { throw 'Missing M4 check' }
$failures=1
foreach ($fault in 'query','status','empty','commit','dirty') {
    foreach ($at in 1..4) {
        $attempts=0; $check=0
        Test-Refusal { Invoke-ReleaseCargoBuild -AllowOnlineFallback }
        if ($check -ne $at -or $attempts -ne [math]::Floor($at/2)) { throw 'Unwanted build after mismatch' }
        if ($at -le 2) {
            $attempts=0; $check=0
            Test-Refusal { Test-OfflineStep }
            if ($check -ne $at -or $attempts -ne $at-1) { throw 'Unwanted M4 run after mismatch' }
        }
        if ($at -eq 1) {
            $check=0
            Test-Refusal { Save-ReleaseAdmission '' }
        }
    }
}
$check=0; $at=1; $fault='dirty'
$gitState=Get-CellanCandidateState $repoRoot
Test-Refusal { Assert-M4Candidate 'diagnostic' }
function Get-CellanFileSha256 { 'changed' }
$profileData=@{path='synthetic';sha256='original'}
Test-Refusal { Assert-ReleaseBuildInputs 'profile swap' }
Write-Host 'Candidate boundary tests passed'
