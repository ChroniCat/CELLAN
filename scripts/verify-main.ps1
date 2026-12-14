#requires -Version 5.1
# Run from a trusted, clean Windows checkout. No credential is passed to builds.
[CmdletBinding()]
param([switch]$Publish)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Git-Line([string[]]$Argv) {
    $value = @(git @Argv)
    if ($LASTEXITCODE -or $value.Count -ne 1) { throw "git $Argv failed" }
    return $value[0]
}

function Assert-Candidate {
    $dirty = git status --porcelain=v1 --untracked-files=all
    if ($LASTEXITCODE -or $dirty) { throw 'A clean, committed worktree is required' }
    if ((Git-Line @('rev-parse', 'HEAD')) -ne $sha) { throw 'HEAD changed' }
    $tip = Git-Line @('ls-remote', '--exit-code', 'origin', 'refs/heads/main')
    if (($tip -split '\s+')[0] -ne $base) { throw 'main moved. Fetch and integrate the new tip first.' }
}

function Set-GateStatus([string]$State, [string]$Description) {
    if (!$Publish) { return }
    if ((Git-Line @('remote','get-url','origin')) -notmatch '^(https://github\.com/|git@github\.com:)ChroniCat/CELLAN(\.git)?$') {
        throw 'Publishing is restricted to ChroniCat/CELLAN'
    }
    # Windows PowerShell can prepend a BOM to native stdin. Git then misses "protocol".
    $previousEncoding = [Console]::InputEncoding
    try {
        $OutputEncoding = [System.Text.UTF8Encoding]::new($false)
        [Console]::InputEncoding = $OutputEncoding
        $credential = @('protocol=https','host=github.com','path=ChroniCat/CELLAN.git','') | git credential fill
    } finally {
        [Console]::InputEncoding = $previousEncoding
    }
    $token = ($credential | Where-Object { $_ -like 'password=*' }) -replace '^password=', ''
    if ($LASTEXITCODE -or !$token) { throw 'GitHub credential unavailable' }
    $body = @{ state=$State; context='CELLAN / Windows Gate'; description=$Description } | ConvertTo-Json -Compress
    $status = Invoke-RestMethod -Method Post -Uri "https://api.github.com/repos/ChroniCat/CELLAN/statuses/$sha" `
        -Headers @{ Authorization="Bearer $token"; Accept='application/vnd.github+json' } -ContentType 'application/json' -Body $body
    if ($status.state -ne $State) { throw 'GitHub did not confirm the requested status' }
    Write-Host "$($status.context) $State $sha"
}

Push-Location (Split-Path -Parent $PSScriptRoot)
$prevCargoTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
try {
    . (Join-Path $PSScriptRoot 'performance-report.ps1')
    Ensure-CellanCargoPath
    $sha = Git-Line @('rev-parse','HEAD')
    $base = Git-Line @('rev-parse','--verify','refs/remotes/origin/main^{commit}')
    Assert-Candidate
    git merge-base --is-ancestor $base $sha
    if ($LASTEXITCODE -or $sha -eq $base) { throw 'Expected an unmerged candidate containing current origin/main' }
    git diff --check $base $sha
    if ($LASTEXITCODE) { throw 'Whitespace check failed' }
    $verifyTarget = Resolve-CellanVerifyTargetDir $PWD
    [void][IO.Directory]::CreateDirectory($verifyTarget)
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $verifyTarget, 'Process')
    Write-Host "[cache] Verify target : $verifyTarget"
    $out = Join-Path $PWD ("target/verify-main-" + [guid]::NewGuid().ToString('N'))
    $metrics = Join-Path $out 'metrics.json'
    $gate = Join-Path $out 'gate.json'
    $script = Join-Path $PSScriptRoot 'arch-baseline.ps1'
    Set-GateStatus pending "Running Windows Metrics and Gate against $base"
    try {
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script -Mode Metrics -CompareJson docs/architecture-baseline-m0.json -FailOnRegression -OutJson $metrics
        if ($LASTEXITCODE) { throw 'Metrics failed' }
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script -Mode Gate -DiffBase $base -OutJson $gate
        if ($LASTEXITCODE) { throw 'Gate failed' }
        $report = Get-Content -LiteralPath $gate -Raw -Encoding UTF8 | ConvertFrom-Json
        $snapshot = Get-Content -LiteralPath $metrics -Raw -Encoding UTF8 | ConvertFrom-Json
        $g = $report.gate
        if ($snapshot.commit -ne $sha -or $report.commit -ne $sha -or $report.diff_base -ne $base -or
            !$g.strict_ratchet -or $g.total_suites_passed -lt 30 -or $g.total_ignored -gt 4) {
            throw 'Invalid or incomplete admission report'
        }
        $required = @{ 'app::arch_guard_tests'=27; 'app::m6_'=21; 'scripts/test-data-integrity.ps1'=207 }
        foreach ($key in $required.Keys) {
            $s = @($g.suites | Where-Object suite -eq $key)
            if ($s.Count -ne 1 -or $s[0].status -ne 'PASS' -or $s[0].passed -lt $required[$key] -or $s[0].failed -ne 0 -or $s[0].ignored -ne 0) {
                throw "Missing or incomplete suite $key"
            }
        }
        $changes = @(git -c core.quotepath=false diff --no-renames --name-only $base $sha --)
        if ($LASTEXITCODE) { throw 'Cannot classify the candidate' }
        $perfVerdict = 'not applicable'
        if (Test-CellanPerformanceImpact $changes) {
            Assert-Candidate
            $perfVerdict = Invoke-CellanPerformanceAdmission $sha (Join-Path $out 'performance')
        }
        Assert-Candidate
    } catch {
        Set-GateStatus failure "Windows admission failed against $base"
        throw
    }
    $message = "Windows MSVC, Metrics, $($g.total_suites_passed) suites, $($g.total_passed) checks, perf $perfVerdict against $base"
    Set-GateStatus success $message
    Write-Host "$sha $message"
} finally {
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $prevCargoTargetDir, 'Process')
    Pop-Location
}
