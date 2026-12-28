#requires -Version 5.1
# F64: Same-host Base vs HEAD A/B performance comparison for foreign hosts / CI runners
# where docs/performance-fixed.json has a different environment.id (ENVIRONMENT only).
[CmdletBinding()]
param(
    [string]$BaseRef = 'origin/main',
    [string]$HeadRef = 'HEAD',
    [string]$OutDirectory = '',
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

. (Join-Path $PSScriptRoot 'performance-report.ps1')
Ensure-CellanCargoPath

$repo = Split-Path -Parent $PSScriptRoot
$mainRoot = Get-CellanPerformanceRoot $repo

$baseSha = (& git -C $repo rev-parse --verify --end-of-options "$BaseRef^{commit}") | Select-Object -First 1
if ($LASTEXITCODE -or $baseSha -cnotmatch '^[0-9a-f]{40}$') {
    throw "Cannot resolve BaseRef '$BaseRef' to a Git commit"
}
$headSha = (& git -C $repo rev-parse --verify --end-of-options "$HeadRef^{commit}") | Select-Object -First 1
if ($LASTEXITCODE -or $headSha -cnotmatch '^[0-9a-f]{40}$') {
    throw "Cannot resolve HeadRef '$HeadRef' to a Git commit"
}
if ($baseSha -ceq $headSha) {
    throw "BaseRef ($BaseRef -> $baseSha) and HeadRef ($HeadRef -> $headSha) resolve to the same commit"
}

if ([string]::IsNullOrWhiteSpace($OutDirectory)) {
    $OutDirectory = Join-Path $repo ('target\performance-ab\' + $baseSha.Substring(0, 8) + '..' + $headSha.Substring(0, 8) + '\' + [guid]::NewGuid().ToString('N'))
}
$out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDirectory)
if (Test-Path -LiteralPath $out) {
    throw "Use a fresh A/B output directory: $out"
}
[void][IO.Directory]::CreateDirectory($out)

$baseOut = Join-Path $out 'base'
$headOut = Join-Path $out 'head'
$runId = [guid]::NewGuid().ToString('N').Substring(0, 10)
$baseWorktree = Join-Path $mainRoot (".worktrees\perf-ab-$runId-base")
$currentHead = (& git -C $repo rev-parse --verify HEAD) | Select-Object -First 1
$needHeadWorktree = ($HeadRef -cne 'HEAD') -or ($headSha -cne $currentHead)
$headWorktree = if ($needHeadWorktree) { Join-Path $mainRoot (".worktrees\perf-ab-$runId-head") } else { $repo }

$plan = [ordered]@{
    schema_version = 1
    mode = 'same_host_ab'
    base_ref = $BaseRef
    base_commit = $baseSha
    head_ref = $HeadRef
    head_commit = $headSha
    base_out = $baseOut
    head_out = $headOut
    base_worktree = $baseWorktree
    head_worktree = $headWorktree
    dry_run = [bool]$DryRun
}
$utf8 = [Text.UTF8Encoding]::new($false)
[IO.File]::WriteAllText((Join-Path $out 'plan.json'), ($plan | ConvertTo-Json -Depth 5) + "`n", $utf8)

if ($DryRun) {
    Write-Host "[perf-ab] DryRun plan written to $out\plan.json ($baseSha -> $headSha)"
    exit 0
}

$previousTarget = $env:CARGO_TARGET_DIR
$createdWorktrees = @()
try {
    Write-Host "[perf-ab] Checking out base $baseSha in $baseWorktree..." -ForegroundColor Cyan
    & git -C $mainRoot worktree add --detach $baseWorktree $baseSha | Out-Host
    if ($LASTEXITCODE) { throw "Failed to create base worktree at $baseWorktree" }
    $createdWorktrees += $baseWorktree

    if ($needHeadWorktree) {
        Write-Host "[perf-ab] Checking out head $headSha in $headWorktree..." -ForegroundColor Cyan
        & git -C $mainRoot worktree add --detach $headWorktree $headSha | Out-Host
        if ($LASTEXITCODE) { throw "Failed to create head worktree at $headWorktree" }
        $createdWorktrees += $headWorktree
    }

    $baseRunner = Join-Path $baseWorktree 'scripts\test-performance.ps1'
    if (!(Test-Path -LiteralPath $baseRunner -PathType Leaf)) {
        throw "Base commit $baseSha does not contain scripts/test-performance.ps1"
    }
    # A/B supplies its own references, so the runner's -ExpectedCommit mode is
    # unavailable. Check both source trees before spending time on either one.
    Assert-CellanCandidate $baseWorktree $baseSha 'before measuring Base'
    Assert-CellanCandidate $headWorktree $headSha 'before measuring Base'
    Write-Host "[perf-ab] Phase 1/2: Measuring Base ($baseSha) on this host..." -ForegroundColor Cyan
    $env:CARGO_TARGET_DIR = Get-CellanWorktreeTargetDir $baseWorktree
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $baseRunner -OutDirectory $baseOut | Out-Host
    if ($LASTEXITCODE) { throw "Base performance measurement failed ($LASTEXITCODE)" }

    $baseReport = Join-Path $baseOut 'report.json'
    if (!(Test-Path -LiteralPath $baseReport -PathType Leaf)) {
        throw "Missing base performance report: $baseReport"
    }

    Assert-CellanCandidate $baseWorktree $baseSha 'after measuring Base'
    $baseResult = Assert-CellanPerformanceAdmissionReport $baseSha $baseReport
    Assert-CellanCandidate $headWorktree $headSha 'before measuring HEAD'
    $headRunner = Join-Path $headWorktree 'scripts\test-performance.ps1'
    Write-Host "[perf-ab] Phase 2/2: Measuring HEAD ($headSha) against Base ($baseSha) on the same host..." -ForegroundColor Cyan
    $env:CARGO_TARGET_DIR = Get-CellanWorktreeTargetDir $headWorktree
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $headRunner `
        -OutDirectory $headOut -FixedBaseline $baseReport -StableBaseline $baseReport | Out-Host
    $headExit = $LASTEXITCODE
    if ($headExit) { exit $headExit }
    Assert-CellanCandidate $headWorktree $headSha 'after measuring HEAD'
    $headResult = Assert-CellanPerformanceAdmissionReport $headSha (Join-Path $headOut 'report.json')
    if ($headResult.environment.id -cne $baseResult.environment.id) {
        throw 'Base and HEAD performance environments differ'
    }
    foreach ($kind in 'fixed','stable') {
        $comparison = $headResult.comparisons.$kind
        if ($comparison.commit -cne $baseSha -or
            ($comparison.compared -isnot [int] -and $comparison.compared -isnot [long]) -or
            $comparison.compared -le 0) {
            throw "Missing comparable HEAD measurements against Base ($kind)"
        }
    }
    Write-Host "[perf-ab] Complete. Same-host A/B report: $headOut\report.md" -ForegroundColor Green
    exit $headExit
} finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    foreach ($wt in $createdWorktrees) {
        if (Test-Path -LiteralPath $wt) {
            & git -C $mainRoot worktree remove --force $wt 2>&1 | Out-Host
        }
    }
}
