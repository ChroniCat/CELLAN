#requires -Version 5.1
# Offline test of the body and automatic profile fallback with no real path, compiler or key.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
$text = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'publish.ps1'))
$errorsFound = $null
$tree = [Management.Automation.Language.Parser]::ParseInput($text,[ref]$null,[ref]$errorsFound)
if ($errorsFound.Count) {throw "$errorsFound"}
$def = $tree.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Invoke-ReleaseBuildEnvironment'}, $true)
. ([scriptblock]::Create($def.Extent.Text))
$statement = @($tree.EndBlock.Statements | Where-Object {$_.Extent.Text.StartsWith('Invoke-ReleaseBuildEnvironment ')})
if ($statement.Count -ne 1) {throw 'scope not found'}
$allow = 'Invoke-ReleaseBuildEnvironment','Save-AndClearCargoBuildEnv','Restore-CargoBuildEnv','Invoke-ReleaseCargoBuild','Remove-Item','Write-Host','Write-Warning'
foreach($call in $statement[0].FindAll({param($n) $n -is [Management.Automation.Language.CommandAst]},$true)) {
    if($call.GetCommandName() -notin $allow){throw "unexpected command $call"}
}
function Save-AndClearCargoBuildEnv {return 42}
function Restore-CargoBuildEnv($saved) { if ($saved -ne 42) {throw 'scope mismatch'}; $script:restored = $true }
function Remove-Item($LiteralPath, [switch]$Force, $ErrorAction) { if ($LiteralPath -ne 'unused.exe') {throw 'unexpected file'} }
function Invoke-ReleaseCargoBuild([switch]$AllowOnlineFallback) {
    if ($env:CELLAN_RELEASE_COMMIT -cne 'new' -or $env:CELLAN_DEFAULT_UPDATE_URL -cne 'http://example.invalid' -or $env:CELLAN_UPDATE_PUBKEY -cne 'dummy') {throw 'bad build input'}
    $script:flags += $env:RUSTFLAGS
    return $env:RUSTFLAGS -eq 'base'
}
$prevCargoTargetDir = 'original'
$env:CELLAN_RELEASE_COMMIT = 'outer'
$env:CELLAN_DEFAULT_UPDATE_URL = 'outer'
$env:CELLAN_UPDATE_PUBKEY = 'outer'
$releaseCommit = 'new'
$UpdateUrl = 'http://example.invalid'
$pubHex = 'dummy'
$NoServe = $true
$distTargetDir = 'mock'
$builtExe = 'unused.exe'
$autoDetectedPgo = $true
$baseRustFlags = 'base'
$rustFlags = 'profile'
$profileData = 'transient'
$restored = $false
$flags = @()
. ([scriptblock]::Create($statement[0].Extent.Text))
if(($flags -join ',') -ne 'profile,base' -or !$restored -or $env:CARGO_TARGET_DIR -ne 'original') {throw 'missing retry/restoration'}
if($env:CELLAN_RELEASE_COMMIT -cne 'outer' -or $env:CELLAN_DEFAULT_UPDATE_URL -cne 'outer' -or $env:CELLAN_UPDATE_PUBKEY -cne 'outer') {throw 'outer values lost'}
if ($profileData) {throw 'fallback profile still used after the build'}
'PASS fallback disables rejected profile, preserves candidate inputs and restores parent scope'
