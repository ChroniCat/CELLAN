#requires -Version 5.1
# Run from a trusted, clean Windows checkout. No credential is passed to builds.
[CmdletBinding()]
param(
    [switch]$Publish,
    # On the main release machine: explain loudly when the scorecard environment differs from the references.
    [switch]$RequireSameEnvironment
)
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
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script -Mode Metrics -CompareJson docs/architecture-baseline-structural.json -FailOnRegression -OutJson $metrics
        if ($LASTEXITCODE) { throw 'Metrics failed' }
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script -Mode Gate -DiffBase $base -OutJson $gate
        if ($LASTEXITCODE) { throw 'Gate failed' }
        Assert-CellanMetricsReport $metrics $sha
        $g = Assert-CellanGateReport $gate $sha $base
        $changes = @(git -c core.quotepath=false diff --no-renames --name-only $base $sha --)
        if ($LASTEXITCODE) { throw 'Cannot classify the candidate' }
        $perfVerdict = 'not applicable'
        $perfReport = ''
        if (Test-CellanPerformanceImpact $changes) {
            Assert-Candidate
            $perfVerdict = Invoke-CellanPerformanceAdmission $sha (Join-Path $out 'performance') -RequireSameEnvironment:$RequireSameEnvironment
            $perfReport = Join-Path $out 'performance\report.json'
        }
        Assert-Candidate
        # publish.ps1 reuses this Gate and scorecard when it releases exactly this commit on this machine.
        try {
            $recorded = Save-CellanAdmissionRecord -Store (Get-CellanAdmissionStore $PWD.Path) -Commit $sha -DiffBase $base `
                -GatePath $gate -PerformanceReport $perfReport -Environment (Get-CellanAdmissionEnvironment) -Source 'verify-main'
            Write-Host "[admission] Recorded $recorded"
        } catch {
            Write-Warning "[admission] Could not record the passed admission: $($_.Exception.Message)"
        }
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
