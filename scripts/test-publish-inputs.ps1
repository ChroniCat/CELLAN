#requires -Version 5.1
# Tests only the pure input guards and the release environment scope.
# No version edit, key access, cargo invocation or service operation.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'update-service.ps1')
$text = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'publish.ps1'))
$errorsFound = @()
try {
    foreach ($url in 'https://example.invalid', 'ftp://host', 'http://', 'http://host:0', 'http://user@host') {
        $blocked = $false
        try { Assert-CellanUpdateUrl $url } catch { $blocked = $true }
        if (!$blocked) { throw "unsupported source: $url" }
    }
    foreach ($url in 'http://server:', 'http://server:/dir', 'http://[::1]:/dir') {
        $blocked = $false
        try { Assert-CellanUpdateUrl $url } catch { $blocked = $true }
        if (!$blocked) { throw "empty port accepted for $url" }
    }
    Assert-CellanUpdateUrl 'http://example.invalid:48768/updates'
    Assert-CellanUpdateUrl 'http://[::1]:48768'
    $guard = $text.IndexOf('Assert-CellanUpdateUrl $UpdateUrl')
    if ($guard -lt 0 -or $guard -ge $text.IndexOf('$keyDir =')) { throw 'update source checked too late' }
    Assert-CellanPublishPort 'UpdateURL: http://10.0.0.1:48768' 48768
    $blocked = $false
    try { Assert-CellanPublishPort 'UpdateURL: http://10.0.0.1:48768' 48000 } catch { $blocked = $true }
    if (!$blocked) { throw 'previous version loses its only port' }
} catch { $errorsFound += "endpoint checks: $_" }

# Evaluate only the helper's definition from the script AST.
$tree = [Management.Automation.Language.Parser]::ParseInput($text, [ref]$null, [ref]$null)
$def = $tree.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Invoke-ReleaseBuildEnvironment'}, $true)
if (!$def) {
    $errorsFound += 'missing release environment scope'
} else {
    . ([scriptblock]::Create($def.Extent.Text))
    $names = 'CELLAN_RELEASE_COMMIT','CELLAN_DEFAULT_UPDATE_URL','CELLAN_UPDATE_PUBKEY'
    $saved = @{}
    foreach ($n in $names) { $saved[$n] = [Environment]::GetEnvironmentVariable($n) }
    try {
        $env:CELLAN_RELEASE_COMMIT = 'previous'
        $env:CELLAN_DEFAULT_UPDATE_URL = $null
        $env:CELLAN_UPDATE_PUBKEY = 'original'
        foreach ($fail in $false, $true) {
            $failed = $false
            try {
                Invoke-ReleaseBuildEnvironment 'head' 'http://example.invalid' 'sample' {
                    if ($env:CELLAN_RELEASE_COMMIT -cne 'head' -or $env:CELLAN_DEFAULT_UPDATE_URL -cne 'http://example.invalid' -or $env:CELLAN_UPDATE_PUBKEY -cne 'sample') { throw 'wrong inputs' }
                    if ($fail) { throw 'simulated build failure' }
                }
            } catch {
                if ($_.Exception.Message -ne 'simulated build failure') { throw }
                $failed = $true
            }
            if ($failed -ne $fail -or $env:CELLAN_RELEASE_COMMIT -cne 'previous' -or (Test-Path Env:CELLAN_DEFAULT_UPDATE_URL) -or $env:CELLAN_UPDATE_PUBKEY -cne 'original') { throw 'leaked release state' }
        }
    } finally {
        foreach ($n in $names) { [Environment]::SetEnvironmentVariable($n, $saved[$n], 'Process') }
    }
}
if ($errorsFound.Count) { throw ($errorsFound -join '; ') }
Write-Output 'PASS endpoint and build scope'
