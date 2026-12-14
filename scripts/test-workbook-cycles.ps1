# Test-only. One warm-up followed by repeated three-XLSX cycles in one process.
[CmdletBinding()]
param(
    [ValidateRange(2,250000)][int]$Rows = 16384,
    [ValidateRange(1,100)][int]$Cycles = 3
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
. (Join-Path $PSScriptRoot 'performance-report.ps1')
Ensure-CellanCargoPath
$repo = Split-Path -Parent $PSScriptRoot
$prior = @{}
Push-Location -LiteralPath $repo
try {
    $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (!(Test-Path -LiteralPath $cargo)) { $cargo = 'cargo.exe' }
    $prior['CARGO_TARGET_DIR'] = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
    $target = Resolve-CellanVerifyTargetDir $repo
    [void][IO.Directory]::CreateDirectory($target)
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $target, 'Process')
    $run = Join-Path $target ('workbook-cycles-' + [guid]::NewGuid().ToString('N'))
    $tmp = Join-Path $run 'tmp'
    $profilePath = Join-Path $run 'profile'
    [void][IO.Directory]::CreateDirectory($tmp)
    [void][IO.Directory]::CreateDirectory($profilePath)
    $vars = @{
        TEMP = $tmp
        TMP = $tmp
        LOCALAPPDATA = $profilePath
        CELLAN_CYCLE_ROWS = $Rows
        CELLAN_CYCLE_COUNT = $Cycles
    }
    foreach ($key in $vars.Keys) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        [Environment]::SetEnvironmentVariable($key, [string]$vars[$key], 'Process')
    }

    $name = 'grid_render_cache::workbook_cycle_tests::reopen_three_xlsx_releases_documents_after_each_cycle'
    $log = Join-Path $run 'cycles.log'
    $diagnostics = Join-Path $run 'diagnostics.log'
    Write-Host "Workbook cycle logs in $run"
    $savedAction = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $cargo test --locked --offline -p app --no-default-features --features glow --bin app -- --test-threads=1 --nocapture --exact $name 2> $diagnostics |
            Tee-Object -FilePath $log -ErrorAction Stop
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $savedAction
    }
    if ($code -ne 0) {
        Get-Content -LiteralPath $diagnostics -Tail 24 | Out-Host
        throw "Workbook cycle test failed ($code)"
    }
    $lines = Get-Content -LiteralPath $log
    if (@($lines -cmatch '^test result: ok\. 1 passed; 0 failed; 0 ignored;').Count -ne 1 -or
        @($lines -cmatch ('^test ' + [regex]::Escape($name) + ' \.\.\.')).Count -ne 1) {
        throw "Expected exactly one passing test for $name"
    }
    $points = @(foreach ($line in $lines) {
        if ($line -cmatch 'WORKBOOK_CYCLE (.+)$') { $Matches[1] | ConvertFrom-Json }
    })
    if ($points.Count -ne (1 + $Cycles)) { throw 'Missing or repeated cycle samples' }
    $fields = @('rss_bytes','private_bytes','threads','handles')
    for ($i = 0; $i -lt $points.Count; $i++) {
        $point = $points[$i]
        foreach ($key in @('cycle','rows','closed','calc_queued','calc_running','silent_snapshots',
                            'open_ms','close_ms','drain_ms','disposed_batches','large_disposals_queued')) {
            $n = $point.$key
            if (($n -isnot [long] -and $n -isnot [int]) -or $n -lt 0) { throw "Invalid $key in cycle $i" }
        }
        if ($i -gt 0 -and $point.disposed_batches -lt $points[$i-1].disposed_batches) {
            throw "Disposal count decreased in cycle $i"
        }
        if ($point.cycle -ne $i -or $point.rows -ne $Rows -or $point.closed -ne 3 -or
            $point.calc_queued -ne 0 -or $point.calc_running -ne 0 -or $point.silent_snapshots -ne 0) {
            throw "Unexpected workbook state in cycle $i"
        }
        foreach ($field in $fields) {
            $n = $point.resources.$field
            if (($n -isnot [long] -and $n -isnot [int]) -or $n -lt 1) { throw "Invalid $field in cycle $i" }
        }
    }
    $summary = [ordered]@{}
    foreach ($field in $fields) {
        $baseline = $points[0].resources.$field
        $last = $points[-1].resources.$field
        $peak = $baseline
        foreach ($point in $points) {
            if ($point.resources.$field -gt $peak) { $peak = $point.resources.$field }
        }
        $summary[$field] = [ordered]@{
            initial = $baseline; last = $last; peak = $peak; delta = $last - $baseline
        }
    }
    $report = [ordered]@{
        schema_version = 1; test = $name; rows = $Rows; cycles = $Cycles; warmup_cycles = 1
        samples = $points; summary = $summary
    }
    $path = Join-Path $run 'results.json'
    [IO.File]::WriteAllText($path, ($report | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
    Write-Host "Workbook cycle report in $path"
} finally {
    foreach ($key in $prior.Keys) {
        if ($null -eq $prior[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $prior[$key], 'Process')
        }
    }
    Pop-Location
}
