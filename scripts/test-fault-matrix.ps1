param(
    [ValidateSet('07','17','29')]
    [string[]]$Clients = @('07','17','29'),
    [ValidateRange(1, 100)]
    [int]$Repeat = 1
)
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
# Use cargo's executable from this build, never a wildcard match from target/.
$build = & cargo test --locked --offline -p app --no-default-features --features glow --bin app --no-run --message-format=json
if ($LASTEXITCODE) {
    $build | ForEach-Object { ($_ | ConvertFrom-Json).message.rendered }
    throw 'Build failed'
}
$exe = @($build | ForEach-Object { $_ | ConvertFrom-Json } | Where-Object {
    $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'app' -and $_.profile.test -and $_.executable
} | ForEach-Object { $_.executable })
if ($exe.Count -ne 1) { throw 'Expected exactly one app test binary' }
$out = New-Item -ItemType Directory -Path ("target/fault-matrix-" + [guid]::NewGuid().ToString('N'))
Write-Host "Evidence: $($out.FullName)"
$summary = Join-Path $out.FullName 'results.csv'
$failed = @()
function Invoke-MatrixCase([string]$n, [int]$round) {
    $key = if ($Repeat -gt 1) { '{0:D3}-{1}' -f $round, $n } else { $n }
    $name = "document_tests::fault_matrix_tests::faults_$n"
    $stdout = Join-Path $out.FullName "$key.out"
    $stderr = Join-Path $out.FullName "$key.log"
    # Windows PowerShell's Start-Process -PassThru can lose the exit code
    # when waiting with a timeout. Own the process and drain both pipes.
    $info = [System.Diagnostics.ProcessStartInfo]::new($exe[0], "--exact $name --nocapture --test-threads=1")
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $info.StandardErrorEncoding = [Text.Encoding]::UTF8
    $timer = [System.Diagnostics.Stopwatch]::StartNew()
    $p = [System.Diagnostics.Process]::Start($info)
    try {
        $processId = $p.Id
        $output = $p.StandardOutput.ReadToEndAsync()
        $errors = $p.StandardError.ReadToEndAsync()
        $timedOut = !$p.WaitForExit(240000)
        if ($timedOut) {
            $p.Kill()
            $p.WaitForExit()
            Write-Warning "$name timed out"
        }
        $code = $p.ExitCode
        $timer.Stop()
        [IO.File]::WriteAllText($stdout, $output.Result)
        [IO.File]::WriteAllText($stderr, $errors.Result)
    } finally {
        $p.Dispose()
    }
    # libtest can report success while a process is still tearing down.
    # Persist each result immediately, including failures after the last assertion.
    $assertions = (Select-String -LiteralPath $stdout -SimpleMatch "test $name ... ok" -Quiet) -and
        (Select-String -LiteralPath $stdout -SimpleMatch 'test result: ok. 1 passed; 0 failed' -Quiet)
    $status = if ($timedOut) { 'timeout' }
        elseif ($code -ne 0 -and $assertions) { 'exit_after_pass' }
        elseif ($code -ne 0 -or !$assertions) { 'failed' }
        else { 'passed' }
    $hex = '0x{0:X8}' -f $code
    [pscustomobject]@{
        Round = $round
        Clients = $n
        ProcessId = $processId
        AssertionsPassed = $assertions
        ExitCode = $code
        ExitHex = $hex
        Status = $status
        ProcessMs = $timer.ElapsedMilliseconds
        Log = "$key.log"
    } | Export-Csv -LiteralPath $summary -NoTypeInformation -Encoding UTF8 -Append
    Get-Content -LiteralPath $stderr -Encoding UTF8 | Select-String 'MATRIX|panicked|timeout at|dirty=|failed|assertion|mismatch' | Out-Host
    Get-Content -LiteralPath $stdout -Encoding UTF8 | Out-Host
    Write-Host "MATRIX case=$key pid=$processId exit=$hex status=$status"
    if ($status -ne 'passed') { return "$key ($status $hex)" }
}
for ($round = 1; $round -le $Repeat; $round++) {
    foreach ($n in ($Clients | Select-Object -Unique)) {
        $failed += @(Invoke-MatrixCase $n $round)
    }
}
if ($failed.Count) { throw "Failed cases: $($failed -join ', ')" }
