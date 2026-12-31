#requires -Version 5.1
# Exercise the packaging helpers with synthetic data. Never source publish.ps1
# itself, open a release key, run a build, contact GitHub or start a service.
$ErrorActionPreference = 'Stop'
$source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'publish.ps1'))
$helpers = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'performance-report.ps1'))
$errors = $null
$tree = [Management.Automation.Language.Parser]::ParseInput(($source + [Environment]::NewLine + $helpers), [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
foreach ($name in 'Get-CellanFileSha256','Normalize-Notes','Get-ChannelNotes','Export-ChannelAssets') {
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
