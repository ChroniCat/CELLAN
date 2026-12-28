function Test-CellanPgoCompilerPath([string]$Path) {
    # Cargo splits RUSTFLAGS on whitespace, including profile-generate and profile-use paths.
    return $Path -notmatch '\s'
}

function Test-ValidLlvmProfdata([string]$Candidate) {
    if ([string]::IsNullOrWhiteSpace($Candidate) -or -not (Test-Path -LiteralPath $Candidate)) {
        return $false
    }
    $resolved = (Resolve-Path -LiteralPath $Candidate).Path
    if (!(Test-CellanPgoCompilerPath $resolved)) {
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

# Shared by collection and publishing. A raw stream, a merged profile and a
# completed training run are distinct. Only the last has a checked receipt.
function Get-CellanPgoCompiler {
    $version = @(& rustc -vV)
    if ($LASTEXITCODE -or $version -cnotcontains 'host: x86_64-pc-windows-msvc') {
        throw 'PGO requires the Windows x86_64 MSVC toolchain'
    }
    return $version -join [char]10
}

function Get-CellanPgoPlan([bool]$Core, [bool]$App, [string]$Filter) {
    if (!$Core -and !$App) { throw 'At least one training workload is required' }
    if ($Filter -and (!$Core -or [string]::IsNullOrWhiteSpace($Filter))) { throw 'Invalid core filter' }
    if ($Core) { 'wave' }
    if ($App -or !$Filter) { 'fixture' }
    if ($App) { 'app' }
}

function Get-CellanPgoWaveNames {
    # M0 and the extended measurements already name the core wave cases.
    # The app_* series belong to the separate client benchmark.
    $metrics = @(Get-CellanRequiredMetricNames -WaveOnly) + @(Get-CellanExtendedMetricNames)
    $metrics | Where-Object { $_ -cnotlike 'app_*' } |
        ForEach-Object { $_.Split('.')[0] } | Sort-Object -Unique
}

function Assert-CellanPgoCases([array]$Selected, [array]$Measured, [string]$Filter) {
    # Apply the same case-sensitive substring filter as perf_wave_bench --list.
    # Matching lists alone cannot detect a case omitted by both stages.
    $required = @(Get-CellanPgoWaveNames | Where-Object { !$Filter -or $_.Contains($Filter) })
    if ($Selected.Count -ne $required.Count) { throw 'Incomplete core workload' }
    $names = @{}
    foreach ($name in $Selected) {
        if ($name -isnot [string] -or $name -cnotmatch '^[a-z][a-z0-9_]*$' -or
            $required -cnotcontains $name) { throw 'Invalid benchmark selection' }
        $names.Add($name,$true)
    }
    if (!$names.Count -or $Measured.Count -ne $names.Count) { throw 'Incomplete benchmark selection' }
    foreach ($name in $Measured) {
        if ($name -isnot [string] -or $names.Keys -cnotcontains $name) { throw 'Unexpected or duplicate benchmark' }
        $names.Remove($name)
    }
}

function Assert-CellanPgoProfile([string]$Path, $Record, [string]$Commit, [string]$Compiler, [switch]$Automatic) {
    Set-StrictMode -Version 3
    if ($Record.schema -ne 1 -or $Record.complete -isnot [bool] -or !$Record.complete -or
        $Record.run -cnotmatch '^[0-9a-f]{32}$' -or $Record.commit -cne $Commit -or $Record.compiler -cne $Compiler -or
        $Record.target -cne 'x86_64-pc-windows-msvc/x86-64-v3/crt-static' -or
        $Record.core -isnot [bool] -or $Record.app -isnot [bool] -or $Record.filter -isnot [string]) {
        throw 'Incomplete PGO run or incompatible candidate, target or compiler'
    }
    if ($Automatic -and (!$Record.core -or !$Record.app -or $Record.filter)) {
        throw 'Scoped training requires an explicit profile'
    }
    $expected = @(Get-CellanPgoPlan $Record.core $Record.app $Record.filter)
    if ($Record.steps -isnot [array] -or $Record.steps.Count -ne $expected.Count) { throw 'Incomplete PGO phases' }
    for ($i=0; $i -lt $expected.Count; $i++) {
        $step = $Record.steps[$i]
        $phase = $expected[$i]
        if ($step.name -cne $phase -or $step.files -isnot [array] -or !$step.files.Count) { throw "Missing PGO workload $phase" }
        $paths = @{}
        foreach ($file in $step.files) {
            if ($file -isnot [string] -or $file -cnotmatch "^$($Record.run)/$phase/[\w.-]+\.profraw$") {
                throw "Wrong PGO source for $phase"
            }
            $paths.Add($file,$true)
        }
        switch ($phase) {
            'wave' {
                Assert-CellanPgoCases $step.selected $step.measured $Record.filter
            }
            'fixture' {
                if ($step.kind -cne 'mixed' -or $step.cells -ne 100000 -or $step.bytes -le 0 -or
                    $step.sha256 -cnotmatch '^[a-f0-9]{64}$') { throw 'Invalid training input' }
            }
            'app' {
                if ($step.frames -ne 120 -or $step.input -cne $Record.steps[$i-1].sha256) { throw 'Wrong app workload' }
            }
        }
    }
    if (!(Test-ValidLlvmProfdata $Path) -or (Get-CellanFileSha256 $Path) -cne $Record.sha256) {
        throw 'Missing, replaced or invalid PGO artifact'
    }
}

function Get-CellanPgoStore([string]$Repo, [string]$Commit) {
    return Join-Path (Get-CellanPerformanceRoot $Repo) ".worktrees\.release-cache\pgo\$Commit"
}

function Resolve-CellanPgoProfile {
    [CmdletBinding()]
    param([string]$Repo, [string]$Commit, [string]$Explicit)
    $store = Get-CellanPgoStore $Repo $Commit
    $candidates = @(
        if ($Explicit) { $Explicit }
        else {
            if ($env:CELLAN_PGO_PROFDATA) { $env:CELLAN_PGO_PROFDATA }
            if (Test-Path -LiteralPath $store -PathType Container) {
                Get-ChildItem -LiteralPath $store -Directory | Sort-Object LastWriteTimeUtc -Descending |
                    ForEach-Object { Join-Path $_.FullName 'cellan.profdata' } |
                    Where-Object { Test-Path -LiteralPath "$_.json" -PathType Leaf }
            }
        }
    )
    if (!$candidates.Count) { return }
    $compiler = Get-CellanPgoCompiler
    foreach ($candidate in $candidates) {
        try {
            $path = (Resolve-Path -LiteralPath $candidate -ErrorAction Stop).ProviderPath
            $receipt = [IO.File]::ReadAllText("$path.json") | ConvertFrom-Json -ErrorAction Stop
            Assert-CellanPgoProfile $path $receipt $Commit $compiler -Automatic:(!$Explicit)
            return [pscustomobject]@{path=$path;sha256=$receipt.sha256;automatic=(!$Explicit)}
        } catch {
            if ($Explicit) { throw }
            Write-Warning "[pgo] Ignoring unusable training result: $($_.Exception.Message)"
        }
    }
}
