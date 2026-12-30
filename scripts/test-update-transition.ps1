#requires -Version 5.1
# Pure argument / process metadata tests and sandboxed file moves. No service is started.
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'update-service.ps1')
$errorsFound = @()
$folder = Join-Path ([IO.Path]::GetTempPath()) ("cellan transition " + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($folder)
try {
    $from = Join-Path $folder 'candidate.tmp'
    $to = Join-Path $folder 'installed.exe'
    [IO.File]::WriteAllText($from, 'new')
    [IO.File]::WriteAllText($to, 'old')
    $held = [IO.File]::Open($from, 'Open', 'Read', 'None')
    try {
        if (Move-CellanFileWithRetry $from $to 0) { throw 'locked source moved' }
        if (!(Test-Path -LiteralPath $to) -or [IO.File]::ReadAllText($to) -cne 'old') {
            $errorsFound += 'locked stage destroyed the previous service'
        }
    } finally { $held.Dispose() }
    if (!(Move-CellanFileWithRetry $from $to 1) -or [IO.File]::ReadAllText($to) -cne 'new') {
        throw 'retry failed'
    }
    try {
        $cmd = Get-CellanUpdateArguments $folder 12345
        if ($cmd -cne ('"--serve-updates=' + $folder + '" --port=12345')) { throw 'not a single argument' }
        if ((Get-CellanUpdateArguments ($folder + '\') 12345) -notlike '*\." --port=12345') { throw 'escaped closing quote' }
    } catch { $errorsFound += "serve path: $_" }
    try {
        Assert-CellanServicePort '"C:\Test Space\test.exe" "--serve-updates=C:\Test Space" --port=48768' 48768
        foreach ($command in @('test.exe --port=48768','test.exe --port=48768 --port=47777','test.exe')) {
            $rejected = $false
            try { Assert-CellanServicePort $command 47777 } catch { $rejected = $true }
            if (!$rejected) { throw "old source would stop: $command" }
        }
    } catch { $errorsFound += "port migration: $_" }
} finally {
    foreach ($item in $from, $to) { [IO.File]::Delete($item) }
    [IO.Directory]::Delete($folder)
}
if ($errorsFound.Count) { throw ($errorsFound -join '; ') }
Write-Output 'PASS locked stage, service arguments, port migration'
