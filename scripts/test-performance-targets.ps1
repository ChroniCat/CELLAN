#requires -Version 5.1
# Isolated orchestration test. Replays actual PS control flow with no external calls.
param([ValidateSet('all','1596','1600')][string]$Issue='all')
$ErrorActionPreference='Stop'
$production=Split-Path -Parent $PSScriptRoot
$work=Join-Path $production ('target/test-tmp/ab-' + [Guid]::NewGuid().ToString('N'))
$checkout=Join-Path $work 'candidate'
$fakeScripts=Join-Path $checkout 'scripts'
$foreign=Join-Path $work 'caller'
foreach ($dir in @($fakeScripts,$foreign)) { [void][IO.Directory]::CreateDirectory($dir) }
. (Join-Path $production 'scripts/performance-report.ps1')
. (Join-Path $production 'scripts/extended-performance-results.ps1')
$bad=[Collections.Generic.List[string]]::new()
$seen=[Collections.Generic.List[object]]::new()
$baseId='a'*40
$headId='b'*40
$failAt=0
function Assert-TestPath([string]$path) {
    if (![IO.Path]::GetFullPath($path).StartsWith($work+'\',[StringComparison]::OrdinalIgnoreCase)) {
        throw 'Unexpected path outside synthetic caller/checkouts'
    }
}
function Ensure-CellanCargoPath {}
function Get-CellanPerformanceRoot([string]$Repo) { return $checkout }
function Get-CellanCandidateState([string]$Repo) {
    Assert-TestPath $Repo
    $commit=[IO.File]::ReadAllText((Join-Path $Repo 'scripts/test-performance.ps1'))
    # Dirty before the first measurement, while measuring Base or during HEAD.
    $dirty=$commit -ceq $headId -and $failAt -eq (12 + $seen.Count)
    [pscustomobject]@{commit=$commit; git_dirty=$dirty}
}
function Invoke-TestGit {
    $global:LASTEXITCODE=0
    if ($args[2] -eq 'rev-parse') {
        if ($args[-1] -like 'origin/main*') { return $baseId }
        return $headId
    }
    if ($args[2] -ne 'worktree') { throw 'Unexpected simulated git invocation' }
    if ($args[3] -eq 'remove') { return } # Never call git or remove any files.
    if ($args[3] -ne 'add') { throw 'Unexpected checkout phase' }
    $at=$args[5]
    Assert-TestPath $at
    [void][IO.Directory]::CreateDirectory((Join-Path $at 'scripts'))
    [IO.File]::WriteAllText((Join-Path $at 'scripts/test-performance.ps1'),[string]$args[6])
}
function Invoke-TestChild {
    $entry=$args[[array]::IndexOf($args,'-File')+1]
    $output=$args[[array]::IndexOf($args,'-OutDirectory')+1]
    Assert-TestPath $entry
    Assert-TestPath $output
    $where=Split-Path -Parent (Split-Path -Parent $entry)
    $resolved=Resolve-CellanVerifyTargetDir $where -WarningAction SilentlyContinue
    $seen.Add([pscustomobject]@{root=$where;target=$resolved;commit=[IO.File]::ReadAllText($entry);cwd=(Get-Location).Path})
    $global:LASTEXITCODE=0
    if ($seen.Count -eq $failAt) { $global:LASTEXITCODE=5; return }
    [void][IO.Directory]::CreateDirectory($output)
    if ($args -contains '-ExpectedCommit') { throw 'A/B must permit custom references' }
    $result=@{
        schema_version=1; commit=[IO.File]::ReadAllText($entry); dirty=$false
        verdict=if ($preset) { 'GO' } else { 'GO_WITH_WARNINGS' }
        needs_confirmation=$false
        environment=@{id=('c'*64)}; metrics=$caseMetrics; runs=@(@{metrics=$caseMetrics})
    }
    if ($seen.Count -eq 1 -and $failAt -eq 3) { $result.commit=$headId }
    if ($seen.Count -eq 1 -and $failAt -eq 7) { $result.dirty=$true }
    if ($seen.Count -eq 2) {
        foreach ($flag in '-FixedBaseline','-StableBaseline') {
            $index=[array]::IndexOf($args,$flag)
            if ($index -lt 0 -or $args[$index+1] -ne (Join-Path (Split-Path -Parent $output) 'base/report.json')) {
                throw "wrong reference $flag"
            }
        }
        $result.comparisons=@{
            fixed=@{commit=$baseId;compared=$caseMetrics.Count}
            stable=@{commit=$baseId;compared=$caseMetrics.Count}
        }
        if ($failAt -eq 4) { $result.commit=$baseId }
        if ($failAt -eq 5) { $result.comparisons.stable.commit=$headId }
        if ($failAt -eq 6) { $result.comparisons.fixed.commit=$headId }
        if ($failAt -eq 8) { $result.dirty=$true }
        if ($failAt -eq 9) { $result.environment.id='d'*64 }
        if ($failAt -eq 10) { $result.comparisons.fixed.compared=0 }
        if ($failAt -eq 11) { $result.comparisons.stable.compared=0 }
        if ($failAt -eq 15) { $result.comparisons.stable.compared='1' }
        if ($failAt -eq 16) { $result.needs_confirmation=$true }
    }
    [IO.File]::WriteAllText((Join-Path $output 'report.json'),($result | ConvertTo-Json -Depth 5))
}
function Invoke-TestCargo {
    $global:LASTEXITCODE=0
    $flags=@($args)
    $phase=if ($flags -contains '--list') { if ($flags -contains '--ignored') {'optional'} else {'list'} } else {'run'}
    $kind=if ($flags -contains 'app') {'app'} else {'core'}
    $seen.Add([pscustomobject]@{flags=$flags;kind=$kind;phase=$phase;target=$env:CARGO_TARGET_DIR;cwd=(Get-Location).Path})
    $names=@((Get-CellanExtendedPerformanceCases).$kind | ForEach-Object {$_.test})
    if ($phase -ne 'run') { foreach ($n in $names) { Write-Output ($n+': test') } }
    else { Write-Output 'synthetic run' }
}
function ConvertFrom-ExtendedPerformanceLog($Lines, $Group) {
    if ($Lines.Count -ne 1 -or $Lines[0] -ne 'synthetic run') {throw 'Unexpected harness output'}
    return [pscustomobject]@{case_count=@((Get-CellanExtendedPerformanceCases).$Group).Count}
}
function Read-IsolatedBody([string]$File) {
    $src=[IO.File]::ReadAllText((Join-Path $production ('scripts/'+$File)))
    $src=[regex]::Replace($src,'(?m)^\.\s+\(Join-Path \$PSScriptRoot [^\r\n]+\)\s*$','')
    $src=$src.Replace('$PSScriptRoot','$fakeScripts').Replace('& powershell.exe','& Invoke-TestChild')
    $src=$src.Replace('& cargo.exe','& Invoke-TestCargo').Replace('& git ','& Invoke-TestGit ')
    $src=$src.Replace('exit $headExit','return $headExit').Replace('exit 0','return 0')
    if ($src -match '(?i)&\s*(?:git|cargo|powershell)\b|Start-Process|Invoke-Expression|\bexit\s') {
        throw "Review changed external command boundaries in $File"
    }
    return [scriptblock]::Create($src)
}
$register=Read-IsolatedBody 'registered-tests.ps1'
. $register
$ab=Read-IsolatedBody 'test-performance-ab.ps1'
$extended=Read-IsolatedBody 'test-extended-performance.ps1'
$before=$env:CARGO_TARGET_DIR
$cwd=[Environment]::CurrentDirectory
[IO.File]::WriteAllText((Join-Path $fakeScripts 'test-performance.ps1'),$headId)
Push-Location -LiteralPath $foreign
try {
    [Environment]::CurrentDirectory=$work
    if ($Issue -in 'all','1596') {
        $caseMetrics=@{}
        foreach ($name in Get-CellanRequiredMetricNames) { $caseMetrics[$name]=2 }
        foreach ($preset in @($null,'nearby-target',(Join-Path $checkout 'target'))) {
            # Exercise report and source drift once, independent of target selection.
            $cases=0..6
            if (!$preset) { $cases+=7..16 }
            foreach ($failAt in $cases) {
                $seen.Clear()
                $env:CARGO_TARGET_DIR=$preset
                $start=$env:CARGO_TARGET_DIR
                $failed=$false
                $output=Join-Path $work ([Guid]::NewGuid().ToString('N'))
                try { $rc=& $ab -OutDirectory $output; $failed=([int]$rc -ne 0) } catch {
                    Write-Host "#1596 fail=$failAt $($_.Exception.Message)"
                    $failed=$true
                }
                $runs=if ($failAt -eq 12) {0} elseif ($failAt -in 1,3,7,13) {1} else {2}
                $ok=($failed -eq ($failAt -gt 0)) -and ($seen.Count -eq $runs)
                $ok=$ok -and ($env:CARGO_TARGET_DIR -ceq $start)
                for ($i=0; $i -lt $seen.Count; $i++) {
                    $row=$seen[$i]
                    $ok=$ok -and ($row.commit -ceq @($baseId,$headId)[$i])
                    $ok=$ok -and ($row.target -eq (Get-CellanWorktreeTargetDir $row.root))
                    Write-Host "#1596 preset=$preset fail=$failAt cwd=$($row.cwd) commit=$($row.commit) scriptRoot=$($row.root) target=$($row.target)"
                }
                if (!$ok) { $bad.Add("#1596 preset=$preset fail=$failAt") }
            }
        }
    }
    if ($Issue -in 'all','1600') {
        foreach ($preset in @($null,'relative-output')) {
            foreach ($only in 'both','core','app') {
                $seen.Clear()
                $env:CARGO_TARGET_DIR=$preset
                $start=$env:CARGO_TARGET_DIR
                & $extended -SkipApp:($only -eq 'core') -SkipCore:($only -eq 'app')
                $wanted=if ($only -eq 'both') { @('core','app') } else { @($only) }
                $ok=($seen.Count -eq 3*@($wanted).Count) -and $env:CARGO_TARGET_DIR -ceq $start
                foreach ($kind in $wanted) {
                    $rows=@($seen | Where-Object {$_.kind -ceq $kind})
                    $ok=$ok -and ($rows.Count -eq 3) -and (($rows.phase -join ',') -eq 'list,optional,run')
                    $names=@((Get-CellanExtendedPerformanceCases).$kind | ForEach-Object {$_.test})
                    foreach ($row in $rows) {
                        $i=[array]::IndexOf($row.flags,'--manifest-path')
                        $ok=$ok -and ($i -ge 0) -and ($row.flags[$i+1] -eq (Join-Path $checkout 'Cargo.toml'))
                        foreach ($flag in (@('--offline','--locked','--exact') + $names)) {
                            $ok=$ok -and ($flag -cin $row.flags)
                        }
                        $wantedTarget=if ($preset) { Join-Path $work $preset } else { Join-Path $checkout 'target' }
                        $ok=$ok -and ($row.target -eq $wantedTarget)
                        Write-Host "#1600 kind=$kind phase=$($row.phase) manifest=$($row.flags[$i+1]) target=$($row.target) cwd=$($row.cwd)"
                    }
                }
                if (!$ok) { $bad.Add("#1600 preset=$preset only=$only") }
            }
        }
    }
} finally {
    $env:CARGO_TARGET_DIR=$before
    [Environment]::CurrentDirectory=$cwd
    Pop-Location
}
if ($bad.Count) { throw ($bad -join ' | ') }
Write-Host "Performance worktree targets and comparison reports passed"
