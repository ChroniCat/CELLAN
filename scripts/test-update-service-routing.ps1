#requires -Version 5.1
# Isolate the service transition. Every process and disk operation here is a test double.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'update-service.ps1')

function Get-CellanUpdateHealth([int]$Port) {
    if ($script:launched) { return 'CELLAN-UPDATE-OK resume' }
    return ''
}
function Get-Process([string]$Name, $ErrorAction) {
    if ($script:originalPort) {
        [pscustomobject]@{Path=$script:bin; Id=-42; HasExited=$false}
    }
}
function Get-CimInstance($ClassName,$Filter,$ErrorAction) {
    if ($Filter -ne 'ProcessId=-42'){throw 'Wrong service PID'}
    [pscustomobject]@{ExecutablePath=$script:bin; CommandLine=('"{0}" "--serve-updates={1}" --port={2}' -f $script:bin,$script:folder,$script:originalPort)}
}
function Copy-Item($LiteralPath,$Destination,[switch]$Force) { $script:staged=$true }
function Stop-Process([switch]$Force,$ErrorAction) { process {$script:stopped=$true} }
function Wait-Process($Timeout,$ErrorAction) { process {} }
function Move-CellanFileWithRetry { return $true }
function Remove-Item($LiteralPath,[switch]$Force,$ErrorAction) {}
function Start-Process($FilePath,$ArgumentList,$WorkingDirectory,$WindowStyle) {
    if ($FilePath -ne $script:bin -or $WindowStyle -ne 'Hidden') {throw 'Unexpected launch'}
    $script:launched = $ArgumentList -join ' '
}

$script:bin = Join-Path $PSScriptRoot 'mock server.exe'
$script:folder = Join-Path $PSScriptRoot 'mock files'
$errorsFound = @()
foreach ($script:originalPort in @(0,48768,48769)) {
    $script:stopped = $script:staged = $false
    $script:launched = ''
    $refused = $false
    try {
        Install-CellanUpdateService -SourceExe 'candidate' -ServerBin $script:bin -ServeDir $script:folder -Port 48768
    } catch {
        if ($_.Exception.Message -notlike '*port*') { throw }
        $refused = $true
    }
    if ($script:originalPort -eq 48769) {
        if (!$refused -or $script:staged -or $script:stopped -or $script:launched) {
            $errorsFound += 'Different port must be refused before replacing the only service'
        }
    } else {
        if ($refused -or !$script:staged -or $script:stopped -ne [bool]$script:originalPort) {
            throw 'Unexpected service transition'
        }
        if ($script:launched -cne ('"--serve-updates={0}" --port=48768' -f $script:folder)) {
            $errorsFound += "Space in directory was not protected in $script:launched"
        }
    }
    Write-Output "old=$script:originalPort refused=$refused staged=$script:staged stopped=$script:stopped command=$script:launched"
}
if ($errorsFound.Count) { throw ($errorsFound -join '; ') }
Write-Output 'PASS first launch, same-port restart and port change refusal'
