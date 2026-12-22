param(
    [Parameter(Position = 0)]
    [string]$Version = "",
    [Parameter(Position = 1)]
    [string]$Notes = "",
    [string]$NotesFile = "",
    [int]$Port = 48768,
    [string]$UpdateUrl = "",
    [string]$PgoProfdata = "",
    [switch]$NoPgo,
    [switch]$NoServe,
    [switch]$PrepareOnly,
    [switch]$CleanTarget,
    # Rerun the Gate and performance scorecard even when they already passed for this commit.
    [switch]$ForceGate,
    # Owner's explicit request only: skip the strict Gate and the performance scorecard. -SkipReason is
    # required. The light Metrics + Fast checks still run. The package is built, signed and served,
    # marked as not admitted in 版本.txt and the release notes. No performance reference is recorded;
    # the version file keeps an explicit pointer to the stable release that has a scorecard.
    [switch]$SkipAdmission,
    [string]$SkipReason = ""
)

$ErrorActionPreference = "Stop"
$SkipReason = (($SkipReason -replace '[\x00-\x1f\x7f]', ' ').Trim())
if ($SkipAdmission -and [string]::IsNullOrWhiteSpace($SkipReason)) {
    throw "-SkipAdmission requires -SkipReason '<why admission is skipped>'."
}
if (-not $SkipAdmission -and $SkipReason) {
    throw "-SkipReason is only valid together with -SkipAdmission."
}
if ($SkipReason.Length -gt 120) { $SkipReason = $SkipReason.Substring(0, 120) }
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Read-Utf8Text([string]$Path) {
    return [System.IO.File]::ReadAllText($Path, [System.Text.Encoding]::UTF8)
}

function Write-Utf8Text([string]$Path, [string]$Content) {
    if ([System.IO.File]::Exists($Path) -and (Read-Utf8Text $Path) -ceq $Content) { return }
    $dir = Split-Path -Parent $Path
    if ($dir -and -not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    [System.IO.File]::WriteAllText($Path, $Content, $utf8NoBom)
}

function Write-Utf8TextAtomic([string]$Path, [string]$Content) {
    $dir = Split-Path -Parent $Path
    if ($dir -and -not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $tmp = "$Path.tmp.$([Guid]::NewGuid().ToString('N'))"
    try {
        [System.IO.File]::WriteAllText($tmp, $Content, $utf8NoBom)
        Move-Item -LiteralPath $tmp -Destination $Path -Force
    } finally {
        if (Test-Path -LiteralPath $tmp) {
            Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        }
    }
}

function Normalize-Notes([string]$Raw) {
    if ([string]::IsNullOrWhiteSpace($Raw)) {
        return ""
    }
    $sep = [string][char]0xFF1B
    $lines = ($Raw -replace "`r`n", "`n" -replace "`r", "`n") -split "`n" |
        ForEach-Object { $_.Trim() } |
        Where-Object { $_.Length -gt 0 }
    $joined = [string]::Join($sep, $lines)
    $sb = New-Object System.Text.StringBuilder
    $scalars = 0
    for ($i = 0; $i -lt $joined.Length; $i++) {
        $ch = $joined[$i]
        if ([char]::IsHighSurrogate($ch) -and ($i + 1) -lt $joined.Length -and [char]::IsLowSurrogate($joined[$i + 1])) {
            [void]$sb.Append($ch)
            [void]$sb.Append($joined[$i + 1])
            $i++
            $scalars++
        } elseif ([char]::IsSurrogate($ch)) {
            continue
        } elseif (-not [char]::IsControl($ch)) {
            [void]$sb.Append($ch)
            $scalars++
        }
        if ($scalars -ge 500) { break }
    }
    return $sb.ToString().Trim()
}

function Get-PrimaryLanIPv4 {
    $route = Get-NetRoute -DestinationPrefix "0.0.0.0/0" -ErrorAction SilentlyContinue |
        Sort-Object { $_.RouteMetric + $_.InterfaceMetric } |
        Select-Object -First 1
    if ($route) {
        $ip = Get-NetIPAddress -InterfaceIndex $route.InterfaceIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object { $_.IPAddress -notlike "169.254.*" -and $_.IPAddress -ne "127.0.0.1" } |
            Select-Object -First 1 -ExpandProperty IPAddress
        if ($ip) { return $ip }
    }
    $fallback = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object {
            $_.IPAddress -ne "127.0.0.1" -and
            $_.IPAddress -notlike "169.254.*" -and
            $_.InterfaceAlias -notmatch "WSL|vEthernet|Loopback|VMware|VirtualBox|Docker"
        } |
        Select-Object -First 1 -ExpandProperty IPAddress
    return $fallback
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:PATH -notlike "*$cargoBin*")) {
    $env:PATH = "$cargoBin;$env:PATH"
}

$updateRsPath = Join-Path $repoRoot "crates\app\src\update.rs"
$updateRs = Read-Utf8Text $updateRsPath

if ($updateRs -notmatch 'pub const VERSION:\s*&str\s*=\s*"([0-9]+\.[0-9]+(?:\.[0-9]+)?)"') {
    throw "Cannot locate VERSION constant in crates/app/src/update.rs"
}
$currentVer = $Matches[1]
if ($updateRs -notmatch 'pub const DEFAULT_PUBKEY_HEX:\s*&str\s*=\s*"([^"]*)"') {
    throw "Cannot locate DEFAULT_PUBKEY_HEX in crates/app/src/update.rs"
}
$pinnedPubHex = $Matches[1]

if ([string]::IsNullOrWhiteSpace($Version)) {
    $segs = $currentVer.Split('.')
    $maj = [int]$segs[0]
    $min = [int]$segs[1] + 1
    $shortVer = "$maj.$min"
} else {
    $cleanV = $Version.Trim().TrimStart('v', 'V')
    if ($cleanV -notmatch '^[0-9]+\.[0-9]+(?:\.[0-9]+)?$') {
        throw "Invalid version '$Version' (expected e.g. 1.71 or 2.13.1)"
    }
    $segs = $cleanV.Split('.')
    if ($segs.Count -eq 3 -and [int]$segs[2] -gt 0) {
        $shortVer = "$($segs[0]).$($segs[1]).$($segs[2])"
    } else {
        $shortVer = "$($segs[0]).$($segs[1])"
    }
}
$cargoVer = if ($shortVer.Split('.').Count -eq 2) { "$shortVer.0" } else { $shortVer }

# 1. Ensure ECDSA P-256 release signing keypair in %USERPROFILE%\.cellan-release
$keyDir = Join-Path $env:USERPROFILE ".cellan-release"
$privKeyPath = Join-Path $keyDir "signing-key.blob"
if (-not (Test-Path $keyDir)) {
    New-Item -ItemType Directory -Path $keyDir -Force | Out-Null
    try {
        # 收紧私钥目录 ACL 为仅当前用户 + SYSTEM + Administrators 可访问（非破坏性，不影响已有密钥内容）
        $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
        & icacls $keyDir /inheritance:r /grant:r "${me}:(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" | Out-Null
    } catch {}
}

if (-not (Test-Path $privKeyPath)) {
    if ($pinnedPubHex) {
        throw "The official signing key is missing. Restore the existing key to $privKeyPath."
    }
    if (-not $PrepareOnly) {
        throw "Initialize the signing key with -PrepareOnly and commit the public key before building."
    }
    $generated = New-Object System.Security.Cryptography.ECDsaCng(256)
    $candidatePath = Join-Path $keyDir ([Guid]::NewGuid().ToString() + ".tmp")
    try {
        [System.IO.File]::WriteAllBytes($candidatePath, $generated.Key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPrivateBlob))
        [System.IO.File]::Move($candidatePath, $privKeyPath)
    } finally {
        $generated.Dispose()
        [System.IO.File]::Delete($candidatePath)
    }
    Write-Host "[key] Generated new ECDSA P-256 release signing key: $privKeyPath" -ForegroundColor Green
}
$privBlob = [System.IO.File]::ReadAllBytes($privKeyPath)
$cngKey = [System.Security.Cryptography.CngKey]::Import(
    $privBlob,
    [System.Security.Cryptography.CngKeyBlobFormat]::EccPrivateBlob
)
$ec = New-Object System.Security.Cryptography.ECDsaCng($cngKey)
$ec.HashAlgorithm = [System.Security.Cryptography.CngAlgorithm]::Sha256

$pubBlob = $ec.Key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPublicBlob)
if ($pubBlob.Length -ne 72) {
    throw "Unexpected EccPublicBlob length: $($pubBlob.Length)"
}
$pubHex = ([BitConverter]::ToString($pubBlob, 8, 64).Replace("-", "")).ToLowerInvariant()
if ($pinnedPubHex -and $pinnedPubHex -ne $pubHex) {
    throw "The local signing key does not match the official public key recorded in this checkout."
}

# 2. Resolve intranet HTTP update URL automatically from current machine IP
if (-not ($PrepareOnly -or $NoServe) -and [string]::IsNullOrWhiteSpace($UpdateUrl)) {
    $lanIp = Get-PrimaryLanIPv4
    if ([string]::IsNullOrWhiteSpace($lanIp)) {
        throw "Could not detect primary LAN IPv4 automatically; pass -UpdateUrl http://<ip>:$Port"
    }
    $UpdateUrl = "http://${lanIp}:${Port}"
}
$UpdateUrl = $UpdateUrl.Trim().TrimEnd('/')

Write-Host "[publish] Version: v$shortVer (Cargo $cargoVer)" -ForegroundColor Cyan
Write-Host "[publish] Default Update URL: $UpdateUrl" -ForegroundColor Cyan

# 3. Synchronize version numbers & embedded public key across workspace
$plannedUpdates = [ordered]@{}

$nextUpdateRs = [regex]::Replace(
    $updateRs,
    'pub const VERSION:\s*&str\s*=\s*"[^"]*";',
    "pub const VERSION: &str = `"$shortVer`";"
)
$nextUpdateRs = [regex]::Replace(
    $nextUpdateRs,
    'pub const DEFAULT_PUBKEY_HEX:\s*&str\s*=\s*"[^"]*";',
    "pub const DEFAULT_PUBKEY_HEX: &str = `"$pubHex`";"
)
$plannedUpdates[$updateRsPath] = $nextUpdateRs

foreach ($relToml in @("Cargo.toml", "crates\core\Cargo.toml", "crates\app\Cargo.toml")) {
    $p = Join-Path $repoRoot $relToml
    $txt = Read-Utf8Text $p
    $txt = [regex]::Replace($txt, '(?m)^version\s*=\s*"[0-9]+\.[0-9]+\.[0-9]+"', "version = `"$cargoVer`"")
    $txt = [regex]::Replace($txt, 'sheetcore\s*=\s*\{\s*version\s*=\s*"[0-9]+\.[0-9]+\.[0-9]+"', "sheetcore = { version = `"$cargoVer`"")
    $plannedUpdates[$p] = $txt
}

$manualPath = Join-Path $repoRoot "packaging\$([char]0x4F7F)$([char]0x7528)$([char]0x8BF4)$([char]0x660E).txt"
if (Test-Path $manualPath) {
    $mTxt = Read-Utf8Text $manualPath
    $verPrefix = "$([char]0x7248)$([char]0x672C)$([char]0xFF1A)"
    $mTxt = [regex]::Replace($mTxt, "(?m)^$([regex]::Escape($verPrefix))[^\r\n]*", "${verPrefix}${shortVer}")
    $plannedUpdates[$manualPath] = $mTxt
}

foreach ($readmeName in @("README.md", "README.zh-CN.md")) {
    $readmePath = Join-Path $repoRoot $readmeName
    if (Test-Path $readmePath) {
        $rTxt = Read-Utf8Text $readmePath
        $rTxt = [regex]::Replace($rTxt, 'img\.shields\.io/badge/version-v[0-9]+\.[0-9]+(?:\.[0-9]+)?-', "img.shields.io/badge/version-v$shortVer-")
        $rTxt = [regex]::Replace($rTxt, 'alt="Version v[0-9]+\.[0-9]+(?:\.[0-9]+)?"', "alt=`"Version v$shortVer`"")
        $plannedUpdates[$readmePath] = $rTxt
    }
}

$lockPath = Join-Path $repoRoot "Cargo.lock"
$lock = Read-Utf8Text $lockPath
$lock = [regex]::Replace($lock, '(?m)^(name = "(?:app|sheetcore)"\r?\nversion = ")[^"]+(")', ('${1}' + $cargoVer + '$2'))
$plannedUpdates[$lockPath] = $lock

if ($PrepareOnly) {
    foreach ($entry in $plannedUpdates.GetEnumerator()) {
        Write-Utf8Text $entry.Key $entry.Value
    }
    $ec.Dispose()
    $cngKey.Dispose()
    Write-Host "[prepare] Version and public key are ready for review and commit."
    return
}

$releaseCommit = git rev-parse --verify HEAD
if ($LASTEXITCODE -ne 0 -or $releaseCommit -notmatch '^[0-9a-f]{40,64}$') {
    throw "Cannot determine the release Git commit."
}
$pending = git status --porcelain
if ($LASTEXITCODE -ne 0 -or $pending) {
    throw "Release sources must be clean. Review and commit pending changes before building."
}
$unsyncedFiles = @()
foreach ($entry in $plannedUpdates.GetEnumerator()) {
    if (-not [System.IO.File]::Exists($entry.Key) -or (Read-Utf8Text $entry.Key) -cne $entry.Value) {
        $unsyncedFiles += $entry.Key
    }
}
if ($unsyncedFiles.Count -gt 0) {
    throw ("Release version/public key files are not synchronized in HEAD (" + ($unsyncedFiles -join ", ") + "). Run with -PrepareOnly, review, and commit before building.")
}

. (Join-Path $PSScriptRoot 'performance-report.ps1')
Ensure-CellanCargoPath

# Separate verification cache (debug + lto=off release/bench) from the official fat-LTO release binary cache
# so test/perf runs never invalidate the +crt-static x86-64-v3 fat-LTO dependency tree.
# Both live in this worktree: a cache shared between worktrees can put another commit's sheetcore into the signed package.
$verifyTargetDir = Get-CellanWorktreeTargetDir $repoRoot
$distTargetDir = Join-Path $verifyTargetDir "dist"
if ($CleanTarget) {
    Write-Host "[cache] -CleanTarget is no longer needed: every release worktree already builds in its own target directory." -ForegroundColor DarkGray
}
[void][IO.Directory]::CreateDirectory($verifyTargetDir)
[void][IO.Directory]::CreateDirectory($distTargetDir)
Write-Host "[cache] Verify target : $verifyTargetDir" -ForegroundColor DarkGray
Write-Host "[cache] Dist target   : $distTargetDir" -ForegroundColor DarkGray

function Save-AndClearCargoBuildEnv {
    $pattern = '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
    $saved = [ordered]@{}
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match $pattern })) {
        $saved[$item.Name] = $item.Value
        Remove-Item -LiteralPath "Env:$($item.Name)" -ErrorAction SilentlyContinue
    }
    return $saved
}

function Restore-CargoBuildEnv([System.Collections.IDictionary]$Saved) {
    $pattern = '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
    foreach ($item in @(Get-ChildItem Env: | Where-Object { $_.Name -match $pattern })) {
        if (-not $Saved.Contains($item.Name)) {
            Remove-Item -LiteralPath "Env:$($item.Name)" -ErrorAction SilentlyContinue
        }
    }
    foreach ($entry in $Saved.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, "Process")
    }
}

$prevCargoTargetDir = $env:CARGO_TARGET_DIR
$prevArchDiffBase = $env:CELLAN_ARCH_DIFF_BASE
$explicitDiffBase = -not [string]::IsNullOrWhiteSpace($env:CELLAN_ARCH_DIFF_BASE)

$releaseDiffBase = $env:CELLAN_ARCH_DIFF_BASE
if ([string]::IsNullOrWhiteSpace($releaseDiffBase)) {
    # Align clean release checkout admission base with arch-baseline.ps1 (HEAD^),
    # enabling incremental M6 checks and required data-integrity inventory verification.
    $releaseDiffBase = git rev-parse --verify --end-of-options 'HEAD^^{commit}'
    if ($LASTEXITCODE -ne 0 -or $releaseDiffBase -notmatch '^[0-9a-f]{40}$') {
        throw "Cannot resolve parent commit (HEAD^) for release admission."
    }
} else {
    if ($releaseDiffBase -notmatch '^[0-9a-f]{40}$') {
        throw "Invalid CELLAN_ARCH_DIFF_BASE: $releaseDiffBase"
    }
    $resolvedDiffBase = git rev-parse --verify --end-of-options "$releaseDiffBase^{commit}"
    if ($LASTEXITCODE -ne 0 -or $resolvedDiffBase -cne $releaseDiffBase) {
        throw "CELLAN_ARCH_DIFF_BASE is not a valid commit in this repository: $releaseDiffBase"
    }
    if ($releaseDiffBase -ceq $releaseCommit) {
        throw "CELLAN_ARCH_DIFF_BASE must precede HEAD ($releaseCommit); cannot skip incremental admission."
    }
    git merge-base --is-ancestor $releaseDiffBase $releaseCommit
    if ($LASTEXITCODE -ne 0) {
        throw "CELLAN_ARCH_DIFF_BASE ($releaseDiffBase) must be a strict ancestor of HEAD ($releaseCommit)."
    }
}

# 3b. Release admission: Metrics, the strict-ratchet 30-suite Gate (incl. test-data-integrity.ps1) and the performance scorecard.
#     verify-main.ps1 (or an earlier publish attempt) records a passed admission per commit. When that record matches this
#     exact commit, machine and Rust toolchain, the Gate and scorecard are reused instead of rerun. Metrics always reruns.
$gateReportDir = Join-Path $repoRoot ('target\release-gate\' + $releaseCommit + '\' + [guid]::NewGuid().ToString('N'))
$metricsJson = Join-Path $gateReportDir 'metrics.json'
$gateJson = Join-Path $gateReportDir 'gate.json'
$archBaselineScript = Join-Path $PSScriptRoot 'arch-baseline.ps1'
$baselineStructural = Join-Path $repoRoot 'docs\architecture-baseline-structural.json'
$perfDirectory = Join-Path $repoRoot ('target\performance\' + $releaseCommit + '\' + [guid]::NewGuid().ToString('N'))
$perfReportPath = Join-Path $perfDirectory 'report.json'

$admissionStore = Get-CellanAdmissionStore $repoRoot
$admissionEnvironment = Get-CellanAdmissionEnvironment
$stableRelease = Get-CellanPreviousRelease $repoRoot
$stableCommit = if ($stableRelease) { [string]$stableRelease.commit } else { '' }
$cachedAdmission = $null
if (-not $SkipAdmission) {
    if ($ForceGate) {
        Write-Host "[admission] -ForceGate: running the Gate and performance scorecard again." -ForegroundColor Cyan
    } else {
        $requiredDiffBase = if ($explicitDiffBase) { $releaseDiffBase } else { '' }
        $cachedAdmission = Get-CellanReusableAdmission -Store $admissionStore -Repo $repoRoot -Commit $releaseCommit `
            -Environment $admissionEnvironment -StableCommit $stableCommit -RequiredDiffBase $requiredDiffBase
    }
}
$runGate = $null -eq $cachedAdmission
$runPerf = $runGate -or -not $cachedAdmission.PerformanceReport
# A retried publish of this commit (after a failed scorecard or build, say) then skips the checks that already passed.
function Save-ReleaseAdmission([string]$PerformanceReport) {
    try {
        $recorded = Save-CellanAdmissionRecord -Store $admissionStore -Commit $releaseCommit -DiffBase $releaseDiffBase `
            -GatePath $gateJson -PerformanceReport $PerformanceReport -Environment $admissionEnvironment -Source 'publish'
        Write-Host "[admission] Recorded $recorded" -ForegroundColor DarkGray
    } catch {
        Write-Warning "[admission] Could not record the passed admission: $($_.Exception.Message)"
    }
}
if (-not $runGate) {
    $releaseDiffBase = $cachedAdmission.DiffBase
    $gateJson = $cachedAdmission.GatePath
    Write-Host ("[gate] Reusing the {0} Gate of {1}: {2} suites, {3} checks against {4} ({5})." -f $cachedAdmission.Source, $releaseCommit,
        $cachedAdmission.Gate.total_suites_passed, $cachedAdmission.Gate.total_passed, $releaseDiffBase, $cachedAdmission.Directory) -ForegroundColor Green
    if (-not $runPerf) {
        $perfReportPath = $cachedAdmission.PerformanceReport
        Write-Host "[performance] Reusing $($cachedAdmission.PerformanceVerdict) $perfReportPath" -ForegroundColor Green
    }
}

if ($SkipAdmission) {
    Write-Warning "[admission] -SkipAdmission: the Gate and the performance scorecard are NOT run for $releaseCommit (owner request: $SkipReason)."
    $savedVerifyCargoEnv = Save-AndClearCargoBuildEnv
    try {
        $env:CARGO_TARGET_DIR = $verifyTargetDir
        Write-Host "[gate] Light admission: Metrics (-FailOnRegression) + Fast..." -ForegroundColor Cyan
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $archBaselineScript `
            -Mode Metrics -CompareJson $baselineStructural -FailOnRegression -OutJson $metricsJson
        if ($LASTEXITCODE -ne 0) { throw "Release Metrics gate failed ($LASTEXITCODE)" }
        Assert-CellanMetricsReport $metricsJson $releaseCommit
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $archBaselineScript -Mode Fast
        if ($LASTEXITCODE -ne 0) { throw "Fast checks failed ($LASTEXITCODE)" }
    } finally {
        if ($null -eq $prevCargoTargetDir) {
            Remove-Item -LiteralPath "Env:CARGO_TARGET_DIR" -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $prevCargoTargetDir
        }
        Restore-CargoBuildEnv $savedVerifyCargoEnv
    }
} else {
    $savedVerifyCargoEnv = Save-AndClearCargoBuildEnv
    try {
        $env:CARGO_TARGET_DIR = $verifyTargetDir

        Write-Host "[gate] Running release Metrics check (-FailOnRegression)..." -ForegroundColor Cyan
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $archBaselineScript `
            -Mode Metrics -CompareJson $baselineStructural -FailOnRegression -OutJson $metricsJson
        if ($LASTEXITCODE -ne 0) {
            throw "Release Metrics gate failed ($LASTEXITCODE)"
        }
        Assert-CellanMetricsReport $metricsJson $releaseCommit

        if ($runGate) {
            Write-Host "[gate] Running release strict-ratchet Gate (30 suites + data-integrity)..." -ForegroundColor Cyan
            & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $archBaselineScript `
                -Mode Gate -DiffBase $releaseDiffBase -OutJson $gateJson
            if ($LASTEXITCODE -ne 0) {
                throw "Release Gate failed ($LASTEXITCODE)"
            }
            $g = Assert-CellanGateReport $gateJson $releaseCommit $releaseDiffBase
            Write-Host ("[gate] Release admission passed: {0} suites, {1} checks (strict ratchet active)." -f $g.total_suites_passed, $g.total_passed) -ForegroundColor Green
            Save-ReleaseAdmission ''
        }

        if ($runPerf) {
            # Measure the clean release candidate before building or distributing the signed package.
            # publish.ps1 runs only on the main release machine: explain an environment change loudly.
            $perfVerdict = Invoke-CellanPerformanceAdmission $releaseCommit $perfDirectory -RequireSameEnvironment
            Write-Host "[performance] $perfVerdict $perfDirectory"
            Save-ReleaseAdmission $perfReportPath
        }
    } finally {
        if ($null -eq $prevArchDiffBase) {
            Remove-Item -LiteralPath "Env:CELLAN_ARCH_DIFF_BASE" -ErrorAction SilentlyContinue
        } else {
            $env:CELLAN_ARCH_DIFF_BASE = $prevArchDiffBase
        }
        if ($null -eq $prevCargoTargetDir) {
            Remove-Item -LiteralPath "Env:CARGO_TARGET_DIR" -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_TARGET_DIR = $prevCargoTargetDir
        }
        Restore-CargoBuildEnv $savedVerifyCargoEnv
    }
}

# 4. Build static single-file release executable with embedded update endpoint (x86-64-v3 + optional/auto PGO)
function Test-ValidLlvmProfdata([string]$Candidate) {
    if ([string]::IsNullOrWhiteSpace($Candidate) -or -not (Test-Path -LiteralPath $Candidate)) {
        return $false
    }
    $resolved = (Resolve-Path -LiteralPath $Candidate).Path
    if ($resolved -match '\s') {
        return $false
    }
    $item = Get-Item -LiteralPath $resolved -ErrorAction SilentlyContinue
    if (-not $item -or $item.Length -lt 64) {
        return $false
    }
    $hdr = New-Object byte[] 8
    $stream = [System.IO.File]::Open($resolved, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
    try {
        if ($stream.Read($hdr, 0, 8) -ne 8) { return $false }
    } finally {
        $stream.Dispose()
    }
    # LLVM indexed instrprof magic: 0xff6c70726f666981 (little-endian: 81 'i' 'f' 'o' 'r' 'p' 'l' ff)
    $isLe = ($hdr[0] -eq 0x81 -and $hdr[1] -eq 0x69 -and $hdr[2] -eq 0x66 -and $hdr[3] -eq 0x6F -and
             $hdr[4] -eq 0x72 -and $hdr[5] -eq 0x70 -and $hdr[6] -eq 0x6C -and $hdr[7] -eq 0xFF)
    $isBe = ($hdr[0] -eq 0xFF -and $hdr[1] -eq 0x6C -and $hdr[2] -eq 0x70 -and $hdr[3] -eq 0x72 -and
             $hdr[4] -eq 0x6F -and $hdr[5] -eq 0x66 -and $hdr[6] -eq 0x69 -and $hdr[7] -eq 0x81)
    return ($isLe -or $isBe)
}

function Invoke-ReleaseCargoBuild([switch]$AllowOnlineFallback) {
    & cargo build --release --locked --offline -p app --features wgpu,glow
    if ($LASTEXITCODE -eq 0) { return $true }
    if (-not $AllowOnlineFallback) { return $false }
    Write-Host "[build] Offline cache incomplete, retrying cargo build without --offline..." -ForegroundColor Yellow
    & cargo build --release --locked -p app --features wgpu,glow
    return ($LASTEXITCODE -eq 0)
}

$env:CELLAN_RELEASE_COMMIT = $releaseCommit
$baseRustFlags = "-C target-feature=+crt-static -C target-cpu=x86-64-v3"
$rustFlags = $baseRustFlags
$autoDetectedPgo = $false

if (-not $NoPgo) {
    if (-not [string]::IsNullOrWhiteSpace($PgoProfdata)) {
        if (-not (Test-Path -LiteralPath $PgoProfdata)) {
            throw "PGO profile data file not found: $PgoProfdata"
        }
        $resolvedProfdata = (Resolve-Path -LiteralPath $PgoProfdata).Path
        if ($resolvedProfdata -match '\s') {
            throw "PGO profile data path must not contain whitespace (RUSTFLAGS is space-delimited): $resolvedProfdata"
        }
        if (-not (Test-ValidLlvmProfdata $resolvedProfdata)) {
            throw "Invalid or corrupted LLVM .profdata file: $resolvedProfdata"
        }
        $rustFlags = "$baseRustFlags -C profile-use=$resolvedProfdata -C llvm-args=-pgo-warn-missing-function"
        Write-Host "[pgo] Using explicit profile data: $resolvedProfdata" -ForegroundColor Cyan
    } else {
        $pgoCandidates = @()
        if (-not [string]::IsNullOrWhiteSpace($env:CELLAN_PGO_PROFDATA)) {
            $pgoCandidates += $env:CELLAN_PGO_PROFDATA
        }
        $pgoCandidates += @(
            "D:\CELLAN-build\pgo\cellan.profdata",
            (Join-Path $keyDir "cellan.profdata"),
            (Join-Path $repoRoot "target\pgo\cellan.profdata")
        )
        $validPgoItems = @(
            $pgoCandidates |
                Where-Object { Test-ValidLlvmProfdata $_ } |
                ForEach-Object { Get-Item -LiteralPath (Resolve-Path -LiteralPath $_).Path } |
                Sort-Object LastWriteTimeUtc -Descending
        )
        if ($validPgoItems.Count -gt 0) {
            $resolvedProfdata = $validPgoItems[0].FullName
            $autoDetectedPgo = $true
            $rustFlags = "$baseRustFlags -C profile-use=$resolvedProfdata -C llvm-args=-pgo-warn-missing-function"
            Write-Host "[pgo] Auto-detected latest valid profile data: $resolvedProfdata" -ForegroundColor Cyan
        } else {
            Write-Host "[pgo] No local .profdata detected; building with x86-64-v3 + fat LTO." -ForegroundColor DarkGray
        }
    }
}

$builtExe = Join-Path $distTargetDir "release\app.exe"
$env:CELLAN_DEFAULT_UPDATE_URL = $UpdateUrl
$env:CELLAN_UPDATE_PUBKEY = $pubHex

Write-Host "[build] Building static release CELLAN.exe (wgpu + glow, x86-64-v3, fat LTO)..." -ForegroundColor Yellow
$allowOnline = (-not $NoServe)
$savedDistCargoEnv = Save-AndClearCargoBuildEnv
try {
    $env:CARGO_TARGET_DIR = $distTargetDir
    # Guarantee the official release binary always uses [profile.release] fat LTO (lto="fat", codegen-units=1)
    # without inheriting caller RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS / CARGO_PROFILE_* overrides.
    Remove-Item -LiteralPath $builtExe -Force -ErrorAction SilentlyContinue
    $env:RUSTFLAGS = $rustFlags

    if (-not (Invoke-ReleaseCargoBuild -AllowOnlineFallback:$allowOnline)) {
        if ($autoDetectedPgo) {
            Write-Warning "[pgo] Build with auto-detected .profdata failed (possibly stale toolchain version); falling back to standard x86-64-v3 build..."
            $env:RUSTFLAGS = $baseRustFlags
            if (-not (Invoke-ReleaseCargoBuild -AllowOnlineFallback:$allowOnline)) {
                throw "cargo build failed with exit code $LASTEXITCODE"
            }
        } else {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    }
} finally {
    if ($null -eq $prevCargoTargetDir) {
        Remove-Item -LiteralPath "Env:CARGO_TARGET_DIR" -ErrorAction SilentlyContinue
    } else {
        $env:CARGO_TARGET_DIR = $prevCargoTargetDir
    }
    Restore-CargoBuildEnv $savedDistCargoEnv
}

if (-not (Test-Path $builtExe)) {
    throw "Release binary not found at $builtExe"
}

# 5. Compute SHA-256, ECDSA P-256 signature, manifest.txt, and append CLNUPD01 PE overlay trailer
$rawBytes = [System.IO.File]::ReadAllBytes($builtExe)
$size = [uint64]$rawBytes.LongLength
$sha256Obj = [System.Security.Cryptography.SHA256]::Create()
$shaHex = ([BitConverter]::ToString($sha256Obj.ComputeHash($rawBytes)).Replace("-", "")).ToLowerInvariant()
$sha256Obj.Dispose()

if (-not [string]::IsNullOrWhiteSpace($NotesFile)) {
    $Notes = Read-Utf8Text $NotesFile
}
if ($SkipAdmission) {
    # Signed together with the notes, so colleagues see that this build did not pass admission.
    $Notes = "【未过准入：$SkipReason】`n$Notes"
}
$cleanNotes = Normalize-Notes $Notes
$canonical = "CELLAN-RELEASE-V1`nversion=$shortVer`nsize=$size`nsha256=$shaHex`nnotes=$cleanNotes`n"
$canonicalBytes = $utf8NoBom.GetBytes($canonical)
$sigBytes = $ec.SignData($canonicalBytes)
$ec.Dispose()
if ($sigBytes.Length -ne 64) {
    throw "Unexpected ECDSA signature length: $($sigBytes.Length)"
}
$sigHex = ([BitConverter]::ToString($sigBytes).Replace("-", "")).ToLowerInvariant()

$manifestText = "version=$shortVer`nexe=CELLAN.exe`nsize=$size`nsha256=$shaHex`nsig=$sigHex`nnotes=$cleanNotes`n"
$manifestBytes = $utf8NoBom.GetBytes($manifestText)
$lenBytes = [BitConverter]::GetBytes([uint32]$manifestBytes.Length)
$magicBytes = [System.Text.Encoding]::ASCII.GetBytes("CLNUPD01")

$distDir = Join-Path $repoRoot "dist\CELLAN"
New-Item -ItemType Directory -Path $distDir -Force | Out-Null
$distExe = Join-Path $distDir "CELLAN.exe"

$fs = [System.IO.File]::Open($distExe, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write)
try {
    $fs.Write($rawBytes, 0, $rawBytes.Length)
    $fs.Write($manifestBytes, 0, $manifestBytes.Length)
    $fs.Write($lenBytes, 0, $lenBytes.Length)
    $fs.Write($magicBytes, 0, $magicBytes.Length)
    $fs.Flush()
} finally {
    $fs.Dispose()
}

Write-Utf8Text (Join-Path $distDir "manifest.txt") $manifestText
$verTxtName = "$([char]0x7248)$([char]0x672C).txt"
$versionText = "CELLAN v$shortVer`nGit: $releaseCommit`nSHA256: $shaHex`nUpdateURL: $UpdateUrl`n"
if ($SkipAdmission) {
    $versionText += "Admission: SKIPPED (not admitted)`nAdmissionSkipReason: $SkipReason`n"
    # Keep the last measured stable release as the explicit comparison pointer for the next release.
    if ($stableRelease -and [string]$stableRelease.commit -match '^[0-9a-f]{40}$') {
        $versionText += "PerformanceStable: $($stableRelease.commit)`n"
    }
}
Write-Utf8Text (Join-Path $distDir $verTxtName) $versionText

$noticesSrc = Join-Path $repoRoot "packaging\THIRD_PARTY_NOTICES.txt"
if (Test-Path $noticesSrc) {
    Copy-Item $noticesSrc (Join-Path $distDir "THIRD_PARTY_NOTICES.txt") -Force
}
if (Test-Path $manualPath) {
    Copy-Item $manualPath (Join-Path $distDir (Split-Path -Leaf $manualPath)) -Force
}

Write-Host "[sign] Signed CELLAN.exe ($('{0:N1}' -f ($size / 1MB)) MB, SHA256=$($shaHex.Substring(0, 12))...)" -ForegroundColor Green

# 6. Publish to local silent HTTP server & auto-start on login
if (-not $NoServe) {
    # Future comparisons use only the SHA accepted and archived in dist/CELLAN.
    if ($SkipAdmission) {
        if ($stableRelease) {
            Write-Warning "[performance] -SkipAdmission: no scorecard for $releaseCommit. The next release compares with $($stableRelease.commit) (explicit pointer in the version file)."
        } else {
            Write-Warning "[performance] -SkipAdmission: no scorecard for $releaseCommit and no measured stable release to carry forward; stable comparisons stay unavailable until a measured release."
        }
    } else {
        Save-CellanReleasePerformance $repoRoot $releaseCommit $perfReportPath
    }
    $appDataRoot = Join-Path $env:LOCALAPPDATA "CELLAN"
    $serveDir = Join-Path $appDataRoot "publish-server"
    $hostDir = Join-Path $appDataRoot "publish-host"
    New-Item -ItemType Directory -Path $serveDir -Force | Out-Null
    New-Item -ItemType Directory -Path $hostDir -Force | Out-Null

    $tmpServeExe = Join-Path $serveDir "CELLAN.exe.tmp"
    Copy-Item $distExe $tmpServeExe -Force
    Move-Item $tmpServeExe (Join-Path $serveDir "CELLAN.exe") -Force
    Write-Utf8TextAtomic (Join-Path $serveDir "manifest.txt") $manifestText

    # Ensure inbound firewall rule when running elevated so LAN peers can connect without block
    try {
        $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
        if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
            $ruleName = "CELLAN Update Server (TCP $Port)"
            $existing = Get-NetFirewallRule -DisplayName $ruleName -ErrorAction SilentlyContinue
            if (-not $existing) {
                New-NetFirewallRule -DisplayName $ruleName -Direction Inbound -Protocol TCP -LocalPort $Port -Action Allow -Profile Private,Domain | Out-Null
                Write-Host "[firewall] Allowed inbound TCP $Port on Private/Domain networks" -ForegroundColor Green
            }
        }
    } catch {
        # Non-fatal if firewall cmdlets unavailable
    }

    $serverBin = Join-Path $hostDir "cellan-update-server.exe"
    $alive = $false
    try {
        $resp = Invoke-WebRequest -Uri "http://127.0.0.1:${Port}/healthz" -UseBasicParsing -TimeoutSec 2 -ErrorAction Stop
        if ($resp.Content -match "CELLAN-UPDATE-OK") {
            $alive = $true
        }
    } catch {
        $alive = $false
    }

    # A daemon from an older release keeps running its old code and cuts slow downloads off.
    # Replace it once; the daemon advertises resumable downloads as "resume".
    if ($alive -and $resp.Content -notmatch "CELLAN-UPDATE-OK resume") {
        $oldServers = @(Get-Process -Name "cellan-update-server" -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $serverBin })
        if ($oldServers.Count -gt 0) {
            Write-Host "[serve] Restarting the update service to enable resumable downloads" -ForegroundColor Cyan
            $oldServers | Stop-Process -Force
            $oldServers | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
            $alive = $false
        } else {
            Write-Warning "[serve] Port $Port is served by an older update service that is not $serverBin; it was left running and cannot resume downloads."
        }
    }

    if (-not $alive) {
        Copy-Item $distExe $serverBin -Force
        Start-Process -FilePath $serverBin -ArgumentList @("--serve-updates=$serveDir", "--port=$Port") -WindowStyle Hidden
        Start-Sleep -Milliseconds 450
    }

    # Register HKCU Run so reboots keep the silent update server alive automatically
    try {
        $runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
        $runCmd = "`"$serverBin`" `"--serve-updates=$serveDir`" --port=$Port"
        Set-ItemProperty -Path $runKey -Name "CELLANUpdateServer" -Value $runCmd -ErrorAction SilentlyContinue
    } catch {}

    $verifyResp = Invoke-WebRequest -Uri "http://127.0.0.1:${Port}/manifest.txt" -UseBasicParsing -TimeoutSec 5
    if ($verifyResp.StatusCode -ne 200 -or $verifyResp.Content -notmatch "(?m)^version=$([regex]::Escape($shortVer))\r?$") {
        throw "Local update server verification failed on port $Port"
    }
    Write-Host "[serve] Live at $UpdateUrl/manifest.txt (silent background daemon active)" -ForegroundColor Green
}

Write-Host ""
Write-Host "==========================================================" -ForegroundColor Cyan
if ($NoServe) {
    Write-Host " Packaged CELLAN v$shortVer locally." -ForegroundColor Green
} else {
    Write-Host " Published CELLAN v$shortVer successfully!" -ForegroundColor Green
}
Write-Host " Dist package : $distExe"
Write-Host " Git commit   : $releaseCommit"
if (-not $NoServe) { Write-Host " Update URL   : $UpdateUrl" }
Write-Host "==========================================================" -ForegroundColor Cyan
