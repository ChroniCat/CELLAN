#requires -Version 5.1
# Exercise the packaging helpers with synthetic data. Never source publish.ps1
# itself, open a release key, run a build, contact GitHub or start a service.
$ErrorActionPreference = 'Stop'
$source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'publish.ps1'))
$helpers = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'performance-report.ps1'))
$errors = $null
$tree = [Management.Automation.Language.Parser]::ParseInput(($source + [Environment]::NewLine + $helpers), [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
foreach ($name in 'Get-CellanFileSha256','Normalize-Notes','Get-ChannelNotes','Export-ChannelAssets',
                  'Assert-ChannelTarget','Get-ChannelDirectory','Write-Utf8TextAtomic','Write-ChannelChecksums') {
    $def = $tree.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if (!$def) { throw "Missing helper $name" }
    . ([scriptblock]::Create($def.Extent.Text))
}

$target = 'windows-x86_64-v3'
$marker = "[CELLAN:$target]"
if ((Get-ChannelNotes $target '') -cne $marker) { throw 'Empty notes' }
$multi = Get-ChannelNotes $target ("`r`nFirst`r`n  Second  `n")
if ($multi -cne "$marker First$([char]0xFF1B)Second") { throw 'Multiline notes' }
$emoji = [char]::ConvertFromUtf32(0x1F331)
$long = Get-ChannelNotes $target ($emoji * 520)
if ($long -cne ("$marker " + $emoji * (499 - $marker.Length))) { throw 'Unicode scalar limit' }
$rejected = $false
try { Get-ChannelNotes $target "[CELLAN:other] x" } catch { $rejected = $true }
if (!$rejected) { throw 'Ambiguous target' }
foreach ($badTarget in @($null, '', '  ', " $target", "$target`n", "$target] x", 'linux', '../other', $target.ToUpperInvariant())) {
    $rejected = $false
    try { Get-ChannelNotes $badTarget 'Update' } catch { $rejected = $true }
    if (!$rejected) { throw 'Unexpected channel target accepted' }
}
$tag = $source.IndexOf('$cleanNotes = Get-ChannelNotes $channelTarget $Notes')
if ($tag -lt 0 -or $tag -gt $source.IndexOf('$canonical = "CELLAN-RELEASE-V1') -or
    !$source.Contains('$channelTarget = "windows-x86_64-v3"') -or
    !$source.Contains('Export-ChannelAssets $distDir $githubDir $channelTarget')) {
    throw 'Target must be authenticated before signing'
}
$root = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\check-publish-channels'
$dir = Join-Path $root ([guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $dir -Force
$dst = Join-Path $dir 'staged'
[IO.File]::WriteAllBytes((Join-Path $dir 'CELLAN.exe'), [byte[]](77,90,0,1,2,3))
[IO.File]::WriteAllText((Join-Path $dir 'manifest.txt'), "exe=CELLAN.exe`nnotes=$multi`n")
Export-ChannelAssets $dir $dst $target
if ((Get-ChildItem -LiteralPath $dst -File).Count -ne 2) { throw 'Wrong release file count' }
foreach ($name in 'CELLAN.exe','manifest.txt') {
    $suffix = if ($name -eq 'CELLAN.exe') {'exe'} else {$name}
    $file = Join-Path $dst "CELLAN-$target.$suffix"
    if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($file)) -cne [Convert]::ToBase64String([IO.File]::ReadAllBytes((Join-Path $dir $name)))) {
        throw "Changed payload: $name"
    }
}
Write-Output 'PASS signed release target and exact GitHub aliases'

# Use the same package directory and version, as when building both variants
# in one release worktree. No helper here opens the URL or invokes a build.
$choose = $source.IndexOf('$githubDir = Get-ChannelDirectory $repoRoot $shortVer $UpdateUrl')
$copy = $source.IndexOf('Export-ChannelAssets $distDir $githubDir $channelTarget')
$sum = $source.IndexOf('Write-ChannelChecksums $githubDir $channelTarget')
if ($choose -lt 0 -or $copy -le $choose -or $sum -le $copy) {
    throw 'Select by embedded URL, copy the signed pair, then hash the copies'
}
$version = '91.2.1'
$url = 'http://192.168.10.30:48768'
$public = Get-ChannelDirectory $dir $version ''
$internal = Get-ChannelDirectory $dir $version $url
if ($public -cne (Join-Path $dir 'dist\github\v91.2.1') -or
    $internal -cne (Join-Path $dir 'dist\github-intranet\v91.2.1')) {
    throw 'Public and intranet package paths must be separate'
}
$package = Join-Path $dir 'dist\CELLAN'
$null = New-Item -ItemType Directory -Path $package -Force

# Independent calculation on tiny fixtures. A PowerShell 5 child of the
# isolated Rust test runner may not have the Get-FileHash module available.
function Get-FixtureDigest([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $digest = $sha.ComputeHash([IO.File]::ReadAllBytes($Path))
        return [BitConverter]::ToString($digest).Replace('-', '').ToLowerInvariant()
    } finally { $sha.Dispose() }
}

function Stage-TestChannel([string]$Variant, [string]$EmbeddedUrl) {
    $destination = Get-ChannelDirectory $dir $version $EmbeddedUrl
    $exe = Join-Path $package 'CELLAN.exe'
    $manifest = Join-Path $package 'manifest.txt'
    $prefix = [Text.Encoding]::ASCII.GetBytes("MZ-$Variant-$EmbeddedUrl")
    [IO.File]::WriteAllBytes($exe, $prefix)
    $prefixHash = (Get-FixtureDigest $exe)
    $body = $utf8NoBom.GetBytes("version=$version`nexe=CELLAN.exe`nsha256=$prefixHash`nnotes=$marker $Variant`n")
    [IO.File]::WriteAllBytes($manifest, $body)
    $length = [BitConverter]::GetBytes([uint32]$body.Length)
    [IO.File]::WriteAllBytes($exe, ($prefix + $body + $length + [Text.Encoding]::ASCII.GetBytes('CLNUPD01')))
    Export-ChannelAssets $package $destination $target
    Write-ChannelChecksums $destination $target
    $fullHash = (Get-FixtureDigest $exe)
    $manifestHash = (Get-FixtureDigest $manifest)
    if ($fullHash -ceq $prefixHash) { throw 'Missing simulated PE trailer' }
    return "$fullHash  CELLAN-$target.exe`n$manifestHash  CELLAN-$target.manifest.txt`n"
}

function Assert-TestChannel([string]$Destination, [string]$Expected) {
    if ((Get-ChildItem -LiteralPath $Destination -File).Count -ne 3) { throw 'Expected three release assets' }
    $path = Join-Path $Destination "SHA256SUMS-$target.txt"
    $actual = [Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes($path))
    if ($actual -cne $Expected) { throw "Wrong full-file checksums in $path" }
    foreach ($line in $Expected.TrimEnd().Split("`n")) {
        $parts = $line -split '  ', 2
        $asset = Join-Path $Destination $parts[1]
        if ((Get-FixtureDigest $asset) -cne $parts[0]) {
            throw "Another build overwrote $asset"
        }
    }
}

$publicSums = Stage-TestChannel 'public' ''
Assert-TestChannel $public $publicSums
$internalSums = Stage-TestChannel 'intranet' $url
Assert-TestChannel $internal $internalSums
Assert-TestChannel $public $publicSums
$updatedSums = Stage-TestChannel 'rebuilt' ''
if ($updatedSums -ceq $publicSums) { throw 'Expected a different package after rebuild' }
Assert-TestChannel $public $updatedSums
Assert-TestChannel $internal $internalSums
Write-Output 'PASS separate public and intranet staging, full checksums and same-version rebuilds'

$old = Join-Path $public 'legacy.zip'
$other = Join-Path $public 'CELLAN-another-platform.exe'
[IO.File]::WriteAllText($old, 'keep-old')
[IO.File]::WriteAllText($other, 'keep-other')
Export-ChannelAssets $package $public $target
$alerts = @(Write-ChannelChecksums $public $target 3>&1)
if ($alerts.Count -ne 1 -or $alerts[0] -isnot [Management.Automation.WarningRecord]) {
    throw 'Expected a warning about unrelated assets'
}
foreach ($name in "CELLAN-$target.exe", "CELLAN-$target.manifest.txt", "SHA256SUMS-$target.txt") {
    if (!$alerts[0].Message.Contains($name)) { throw "Missing release filename in warning: $name" }
}
if ([IO.File]::ReadAllText($old) -cne 'keep-old' -or [IO.File]::ReadAllText($other) -cne 'keep-other' -or
    [IO.File]::ReadAllText((Join-Path $public "SHA256SUMS-$target.txt")) -cne $updatedSums) {
    throw 'Unexpected files must survive staging and stay out of the checksum list'
}
Write-Output 'PASS exact target validation and preservation of previous or unrelated assets'
