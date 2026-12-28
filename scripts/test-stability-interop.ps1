#requires -Version 5.1
# Historical Gen6 / Gen7 replay. Each exported revision has a private Cargo target.
[CmdletBinding()]
param(
    [string]$Previous = 'b9bc1a67baebda4e0b25eb8422269c4e34140e51',
    [string]$Current = '018f86afbf3d29b577ec0f9785d8e153ff6ee980',
    [string]$BuildRoot
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (!$BuildRoot) {
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
    $BuildRoot = Join-Path $target 'stability-interop'
}
$BuildRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($BuildRoot)
$run = Join-Path $BuildRoot ('run-' + [guid]::NewGuid().ToString('N'))
$scratch = Join-Path $run 'work'
$testName = 'net::stability_interop::exchange'
$cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
if (!(Test-Path -LiteralPath $cargo)) { $cargo = 'cargo.exe' }

function Resolve-InteropPeer([int]$Generation, [string]$Revision) {
    $sha = git -C $repo rev-parse --verify --end-of-options "$Revision^{commit}"
    if ($LASTEXITCODE -or $sha -notmatch '^[0-9a-f]{40}$') { throw "Cannot resolve $Revision locally" }
    $definition = @(& git -C $repo show "$($sha):crates/core/src/sync.rs")
    if ($LASTEXITCODE -or $definition -cnotcontains "pub const PROTOCOL_GEN_CURRENT: u16 = $Generation;" -or
        $definition -cnotcontains "pub const PROTOCOL_GEN_MIN_SUPPORTED: u16 = $($Generation - 1);") {
        throw "Expected historical Gen$Generation at $sha. Use the documented revisions."
    }
    return $sha
}

function Build-InteropPeer([int]$Generation, [string]$Revision) {
    $sha = $Revision
    $source = Join-Path $scratch "src$Generation"
    $archive = Join-Path $scratch "src$Generation.tar"
    $env:CARGO_TARGET_DIR = Join-Path $run "gen$Generation"
    [void][IO.Directory]::CreateDirectory($source)
    Write-Host "Building Gen$Generation at $sha in $env:CARGO_TARGET_DIR"
    Add-Content -LiteralPath (Join-Path $run 'revisions.txt') -Value "Gen$Generation $sha" -Encoding UTF8
    git -C $repo archive --format=tar --output=$archive $sha
    if ($LASTEXITCODE) { throw "Could not archive $sha" }
    tar.exe -xf $archive -C $source
    if ($LASTEXITCODE) { throw "Could not extract $sha" }
    Remove-Item -LiteralPath $archive
    $src = Join-Path $source 'crates\app\src'
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'stability-interop.rs') -Destination $src
    $module = '#[cfg(test)] mod stability_interop { include!("stability-interop.rs"); }'
    [IO.File]::AppendAllText((Join-Path $src 'net.rs'), [Environment]::NewLine + $module + [Environment]::NewLine)
    Push-Location -LiteralPath $source
    try {
        $binaries = @(& $cargo test --locked --offline -j 3 --no-run --message-format=json-render-diagnostics -p app --no-default-features --features glow --bin app |
            ForEach-Object {
                if ($_.Contains('"reason":"compiler-artifact"') -and $_.Contains('"executable":"')) {
                    $artifact = $_ | ConvertFrom-Json
                    if ($artifact.target.name -eq 'app' -and $artifact.profile.test) { $artifact.executable }
                }
            })
        if ($LASTEXITCODE -or $binaries.Count -ne 1 -or !(Test-Path -LiteralPath $binaries[0] -PathType Leaf)) {
            throw "Gen$Generation did not produce exactly one app test binary"
        }
        return $binaries[0]
    } finally {
        Pop-Location
    }
}

function Start-InteropPeer([int]$Generation, [string]$Role, [string]$Directory) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $executables[$Generation]
    $info.WorkingDirectory = $Directory
    $info.Arguments = "--exact $testName --nocapture --test-threads=1"
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.EnvironmentVariables['CELLAN_INTEROP_DIR'] = $Directory
    $info.EnvironmentVariables['CELLAN_INTEROP_ROLE'] = $Role
    $info.EnvironmentVariables['CELLAN_INTEROP_GEN'] = "$Generation"
    $info.EnvironmentVariables['CARGO_TARGET_DIR'] = Join-Path $Directory $Role
    $process = [Diagnostics.Process]::Start($info)
    [pscustomobject]@{
        Role = $Role
        Generation = $Generation
        Process = $process
        Stdout = $process.StandardOutput.ReadToEndAsync()
        Stderr = $process.StandardError.ReadToEndAsync()
    }
}

function Invoke-InteropPair([int]$HostGen, [int]$GuestGen) {
    $label = "host$HostGen-guest$GuestGen"
    $dir = Join-Path $scratch $label
    [void][IO.Directory]::CreateDirectory($dir)
    $peers = @()
    try {
        $peers += Start-InteropPeer $HostGen 'host' $dir
        $peers += Start-InteropPeer $GuestGen 'guest' $dir
        $deadline = [DateTime]::UtcNow.AddSeconds(105)
        while (!$peers[0].Process.HasExited -or !$peers[1].Process.HasExited) {
            foreach ($peer in $peers) {
                if ($peer.Process.HasExited -and $peer.Process.ExitCode -ne 0) {
                    throw "$label failed on $($peer.Role)"
                }
            }
            if ([DateTime]::UtcNow -gt $deadline) { throw "$label timed out" }
            Start-Sleep -Milliseconds 100
        }
        foreach ($peer in $peers) {
            $other = if ($peer.Role -eq 'host') { $GuestGen } else { $HostGen }
            $expected = "INTEROP_OK role=$($peer.Role) local=$($peer.Generation) peer=$other A1=11 B1=42 C1=84 D1=2 D2=9"
            if ($peer.Process.ExitCode -ne 0 -or !$peer.Stdout.Result.Contains($expected) -or
                !$peer.Stdout.Result.Contains('test result: ok. 1 passed; 0 failed; 0 ignored;')) {
                throw "$label missing successful handshake or edit assertions for $($peer.Role)"
            }
        }
    } finally {
        foreach ($peer in $peers) {
            $process = $peer.Process
            try {
                if (!$process.HasExited) {
                    try { $process.Kill() } catch [InvalidOperationException] {}
                    $process.WaitForExit()
                }
                $log = $peer.Stdout.Result + $peer.Stderr.Result
                [IO.File]::WriteAllText((Join-Path $run "$label-$($peer.Role).log"), $log)
                Write-Host $log
            } finally {
                $process.Dispose()
            }
        }
    }
}

$prior = @{}
$executables = @{}
[void][IO.Directory]::CreateDirectory($scratch)
Write-Host "Interop results in $run"
try {
    $isolated = @{
        TEMP = (Join-Path $scratch 'tmp')
        TMP = (Join-Path $scratch 'tmp')
        LOCALAPPDATA = (Join-Path $scratch 'profile')
        CARGO_TARGET_DIR = $BuildRoot
        GIT_CEILING_DIRECTORIES = $scratch
    }
    foreach ($name in $isolated.Keys) {
        $prior[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [void][IO.Directory]::CreateDirectory($isolated[$name])
        [Environment]::SetEnvironmentVariable($name, $isolated[$name], 'Process')
    }
    # Resolve both sides before building either one. Never relabel HEAD on mismatch.
    $Previous = Resolve-InteropPeer 6 $Previous
    $Current = Resolve-InteropPeer 7 $Current
    $executables[6] = Build-InteropPeer 6 $Previous
    $executables[7] = Build-InteropPeer 7 $Current
    Invoke-InteropPair 6 7
    Invoke-InteropPair 7 6
    Write-Host 'Both Gen6/Gen7 loopback directions passed.'
} finally {
    foreach ($name in $prior.Keys) {
        [Environment]::SetEnvironmentVariable($name, $prior[$name], 'Process')
    }
    # Keep the two build directories and the four logs, remove only the exports.
    $path = (Resolve-Path -LiteralPath $scratch).ProviderPath
    if ($path -ne $scratch -or (Split-Path -Parent $path) -ne $run -or
        (Split-Path -Leaf $run) -notmatch '^run-[0-9a-f]{32}$') { throw "Unexpected cleanup path $path" }
    Remove-Item -LiteralPath $path -Recurse -Force
}
