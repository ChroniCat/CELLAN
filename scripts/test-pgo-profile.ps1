#requires -Version 5.1
# A simulated toolchain drives the actual collector. No build or app launch.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
. (Join-Path $PSScriptRoot 'performance-report.ps1')
. (Join-Path $PSScriptRoot 'pgo-profile.ps1')
$lab = Join-Path (Split-Path -Parent $PSScriptRoot) ('target\test-tmp\pgo ' + [guid]::NewGuid().ToString('N'))
$tree = Join-Path $lab 'training'
$fake = Join-Path $tree 'scripts'
$store = Join-Path $lab 'ready'
[void][IO.Directory]::CreateDirectory($fake)
$commitId = 'a'*40
$machine = 'rustc synthetic'
$invoked = [Collections.Generic.List[string]]::new()
$compiled = [Collections.Generic.List[string]]::new()
$submitted = [Collections.Generic.List[string]]::new()
$overlap = [pscustomobject]@{ armed=$false; interrupt=$false; output=''; target='' }
$waveCatalog = @(Get-CellanPgoWaveNames)
function Get-CellanPgoCompiler { return $machine }
function Get-CellanPgoStore { return $store }
function Get-CellanCandidateState { [pscustomobject]@{commit=$commitId;git_dirty=$false} }
function Get-TestTool { return 'Invoke-TestMerge' }
function Ensure-CellanCargoPath {}
function Invoke-TestBuild {
    if ('--offline' -notin $args -or '--locked' -notin $args -or $env:CARGO_ENCODED_RUSTFLAGS -or
        $env:CARGO_PROFILE_RELEASE_OPT_LEVEL -or $env:SC_FAIL_SAVE_STEP) { throw 'Leaked build inputs' }
    $compiled.Add($env:CARGO_TARGET_DIR)
    $global:LASTEXITCODE=0
}
function Write-TestStream {
    $folder=Split-Path -Parent $env:LLVM_PROFILE_FILE
    $label=Split-Path -Leaf $folder
    $invoked.Add($label)
    if ($label -eq $fault) { return }
    [IO.File]::WriteAllText((Join-Path $folder 'cellan-12-34_0.profraw'),$label)
}
function Invoke-TestExecutable {
    $global:LASTEXITCODE=0
    if ('--one' -in $args) {
        Write-TestStream
        if ($fault -eq 'probe') { '{"error":"save2 failed"}'; return }
        [IO.File]::WriteAllText((Join-Path $env:SC_PERF_DIR 'qa07-mixed-100000.xlsx'),'abc')
        '{"kind":"mixed","cells":100000,"source_rows":256,"fixture_bytes":3,"save_ms":12,"save2_ms":7}'
        if ($fault -eq 'probeExit') { $global:LASTEXITCODE=2 }
        return
    }
    $names = @($waveCatalog)
    if ('--filter' -in $args) {
        $filter=$args[[array]::IndexOf($args,'--filter')+1]
        $names=@($names | Where-Object { $_.Contains($filter) })
    }
    if ($fault -eq 'missingBoth') { $names=@($names | Where-Object { $_ -cne 'date_format_100k' }) }
    Write-TestStream
    if ('--list' -in $args) {
        if ($fault -eq 'empty') { '[]'; return }
        ConvertTo-Json -InputObject $names -Compress
        return
    }
    foreach ($name in $names) {
        if ($fault -eq 'short' -and $name -ceq $names[0]) { continue }
        $row = 'PERF_WAVE_JSON: {"bench":"' + $name + '","metrics":{"ms":4}}'
        $row
        if ($fault -eq 'duplicate' -and $name -ceq $names[0]) { $row }
    }
    if ($fault -eq 'waveExit') { $global:LASTEXITCODE=1 }
}
function Invoke-TestApp {
    param($FilePath,$ArgumentList,$RedirectStandardError,$WindowStyle,[switch]$PassThru)
    Write-TestStream
    $n = if ($fault -eq 'frames') { 119 } else { 120 }
    [IO.File]::WriteAllText($RedirectStandardError,"[scroll] dt n=$n update() n=$n")
    $obj=[pscustomobject]@{HasExited=$false;ExitCode=[int]($fault -eq 'appExit')}
    $obj | Add-Member ScriptMethod 'WaitForExit' { if ($args.Count) { return ($fault -ne 'timeout') } }
    $obj | Add-Member ScriptMethod 'Kill' { $this.HasExited=$true }
    $obj | Add-Member ScriptMethod 'Dispose' {}
    return $obj
}
function Invoke-TestMerge {
    $global:LASTEXITCODE=0
    if ($fault -eq 'merge') { $global:LASTEXITCODE=2; return }
    $files=@($args | Select-Object -Skip 3)
    # Stop the first collector after training but before it reads the raw files.
    # Run a second copy against the same parent, down to identical raw filenames.
    if ($overlap.armed) {
        $overlap.armed=$false
        $outer=$env:CARGO_TARGET_DIR
        $temp=$env:TEMP
        $raw=$env:LLVM_PROFILE_FILE
        $sums=@($files | ForEach-Object { Get-CellanFileSha256 $_ })
        $fake=Join-Path $lab 'second\scripts'
        [void][IO.Directory]::CreateDirectory($fake)
        $fault=if ($overlap.interrupt) { 'waveExit' } else { 'none' }
        $inner={ & $collect -WorkDir $shared -Output $overlap.output -SkipAppBench -BenchFilter 'date_format' }
        if ($overlap.interrupt) { Expect-Rejection $inner } else { & $inner }
        $overlap.target=$compiled[-1]
        if (!$outer.StartsWith((Join-Path $tree 'target\pgo\')) -or
            !$overlap.target.StartsWith((Join-Path $lab 'second\target\pgo\')) -or
            $env:CARGO_TARGET_DIR -cne $outer -or $env:TEMP -cne $temp -or $env:LLVM_PROFILE_FILE -cne $raw -or
            (@($files | ForEach-Object { Get-CellanFileSha256 $_ }) -join ',') -cne ($sums -join ',')) {
            throw 'Inner training interfered with pending merge'
        }
        $global:LASTEXITCODE=0
    }
    $sources=@($files | ForEach-Object { [IO.File]::ReadAllText($_) })
    $runs=@($files | ForEach-Object { Split-Path -Parent (Split-Path -Parent $_) } | Sort-Object -Unique)
    if ($runs.Count -ne 1 -or $sources -contains 'unmeasured') { throw 'Mixed runs or setup probes' }
    $submitted.Add($runs[0])
    $hdr=[byte[]](0x81,0x69,0x66,0x6f,0x72,0x70,0x6c,0xff)
    [IO.File]::WriteAllBytes($args[2],($hdr + ([byte[]]::new(128))))
}
$src=[IO.File]::ReadAllText((Join-Path $PSScriptRoot 'pgo_collect.ps1'))
$src=[regex]::Replace($src,'(?m)^\.\s+\(Join-Path \$PSScriptRoot [^\r\n]+\)\s*$','')
$src=$src.Replace('$PSScriptRoot','$fake').Replace('$llvmProfdata = Find-LlvmProfdata','$llvmProfdata = Get-TestTool')
$src=$src.Replace('& cargo ','& Invoke-TestBuild ').Replace('& $Exe ','& Invoke-TestExecutable ').Replace('Start-Process ','Invoke-TestApp ')
if ($src -match '&\s*(cargo|rustc|\$Exe)\b|Start-Process') {
    # Drop the unused original compiler locator, then check the remaining calls.
    $src=$src.Remove($src.IndexOf('function Find-LlvmProfdata'),$src.IndexOf('$repoRoot =')-$src.IndexOf('function Find-LlvmProfdata'))
}
if ($src -match '&\s*(cargo|rustc|\$Exe)\b|Start-Process') { throw 'Unexpected external command' }
$collect=[scriptblock]::Create($src)
function Expect-Rejection([scriptblock]$Test, [string]$Reason) {
    try { & $Test | Out-Null } catch {
        if ($Reason -and $_.Exception.Message -cne $Reason) { throw }
        Write-Host "Checked rejection ($fault) $($_.Exception.Message)"
        return
    }
    throw "Expected rejection of $fault"
}
$prior=@{}
foreach ($name in 'CARGO_ENCODED_RUSTFLAGS','CARGO_PROFILE_RELEASE_OPT_LEVEL','SC_FAIL_SAVE_STEP','CELLAN_PGO_PROFDATA') {
    $prior[$name]=[Environment]::GetEnvironmentVariable($name,'Process')
}
$oldTarget=$env:CARGO_TARGET_DIR
$origin=$PWD.Path
try {
    $env:CARGO_ENCODED_RUSTFLAGS='override'
    $env:CARGO_PROFILE_RELEASE_OPT_LEVEL='2'
    $env:SC_FAIL_SAVE_STEP='sync-all'
    $env:CELLAN_PGO_PROFDATA=$null
    # First exercise the real restriction. Then model the compiler's paths
    # relative to the simulated machine root, regardless of the checkout name.
    $fault='compilerPath'
    $pathError='PGO paths cannot contain whitespace'
    Expect-Rejection { & $collect } $pathError
    $nativePathCheck=${function:Test-CellanPgoCompilerPath}
    function Test-CellanPgoCompilerPath([string]$Path) {
        if (!$Path.StartsWith($lab+'\',[StringComparison]::OrdinalIgnoreCase)) { throw 'Outside simulated root' }
        & $nativePathCheck ($Path.Substring($lab.Length))
    }
    Expect-Rejection { & $collect -WorkDir (Join-Path $lab 'raw data') } $pathError
    Expect-Rejection { & $collect -Output (Join-Path $lab 'bad file.profdata') } $pathError
    if ($compiled.Count) { throw 'Unexpected build for invalid PGO path' }
    foreach ($fault in 'app','fixture','wave','probe','probeExit','waveExit','empty','short','duplicate','frames','appExit','timeout','merge','missingBoth') {
        $reason=if ($fault -eq 'missingBoth') { 'Incomplete core workload' }
        Expect-Rejection { & $collect } $reason
        if ((Resolve-CellanPgoProfile $tree $commitId '') -or $env:CARGO_TARGET_DIR -cne $oldTarget -or
            $env:CARGO_ENCODED_RUSTFLAGS -cne 'override' -or $env:CARGO_PROFILE_RELEASE_OPT_LEVEL -cne '2' -or
            $env:SC_FAIL_SAVE_STEP -cne 'sync-all' -or $PWD.Path -cne $origin) { throw "State leaked for $fault" }
        Write-Host "Rejected $fault"
    }
    $fault='none'
    Expect-Rejection { & $collect -SkipCoreBench -SkipAppBench }
    Expect-Rejection { & $collect -SkipCoreBench -BenchFilter 'wave' }
    $shared=Join-Path $lab 'common'
    foreach ($interrupt in $false,$true) {
        $outer=Join-Path $lab "outer-$interrupt.profdata"
        $overlap.output=Join-Path $lab "inner-$interrupt.profdata"
        $overlap.armed=$true
        $overlap.interrupt=$interrupt
        $priorCount=$submitted.Count
        & $collect -WorkDir $shared -Output $outer
        $outerProfile=Resolve-CellanPgoProfile $tree $commitId $outer
        if ($overlap.armed -or !$outerProfile -or $outerProfile.path -ne $outer) { throw 'Lost original profile' }
        if ($interrupt) {
            if ($submitted.Count -ne $priorCount+1 -or (Test-Path -LiteralPath $overlap.output) -or
                (Test-Path -LiteralPath ($overlap.output+'.json'))) { throw 'Published interrupted inner batch' }
        } elseif ($submitted.Count -ne $priorCount+2 -or $submitted[-2] -eq $submitted[-1] -or
                  !(Resolve-CellanPgoProfile (Join-Path $lab 'second') $commitId $overlap.output)) {
            throw 'Expected two independent training receipts'
        }
        Write-Host "Verified overlapping collectors interrupt=$interrupt"
    }
    $explicit=Join-Path $lab 'explicit.profdata'
    $invoked.Clear()
    & $collect -WorkDir $shared -Output $explicit -SkipAppBench -BenchFilter 'xlsx_'
    if (($invoked -join ',') -cne 'unmeasured,wave') { throw 'Unexpected filtered workload' }
    $chosen=Resolve-CellanPgoProfile $tree $commitId $explicit
    if ($chosen.automatic -or $chosen.path -ne $explicit) { throw 'Bad explicit handoff' }
    $fault='partialFilter'
    $filtered=[IO.File]::ReadAllText("$explicit.json") | ConvertFrom-Json
    $oneCase=@($filtered.steps[0].selected[0])
    Expect-Rejection { Assert-CellanPgoCases $oneCase $oneCase $filtered.filter } 'Incomplete core workload'
    $fault='none'
    Expect-Rejection { & $collect -Output $explicit }
    $invoked.Clear()
    & $collect -WorkDir $shared -SkipCoreBench
    if (($invoked -join ',') -cne 'fixture,app') { throw 'Wrong app-only workload' }
    if ($submitted[-1] -eq $submitted[-2] -or $compiled[-1] -eq $compiled[-3]) { throw 'Shared collector roots' }
    $invoked.Clear()
    & $collect -SkipAppBench
    if (($invoked -join ',') -cne 'unmeasured,wave,fixture') { throw 'Wrong core-only workload' }
    & $collect
    $chosen=Resolve-CellanPgoProfile $tree $commitId ''
    if (!$chosen.automatic -or !$chosen.path.StartsWith($store)) { throw 'Valid training result not selected' }
    $path=$chosen.path
    $text=[IO.File]::ReadAllText("$path.json")
    $env:CELLAN_PGO_PROFDATA=$explicit
    if ((Resolve-CellanPgoProfile $tree $commitId '').path -ne $path) { throw 'Selected partial result' }
    foreach ($fault in 'commit','compiler','target','complete','foreignRaw','otherBook','missing','duplicate','digest','missingCase','replacedCase') {
        $r=ConvertFrom-Json $text
        switch ($fault) {
            'commit' { $r.commit='b'*40 }
            'compiler' { $r.compiler='other' }
            'target' { $r.target='other' }
            'complete' { $r.complete=$false }
            'foreignRaw' { $r.steps[0].files[0]='other/wave/a.profraw' }
            'otherBook' { $r.steps[-1].input='b'*64 }
            'missing' { $r.steps=$r.steps[0..1] }
            'duplicate' { $r.steps[0].measured[1]=$r.steps[0].measured[0] }
            'digest' { $r.sha256='b'*64 }
            'missingCase' {
                foreach ($key in 'selected','measured') {
                    $r.steps[0].$key=@($r.steps[0].$key | Where-Object { $_ -cne 'autofit_measure_100k' })
                }
            }
            'replacedCase' {
                foreach ($key in 'selected','measured') { $r.steps[0].$key[0]='unknown_benchmark' }
            }
        }
        [IO.File]::WriteAllText("$path.json",($r | ConvertTo-Json -Depth 9))
        $reason=switch ($fault) {
            'missingCase' { 'Incomplete core workload' }
            'replacedCase' { 'Invalid benchmark selection' }
        }
        Expect-Rejection { Resolve-CellanPgoProfile $tree $commitId $path } $reason
        if (Resolve-CellanPgoProfile $tree $commitId '' -WarningAction SilentlyContinue) { throw "Selected $fault" }
    }
    [IO.File]::WriteAllText("$path.json",$text)
    [IO.File]::AppendAllText($path,'x')
    $fault='changedProfile'
    Expect-Rejection { Resolve-CellanPgoProfile $tree $commitId $path }
    Write-Host "Training worktree and receipt checks passed"
} finally {
    foreach ($name in $prior.Keys) { [Environment]::SetEnvironmentVariable($name,$prior[$name],'Process') }
}
