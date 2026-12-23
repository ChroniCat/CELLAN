#requires -Version 5.1
# Chooses the intranet address of the update service, and replaces and starts the service.
# Dot-sourcing only defines functions.

function Test-CellanPrivateIPv4([string]$Address) {
    return $Address -match '^(10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)'
}

# The address is compiled into CELLAN.exe, so a wrong one cuts colleagues off from later updates. A VPN
# usually owns the best default route and the real LAN can sit on a virtual switch, so neither the route
# metric nor the adapter type tells them apart. Keep the address of the previous release while this
# machine still has it. Otherwise accept only an unambiguous private address with a default route.
function Select-CellanLanAddress([object[]]$Addresses, [object[]]$Routes, [string]$PreviousUrl) {
    $private = @($Addresses | Where-Object { "$($_.AddressState)" -eq 'Preferred' -and (Test-CellanPrivateIPv4 $_.IPAddress) })
    $previous = if ($PreviousUrl -match '^http://([0-9.]+)(:|/|$)') { $Matches[1] } else { '' }
    if ($previous -and @($private | Where-Object { $_.IPAddress -eq $previous }).Count) { return $previous }

    $routed = @($Routes | ForEach-Object { $_.InterfaceIndex })
    $candidates = @($private | Where-Object { $routed -contains $_.InterfaceIndex })
    if ($candidates.Count -ne 1) {
        $found = if ($candidates.Count) { ($candidates | ForEach-Object { "$($_.IPAddress) ($($_.InterfaceAlias))" }) -join ', ' } else { 'none' }
        throw "Cannot tell which intranet address colleagues use. Candidates: $found. Pass -UpdateUrl http://<ip>:<port>"
    }
    if ($previous) {
        Write-Warning "[publish] The previous release used $previous, which this machine no longer has. Colleagues must be able to reach $($candidates[0].IPAddress)."
    }
    return $candidates[0].IPAddress
}

function Get-CellanLanAddress([string]$PreviousVersionFile) {
    $previousUrl = ''
    if (Test-Path -LiteralPath $PreviousVersionFile -PathType Leaf) {
        $text = [IO.File]::ReadAllText($PreviousVersionFile, [Text.Encoding]::UTF8)
        if ($text -match '(?m)^UpdateURL:[ \t]*(\S+)') { $previousUrl = $Matches[1] }
    }
    $addresses = @(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue)
    $routes = @(Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue)
    return Select-CellanLanAddress $addresses $routes $previousUrl
}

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
