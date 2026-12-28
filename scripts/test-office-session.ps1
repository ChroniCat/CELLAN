# Offline COM ownership regressions. No Office installation or desktop required.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'office-session.ps1')

function Get-Process {
    param([int]$Id)
    if (!$Id) {
        if ($script:scenario -ne 'missing-snapshot') { [pscustomobject]@{Id=71} }
    } else { $script:fakeProcess }
}
function New-Object {
    param([string]$ComObject)
    if ($ComObject -ne 'Test.Application') { throw 'Unexpected ProgID' }
    $script:fakeApp
}
function Get-CellanOfficePid([long]$Window) {
    $script:lookups++
    switch ($script:scenario) {
        'old' { return 71 }
        'unidentified' { return 0 }
        'changed' { if ($script:lookups -gt 1) { return 71 } }
        'changed-at-exit' { if ($script:lookups -gt 2) { return 71 } }
    }
    return 81
}

foreach ($scenario in @('missing-snapshot','old','unidentified','no-window','visible','busy','unknown-count',
        'changed','stale','exited','new','busy-at-exit','changed-at-exit','visible-at-exit','benchmark')) {
    $lookups = 0
    $fakeApp = [pscustomobject]@{
        Hwnd = 9; Visible = $false; Quits = 0; Workbooks = [pscustomobject]@{Count=0}
    }
    $fakeApp | Add-Member ScriptMethod Quit { $this.Quits++ }
    $fakeProcess = [pscustomobject]@{
        Id=81; HasExited=$false; Handle=[IntPtr]1; StartTime=[DateTime]::Now; Disposed=0
    }
    $fakeProcess | Add-Member ScriptMethod Dispose { $this.Disposed++ }
    switch ($scenario) {
        'visible' { $fakeApp.Visible=$true }
        'no-window' { $fakeApp.Hwnd=0 }
        'busy' { $fakeApp.Workbooks.Count=1 }
        'unknown-count' { $fakeApp.Workbooks.Count=$null }
        'stale' { $fakeProcess.StartTime=$fakeProcess.StartTime.AddMinutes(-5) }
        'exited' { $fakeProcess.HasExited=$true }
    }
    $session = $null
    $errorText = ''
    try { $session = New-CellanOfficeSession 'Test.Application' } catch { $errorText = $_.Exception.Message }
    $accepted = $scenario -in @('new','busy-at-exit','changed-at-exit','visible-at-exit','benchmark')
    if ($accepted -ne ($null -ne $session)) { throw "Unexpected ownership ($scenario): $errorText" }
    if ($scenario -eq 'busy-at-exit') { $fakeApp.Workbooks.Count=1 }
    if ($scenario -in @('visible-at-exit','benchmark')) { $fakeApp.Visible=$true }
    Close-CellanOfficeSession $session -AllowVisible:($scenario -eq 'benchmark')
    $expected = [int]($scenario -in @('new','benchmark'))
    if ($fakeApp.Quits -ne $expected -or ($accepted -and $fakeProcess.Disposed -ne 1)) {
        throw "Unexpected release ($scenario)"
    }
    Write-Output "PASS $scenario accepted=$accepted quit=$expected"
}

foreach ($script in @('formula_diff\oracle_com.ps1', 'formula_diff\stateful_oracle.ps1',
        'formula_diff\verify_corpus_com.ps1','..\crates\core\tests\support\biff8_host_verify.ps1',
        '..\crates\core\tests\support\biff8_m0_generate_wps.ps1', 'bench-office-compare.py')) {
    $path = Join-Path $PSScriptRoot $script
    $source = Get-Content -LiteralPath $path -Raw -Encoding UTF8
    if ($script.EndsWith('.ps1')) {
        $errors = $null
        [void][Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$errors)
        if ($errors.Count) { throw "$script parse: $errors" }
    }
    $expected = if ($script.EndsWith('generate_wps.ps1')) { 2 } else { 1 }
    if ($source -match '(?i)New-Object\s+-ComObject|\.Quit\(|Stop-Process' -or
        [regex]::Matches($source,'New-CellanOfficeSession\b').Count -ne $expected -or
        [regex]::Matches($source,'Close-CellanOfficeSession\b').Count -ne $expected) {
        throw "$script must use the shared activation and cleanup checks"
    }
    Write-Output "PASS shared Office session in $script"
}

# #1605. Run from repository root with Windows PowerShell (5.1+) -NoProfile -File.
# Extract only the production matching predicate. Never invoke the benchmark,
# enumerate processes, launch a host, or run its sampling / cleanup logic.
$ErrorActionPreference = 'Stop'
$source = Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $PSScriptRoot 'bench-office-compare.py')
$trial = [regex]::Match($source, '(?ms)^def run_libreoffice_trial\(.*?(?=^def |\z)').Value
$scriptText = [regex]::Match($trial, '(?ms)^\s*ps_script\s*=\s*r?"""(.*?)"""').Groups[1].Value
if (!$scriptText) { throw 'Missing embedded LibreOffice trial source; review extraction.' }
$tokens = $null; $errors = $null
$tree = [System.Management.Automation.Language.Parser]::ParseInput($scriptText, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw "Embedded script did not parse: $errors" }
$name = 'Select-OwnedLibreOfficeWindow'
$defs = @($tree.FindAll({
    param($n)
    $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name
}, $true))
if ($defs.Count -ne 1) { throw 'Ambiguous selector definitions.' }
$calls = @($tree.FindAll({
    param($n)
    $n -is [Management.Automation.Language.CommandAst] -and $n.GetCommandName() -eq $name -and
    $n.Extent.StartOffset -gt $defs[0].Extent.EndOffset
}, $true))
if (!$calls.Count -or $scriptText -match '\$b\.MainWindowTitle\s+-like\s+"\*\$fname\*"') {
    throw 'The actual trial must use the selector without retaining the old first-title fallback.'
}
# The selector is a pure function with a param() block. Reject any
# change that would require external calls or real process state.
$body = $defs[0].Body
$commands = $body.FindAll({param($n) $n -is [Management.Automation.Language.CommandAst]}, $true)
foreach ($cmd in $commands) {
    if ($cmd.GetCommandName() -notin @('Where-Object','ForEach-Object','Select-Object','Sort-Object','Write-Output','Measure-Object')) {
        throw "Only local comparisons are permitted in this test. Review $($cmd.Extent.Text)"
    }
}
if ($body.Extent.Text -match 'Diagnostics\.|::(Start|Kill|Open|GetProcess|GetCurrent|GetActive|CreateInstance)|\.Kill\(|\.CloseMainWindow\(|::GetType|\$env:') {
    throw 'Expected a pure selector using only supplied records.'
}
if (!$body.ParamBlock) { throw 'Use param() in Select-OwnedLibreOfficeWindow.' }
$selector = $body.GetScriptBlock()
Write-Output 'Testing the deployed selector with synthetic snapshots.'
$time = [datetime]::SpecifyKind([datetime]'2026-01-15T09:30:00', [DateTimeKind]::Utc)
$uri = 'file:///D:/isolated%20root/lo_1/lo_profile'
$filename = 'bench_100000x10.xlsx'
function New-ProcessRecord {
    param(
        [int]$Number,
        [int]$ParentNumber = 80,
        [int]$Age = 2,
        [string]$Profile = $uri,
        [string]$Title = "$filename - LibreOffice Calc",
        [string]$Executable = 'soffice.bin'
    )
    $when = $time.AddSeconds($Age)
    $argsText = if ($Profile) { "-env:UserInstallation=$Profile" } else { '' }
    [pscustomobject]@{
        Id = $Number
        ProcessId = $Number
        ParentProcessId = $ParentNumber
        MainWindowTitle = $Title
        StartTime = $when
        CreationDate = $when
        Path = "D:\mock\$Executable"
        ExecutablePath = "D:\mock\$Executable"
        CommandLine = "D:\mock\$Executable --calc $argsText D:\isolated\bench_100000x10.xlsx"
        Name = $Executable
        HasExited = $false
    }
}
$launcher = New-ProcessRecord -Number 80 -ParentNumber 10 -Age 1 -Executable 'soffice.exe' -Title ''
$old = New-ProcessRecord -Number 71 -ParentNumber 70 -Age -30 -Profile 'file:///D:/isolated%20root/lo_0/lo_profile'
$new = New-ProcessRecord -Number 81
$other = New-ProcessRecord -Number 15 -Title 'other.xlsx - LibreOffice Calc'
$stale = New-ProcessRecord -Number 17 -Age -20
$missingStart = New-ProcessRecord -Number 18
$missingStart.StartTime = $null; $missingStart.CreationDate = $null
$bad = [System.Collections.Generic.List[string]]::new()

function Check-Selection {
    param([string]$Case, [object[]]$Rows, [int]$Expected, [object[]]$Existing = @($old))
    $actual = 0
    try {
        $named = @{
            Candidates = $Rows; Before = $Existing; Launcher = $launcher
            ProfileUri = $uri; FileName = $filename; StartedAtUtc = $time
        }
        $selected = & $selector @named
        if ($null -ne $selected) {
            if (@($selected).Count -ne 1 -or $null -eq $selected.Id -or $selected.Id -le 0) {
                throw 'Expected a single process identity or null.'
            }
            $actual = [int]$selected.Id
            if ($actual -eq 81 -and $selected.StartTime -ne $new.StartTime) {
                throw 'Same numeric ID does not establish process identity.'
            }
        }
        if ($actual -ne $Expected) { throw "got $actual expected $Expected" }
        Write-Output "PASS #1605 $Case -> $actual"
    } catch {
        $bad.Add("$Case $($_.Exception.Message)")
    }
}

Check-Selection 'old-only' @($old, $other) 0
Check-Selection 'old-first' @($old, $new) 81
Check-Selection 'new-first' @($new, $old) 81
Check-Selection 'launcher-80-window-81' @($other, $new) 81
Check-Selection 'empty' @() 0
Check-Selection 'two-eligible' @($new, (New-ProcessRecord -Number 82)) 0
Check-Selection 'wrong-name' @($other) 0
Check-Selection 'same-name-previous-failed-run' @($stale) 0 @($stale)
Check-Selection 'seen-but-same-time-resolution' @($new) 0 @($new)
Check-Selection 'before-launch' @($stale) 0
Check-Selection 'started-before-launcher' @((New-ProcessRecord -Number 86 -Age 0)) 0
Check-Selection 'missing-start' @($missingStart) 0
Check-Selection 'wrong-profile' @((New-ProcessRecord -Number 81 -Profile 'file:///D:/isolated%20root/lo_warmup/lo_profile')) 0
Check-Selection 'profile-prefix-only' @((New-ProcessRecord -Number 81 -Profile ($uri + '.old'))) 0
Check-Selection 'missing-profile' @((New-ProcessRecord -Number 81 -Profile '')) 0
Check-Selection 'wrong-parent' @((New-ProcessRecord -Number 81 -ParentNumber 175)) 0
Check-Selection 'unknown-parent' @((New-ProcessRecord -Number 81 -ParentNumber 0)) 0
Check-Selection 'reused-id-other-launch' @((New-ProcessRecord -Number 81 -ParentNumber 501 -Age 30)) 0 @($new)
Check-Selection 'same-id-changed-profile' @((New-ProcessRecord -Number 81 -Profile ($uri + '/stale') -Age 3)) 0 @($new)
Check-Selection 'old-matched-profile-but-no-new-window' @($stale, $other) 0 @($stale)
Check-Selection 'two-good-and-one-previous' @((New-ProcessRecord -Number 82), $old, $new) 0
Check-Selection 'one-good-and-one-near-match' @((New-ProcessRecord -Number 82 -Profile ($uri + '_old')), $new) 81
Check-Selection 'old-id-reused-and-profile-changed' @((New-ProcessRecord -Number 71 -Profile ($uri + '/other') -Age 5)) 0
Check-Selection 'other-application' @((New-ProcessRecord -Number 81 -Executable 'another.exe')) 0
Check-Selection 'invalid-pid' @((New-ProcessRecord -Number 0)) 0
Check-Selection 'filename-suffix' @((New-ProcessRecord -Number 81 -Title "copy_$filename - LibreOffice Calc")) 0
$otherDirectory = New-ProcessRecord -Number 81
$otherDirectory.Path = 'D:\another\soffice.bin'
Check-Selection 'other-installation' @($otherDirectory) 0
$exited = New-ProcessRecord -Number 81
$exited.HasExited = $true
Check-Selection 'exited' @($exited) 0
$filename = 'calc [new].xlsx'
Check-Selection 'literal-filename' @((New-ProcessRecord -Number 81)) 81
if ($bad.Count) { throw ("#1605 mismatches: " + ($bad -join ' | ')) }

foreach ($case in @('three-errors','timeout','unknown','ok','fallback','pending')) {
    $app = [pscustomobject]@{ Scenario=$case; Attempts=0; CalculationState=[int]($case -eq 'timeout'); Cache=77 }
    if ($case -eq 'unknown') { $app.CalculationState=$null }
    if ($case -eq 'pending') { $app.CalculationState=2 }
    foreach ($method in @('CalculateFullRebuild', 'CalculateFull', 'Calculate')) {
        $app | Add-Member ScriptMethod $method {
            $this.Attempts++
            if ($this.Scenario -eq 'three-errors' -or ($this.Scenario -eq 'fallback' -and $this.Attempts -lt 3)) {
                throw 'Simulated calculation failed'
            }
            if ($this.Scenario -eq 'pending' -and $this.Attempts -eq 2) { $this.CalculationState=0 }
            if ($null -ne $this.CalculationState -and $this.CalculationState -eq 0) { $this.Cache=2 }
        }
    }

    $observed = $null
    $reason = ''
    $limit = if ($case -eq 'timeout') { 0 } else { 2 }
    try {
        $method = Invoke-CellanOfficeRecalc -App $app -TimeoutSec $limit
        $observed = $app.Cache
    } catch { $reason = $_.Exception.Message }
    if ($case -in @('three-errors','timeout','unknown')) {
        if (!$reason -or $null -ne $observed) { throw "Used stale value after $case" }
    } elseif ($observed -ne 2) { throw "Missing calculation after $case ($reason)" }
    if ($case -in @('three-errors','fallback') -and $app.Attempts -ne 3) { throw "Missing retry for $case" }
    Write-Output "PASS #12 $case attempts=$($app.Attempts) observed=$observed"
}

# Old cache may already equal the expected total even on false return.
$verify = Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $PSScriptRoot '..\crates\core\tests\support\biff8_host_verify.ps1')
$block = [regex]::Match($verify, '(?ms)^ +\$refresh = Invoke-CellanPivotRefresh.*?(?=^ +\$rngAddr\s*=)').Value
if (!$block) { throw 'Missing host pivot verdict' }
$probe = [scriptblock]::Create($block)
foreach ($case in @('true','false','null','error','off')) {
    $RefreshPivots = $case -ne 'off'
    $pt = [pscustomobject]@{
        Scenario=$case; SourceData='Demo'; Calls=0
        DataBodyRange=[pscustomobject]@{ Value2 = $(if ($case -eq 'true') {1200} else {4500}) }
    }
    $pt | Add-Member ScriptMethod PivotCache { [pscustomobject]@{ SourceData = 'Demo' } }
    $pt | Add-Member ScriptMethod RefreshTable {
        $this.Calls++
        if ($this.Scenario -eq 'true') { $this.DataBodyRange.Value2 = 4500; return $true }
        if ($this.Scenario -eq 'false') { return $false }
        if ($this.Scenario -eq 'error') { throw 'Synthetic refresh failure' }
        return $null
    }
    $refreshed = $false
    $beforeVal = $pt.DataBodyRange.Value2
    $afterVal = $null
    . $probe
    if ($pt.Calls -ne [int]$RefreshPivots -or $refreshed -ne ($case -eq 'true') -or
        $refresh.called -ne ($case -notin @('off','error')) -or
        ($case -eq 'false' -and $refresh.returned -isnot [bool]) -or
        ($case -in @('false','null','error') -and !$refresh.error) -or
        ($refreshed -and ($beforeVal -ne 1200 -or $afterVal -ne 4500)) -or
        (!$refreshed -and $null -ne $afterVal)) { throw "Wrong pivot verdict for $case" }
    Write-Output "PASS #1674 $case called=$($pt.Calls) refreshed=$refreshed before=$beforeVal after=$afterVal"
}
