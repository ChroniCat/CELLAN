#requires -Version 5.1
# Replaces and starts the silent intranet update service. Dot-sourcing only defines functions.

function Get-CellanUpdateHealth([int]$Port) {
    try {
        return [string](Invoke-WebRequest -Uri "http://127.0.0.1:${Port}/healthz" -UseBasicParsing -TimeoutSec 2 -ErrorAction Stop).Content
    } catch {
        return ''
    }
}

# Windows can keep the program file of a process locked for a moment after the process has ended.
function Move-CellanFileWithRetry([string]$Source, [string]$Destination, [double]$TimeoutSeconds) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        try {
            [IO.File]::Delete($Destination)
            [IO.File]::Move($Source, $Destination)
            return $true
        } catch [IO.IOException], [UnauthorizedAccessException] {
            if ($watch.Elapsed.TotalSeconds -ge $TimeoutSeconds) { return $false }
            Start-Sleep -Milliseconds 250
        }
    }
}

# A service which already resumes downloads keeps running, because it reads the published files on every
# request. An older one is replaced. When its file stays locked, the old program is started again:
# colleagues must not lose the update service because of a failed replacement.
function Install-CellanUpdateService {
    param(
        [Parameter(Mandatory = $true)][string]$SourceExe,
        [Parameter(Mandatory = $true)][string]$ServerBin,
        [Parameter(Mandatory = $true)][string]$ServeDir,
        [Parameter(Mandatory = $true)][int]$Port,
        [double]$ReplaceTimeoutSeconds = 20,
        [double]$StartTimeoutSeconds = 20
    )
    $ErrorActionPreference = 'Stop'
    $health = Get-CellanUpdateHealth $Port
    if ($health -match 'CELLAN-UPDATE-OK resume') { return }
    $processName = [IO.Path]::GetFileNameWithoutExtension($ServerBin)
    $old = @(Get-Process -Name $processName -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $ServerBin })
    if ($health -match 'CELLAN-UPDATE-OK' -and $old.Count -eq 0) {
        Write-Warning "[serve] Port $Port is served by an older update service that is not $ServerBin; it was left running and cannot resume downloads."
        return
    }

    $staged = "$ServerBin.new"
    try {
        # Copy first, so that the old service answers until the new program is ready.
        Copy-Item -LiteralPath $SourceExe -Destination $staged -Force
        if ($old.Count -gt 0) {
            Write-Host "[serve] Restarting the update service to enable resumable downloads" -ForegroundColor Cyan
            $old | Stop-Process -Force -ErrorAction SilentlyContinue
            $old | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
        }
        if (-not (Move-CellanFileWithRetry $staged $ServerBin $ReplaceTimeoutSeconds)) {
            if (-not (Test-Path -LiteralPath $ServerBin -PathType Leaf)) { throw "Cannot install the update service at $ServerBin" }
            Write-Warning "[serve] $ServerBin is still in use. The previous update service program was started again; the next publish retries the replacement."
        }
        # The working directory of a running process cannot be deleted, so keep it out of the release worktree.
        Start-Process -FilePath $ServerBin -ArgumentList @("--serve-updates=$ServeDir", "--port=$Port") -WorkingDirectory (Split-Path -Parent $ServerBin) -WindowStyle Hidden
    } finally {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ((Get-CellanUpdateHealth $Port) -notmatch 'CELLAN-UPDATE-OK') {
        if ($watch.Elapsed.TotalSeconds -ge $StartTimeoutSeconds) { throw "The update service did not start on port $Port" }
        Start-Sleep -Milliseconds 250
    }
}
