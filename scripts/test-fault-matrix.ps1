param(
    [ValidateSet('07','17','29')]
    [string[]]$Clients = @('07','17','29')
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
$failed = @()
foreach ($n in $Clients) {
    $name = "document_tests::fault_matrix_tests::faults_$n"
    $stdout = Join-Path $out.FullName "$n.out"
    $stderr = Join-Path $out.FullName "$n.log"
    # Windows PowerShell's Start-Process -PassThru can lose the exit code
    # when waiting with a timeout. Own the process and drain both pipes.
    $info = [System.Diagnostics.ProcessStartInfo]::new($exe[0], "--exact $name --nocapture --test-threads=1")
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = $info.StandardErrorEncoding = [Text.Encoding]::UTF8
    $p = [System.Diagnostics.Process]::Start($info)
    try {
        $output = $p.StandardOutput.ReadToEndAsync()
        $errors = $p.StandardError.ReadToEndAsync()
        $timedOut = !$p.WaitForExit(240000)
        if ($timedOut) {
            $p.Kill()
            $p.WaitForExit()
            Write-Warning "$name timed out"
        }
        $code = $p.ExitCode
        [IO.File]::WriteAllText($stdout, $output.Result)
        [IO.File]::WriteAllText($stderr, $errors.Result)
    } finally {
        $p.Dispose()
    }
    Get-Content -LiteralPath $stderr -Encoding UTF8 | Select-String 'MATRIX|panicked|timeout at|dirty=|failed|assertion|mismatch'
    Get-Content -LiteralPath $stdout -Encoding UTF8
    if ($timedOut -or $code -ne 0 -or !(Select-String -LiteralPath $stdout -SimpleMatch "test $name ... ok" -Quiet)) {
        $failed += $n
    }
}
if ($failed.Count) { throw "Failed client counts: $($failed -join ', ')" }
