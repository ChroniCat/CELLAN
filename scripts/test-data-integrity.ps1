# This gate is also callable on its own. It does not sign or publish a build.
param(
    [switch]$ValidateManifestsOnly,
    # Optional file of "<targetKey>\t<fullTestName>" lines already verified in the current Gate run.
    [string]$AlreadyVerifiedFile = "",
    # Optional JSON map of "<targetKey>" -> "<compiledTestExePath>" from the caller's single prebuild.
    [string]$PrebuiltTargetsJson = ""
)
$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "performance-report.ps1")
Ensure-CellanCargoPath
$repo = Split-Path -Parent $PSScriptRoot
$prior = @{}
$prior["CARGO_TARGET_DIR"] = [Environment]::GetEnvironmentVariable("CARGO_TARGET_DIR", "Process")
$targetRoot = Resolve-CellanVerifyTargetDir $repo
$runDir = Join-Path $targetRoot ("data-integrity-" + [guid]::NewGuid().ToString("N"))
Push-Location $repo
try {
    [void][IO.Directory]::CreateDirectory($targetRoot)
    [Environment]::SetEnvironmentVariable("CARGO_TARGET_DIR", $targetRoot, "Process")
    foreach ($key in @("LOCALAPPDATA", "TEMP", "TMP")) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, "Process")
        $dir = Join-Path $runDir $key
        [void][IO.Directory]::CreateDirectory($dir)
        [Environment]::SetEnvironmentVariable($key, $dir, "Process")
    }
    # Always exercise the small correctness fixture here. Timed workloads run separately.
    foreach ($key in @('CELLAN_SHARED_ON','CELLAN_SHARED_BOOKS','CELLAN_SHARED_ROWS','CELLAN_SHARED_ROUNDS','CELLAN_SHARED_SECONDS',
                       'CELLAN_SHARED_WIDE_BOOKS','CELLAN_SHARED_WIDE_ROWS','CELLAN_SHARED_WIDE_ROUNDS',
                       'CELLAN_SHARED_FIVE_BOOKS','CELLAN_SHARED_FIVE_ROWS','CELLAN_SHARED_FIVE_ROUNDS',
                       'CELLAN_SHARED_JOIN_LIMIT_MS','CELLAN_SHARED_LIVE_P95_MS','CELLAN_SHARED_RESOURCES',
                       'CELLAN_CYCLE_ROWS','CELLAN_CYCLE_COUNT')) {
        $prior[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
        # PowerShell 7 can bind $null to an empty string, which is not a valid integer setting.
        Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
    }
    $cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (-not (Test-Path -LiteralPath $cargo)) { $cargo = "cargo" }

    function Resolve-IntegrityTargetArgs([string]$TargetKey) {
        if ($TargetKey -ceq 'core-lib') {
            return @('-p', 'sheetcore', '--lib')
        }
        if ($TargetKey -ceq 'app-bin') {
            return @('-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app')
        }
        if ($TargetKey -ceq 'epaint-lib') {
            return @('-p', 'epaint', '--lib')
        }
        if ($TargetKey -cmatch '^core-test:([a-zA-Z0-9_-]+)$') {
            return @('-p', 'sheetcore', '--test', $Matches[1])
        }
        throw "Unsupported integrity manifest target '$TargetKey' (expected core-lib, core-test:<name>, app-bin, or epaint-lib)"
    }

    function Test-TargetRunsSerial([string]$TargetKey) {
        # app-bin tests share process-global theme/clipboard/env state; pure sheetcore & epaint run in parallel.
        return ($TargetKey -ceq 'app-bin')
    }

    function Parse-IntegrityManifestLines([string[]]$Lines, [string]$Source) {
        $entries = New-Object 'System.Collections.Generic.List[object]'
        for ($i = 0; $i -lt $Lines.Count; $i++) {
            $raw = [string]$Lines[$i]
            if ($i -eq 0 -and $raw.Length -gt 0 -and $raw[0] -eq [char]0xFEFF) {
                $raw = $raw.Substring(1)
            }
            $trimmed = $raw.Trim()
            if ($trimmed.Length -eq 0 -or $trimmed.StartsWith('#')) {
                continue
            }
            $parts = @($trimmed -split '\s+')
            if ($parts.Count -lt 2 -or ($parts.Count -gt 2 -and -not $parts[2].StartsWith('#'))) {
                throw "Malformed integrity manifest line at ${Source}:$($i + 1): expected '<target> <full_test_name>'"
            }
            $targetKey = $parts[0]
            $testName = $parts[1]
            [void](Resolve-IntegrityTargetArgs $targetKey)
            if ($testName -cnotmatch '^[a-zA-Z0-9_:]+$') {
                throw "Invalid test name '$testName' at ${Source}:$($i + 1)"
            }
            $entries.Add([pscustomobject]@{
                Target = $targetKey
                Name   = $testName
                Line   = $i + 1
            })
        }
        return $entries
    }

    $inventory = [System.Collections.Specialized.OrderedDictionary]::new([System.StringComparer]::Ordinal)
    $registeredNames = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)

    function Add-IntegrityTest([string]$TargetKey, [string]$TestName, [string]$Source) {
        [void](Resolve-IntegrityTargetArgs $TargetKey)
        if ($TestName -cnotmatch '^[a-zA-Z0-9_:]+$') {
            throw "Invalid test name '$TestName' in $Source"
        }
        if (-not $registeredNames.Add($TestName)) {
            throw "Duplicate required test '$TestName' in $Source"
        }
        if (-not $inventory.Contains($TargetKey)) {
            $inventory[$TargetKey] = New-Object 'System.Collections.Generic.List[string]'
        }
        $inventory[$TargetKey].Add($TestName)
    }

    # Load all domain manifests from scripts/integrity-manifests/*.txt (single source of truth).
    $manifestDir = Join-Path $PSScriptRoot 'integrity-manifests'
    $manifestFiles = @()
    if (Test-Path -LiteralPath $manifestDir) {
        $manifestFiles = @(Get-ChildItem -LiteralPath $manifestDir -Filter '*.txt' -File | Sort-Object { $_.Name })
        foreach ($mf in $manifestFiles) {
            $relManifest = 'scripts/integrity-manifests/' + $mf.Name
            $lines = @([System.IO.File]::ReadAllLines($mf.FullName, [System.Text.Encoding]::UTF8))
            foreach ($entry in (Parse-IntegrityManifestLines -Lines $lines -Source $relManifest)) {
                Add-IntegrityTest -TargetKey $entry.Target -TestName $entry.Name -Source "${relManifest}:$($entry.Line)"
            }
        }
    }
    if ($registeredNames.Count -eq 0) {
        throw "Empty data integrity manifest directory: $manifestDir"
    }

    function Assert-NoRegressionsRemoved([System.Collections.Generic.HashSet[string]]$PresentNames) {
        if (-not $env:CELLAN_ARCH_DIFF_BASE) { return }
        if ($env:CELLAN_ARCH_DIFF_BASE -notmatch '^[0-9a-f]{40}$') { throw "Invalid admission base" }
        $prevNames = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
        $previous = (& git show "${env:CELLAN_ARCH_DIFF_BASE}:scripts/test-data-integrity.ps1") -join "`n"
        if ($LASTEXITCODE) { throw "Cannot load required tests from the admission base" }
        foreach ($m in [regex]::Matches($previous, '(?m)^\s*"([a-zA-Z0-9_:]+)"[,\)]?\s*$')) {
            [void]$prevNames.Add($m.Groups[1].Value)
        }
        $prevManifestFiles = @(& git ls-tree -r --name-only $env:CELLAN_ARCH_DIFF_BASE -- scripts/integrity-manifests 2>$null | Where-Object { $_ -like '*.txt' })
        if ($LASTEXITCODE -eq 0) {
            foreach ($mf in $prevManifestFiles) {
                $mfLines = @(& git show "${env:CELLAN_ARCH_DIFF_BASE}:$mf")
                if ($LASTEXITCODE) { throw "Cannot load required manifest $mf from the admission base" }
                foreach ($entry in (Parse-IntegrityManifestLines -Lines $mfLines -Source "${env:CELLAN_ARCH_DIFF_BASE}:$mf")) {
                    [void]$prevNames.Add($entry.Name)
                }
            }
        }
        if ($prevNames.Count -lt 186) { throw "Incomplete M5 regression inventory ($($prevNames.Count))" }
        foreach ($name in $prevNames) {
            if (!$PresentNames.Contains($name)) { throw "Required regression removed: $name" }
        }
    }

    $corePrebuildTests = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    foreach ($targetKey in $inventory.Keys) {
        if ($targetKey -cmatch '^core-test:([a-zA-Z0-9_-]+)$') {
            [void]$corePrebuildTests.Add($Matches[1])
        }
    }

    if ($ValidateManifestsOnly) {
        Assert-NoRegressionsRemoved -PresentNames $registeredNames
        Write-Host ("[gate-dry-run] Validated {0} targets, {1} prebuild core integration targets, {2} manifest files, {3} unique required tests." -f `
            $inventory.Count, $corePrebuildTests.Count, $manifestFiles.Count, $registeredNames.Count)
        return
    }

    # Load optional pre-verified tests passed by arch-baseline.ps1 -Mode Gate so tests that just passed
    # on the same compiled binaries in this Gate run are not executed twice.
    $alreadyVerifiedByTarget = @{}
    if (-not [string]::IsNullOrWhiteSpace($AlreadyVerifiedFile) -and (Test-Path -LiteralPath $AlreadyVerifiedFile)) {
        foreach ($line in [System.IO.File]::ReadAllLines($AlreadyVerifiedFile, [System.Text.Encoding]::UTF8)) {
            if ([string]::IsNullOrWhiteSpace($line)) { continue }
            $parts = $line -split "`t", 2
            if ($parts.Count -ne 2) { continue }
            $tk = $parts[0].Trim()
            $tn = $parts[1].Trim()
            if (-not $alreadyVerifiedByTarget.ContainsKey($tk)) {
                $alreadyVerifiedByTarget[$tk] = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
            }
            [void]$alreadyVerifiedByTarget[$tk].Add($tn)
        }
    }

    # Load optional pre-built target executables passed by arch-baseline.ps1 -Mode Gate.
    # Each entry maps targetKey -> @{ exe = <path>; dir = <manifest_dir> } (or legacy string path).
    $targetExecutables = @{}
    if (-not [string]::IsNullOrWhiteSpace($PrebuiltTargetsJson) -and (Test-Path -LiteralPath $PrebuiltTargetsJson)) {
        $prebuiltObj = Get-Content -LiteralPath $PrebuiltTargetsJson -Raw -Encoding UTF8 | ConvertFrom-Json
        foreach ($prop in $prebuiltObj.PSObject.Properties) {
            if ($prop.Value -is [string]) {
                if ($prop.Value -and (Test-Path -LiteralPath $prop.Value)) {
                    $targetExecutables[$prop.Name] = @{ exe = $prop.Value; dir = $repo }
                }
            } elseif ($null -ne $prop.Value -and $prop.Value.exe -and (Test-Path -LiteralPath ([string]$prop.Value.exe))) {
                $targetExecutables[$prop.Name] = @{
                    exe = [string]$prop.Value.exe
                    dir = if ($prop.Value.dir) { [string]$prop.Value.dir } else { $repo }
                }
            }
        }
    }

    function Build-TargetExecutables([string[]]$CargoArgs) {
        $found = @{}
        $jsonLines = @(& $cargo @CargoArgs --no-run --message-format=json)
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to pre-compile data integrity targets ($LASTEXITCODE): cargo $($CargoArgs -join ' ')"
        }
        foreach ($rawLine in $jsonLines) {
            $s = [string]$rawLine
            if (-not $s.StartsWith('{')) { continue }
            try { $msg = $s | ConvertFrom-Json } catch { continue }
            if ($msg.reason -cne 'compiler-artifact' -or -not $msg.executable -or -not $msg.profile.test) { continue }
            $pkgName = [string]$msg.target.name
            $kinds = @($msg.target.kind)
            $manifestDir = if ($msg.manifest_path) { Split-Path -Parent ([string]$msg.manifest_path) } else { $repo }
            $info = @{ exe = [string]$msg.executable; dir = $manifestDir }
            if ($kinds -contains 'lib' -and $pkgName -ceq 'sheetcore') {
                $found['core-lib'] = $info
            } elseif ($kinds -contains 'lib' -and $pkgName -ceq 'epaint') {
                $found['epaint-lib'] = $info
            } elseif ($kinds -contains 'bin' -and $pkgName -ceq 'app') {
                $found['app-bin'] = $info
            } elseif ($kinds -contains 'test') {
                $found["core-test:$pkgName"] = $info
            }
        }
        return $found
    }

    $verifiedNames = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $dedupCount = 0

    function Test-AlreadyVerified([string]$TargetKey, [string]$RequiredName) {
        if (-not $alreadyVerifiedByTarget.ContainsKey($TargetKey)) { return $false }
        $set = $alreadyVerifiedByTarget[$TargetKey]
        if ($set.Contains($RequiredName)) { return $true }
        $suffix = "::" + $RequiredName
        $matches = 0
        foreach ($full in $set) {
            if ($full.EndsWith($suffix, [System.StringComparison]::Ordinal)) {
                $matches++
            }
        }
        return ($matches -eq 1)
    }

    # Partition each target into already-verified vs remaining-to-run before compiling missing targets.
    $pendingByTarget = [System.Collections.Specialized.OrderedDictionary]::new([System.StringComparer]::Ordinal)
    foreach ($targetKey in $inventory.Keys) {
        $rem = New-Object 'System.Collections.Generic.List[string]'
        foreach ($name in $inventory[$targetKey]) {
            if (Test-AlreadyVerified -TargetKey $targetKey -RequiredName $name) {
                if (!$verifiedNames.Add($name)) { throw "Duplicate required test: $name" }
                $dedupCount++
            } else {
                $rem.Add($name)
            }
        }
        if ($rem.Count -gt 0) {
            $pendingByTarget[$targetKey] = $rem
        }
    }

    # Pre-compile any sheetcore / app / epaint targets that still have pending tests and weren't prebuilt by caller.
    $missingCoreArgs = New-Object 'System.Collections.Generic.List[string]'
    foreach ($tk in $pendingByTarget.Keys) {
        if ($targetExecutables.ContainsKey($tk)) { continue }
        if ($tk -ceq 'core-lib') {
            $missingCoreArgs.Add('--lib')
        } elseif ($tk -cmatch '^core-test:([a-zA-Z0-9_-]+)$') {
            $missingCoreArgs.Add('--test')
            $missingCoreArgs.Add($Matches[1])
        }
    }
    if ($missingCoreArgs.Count -gt 0) {
        $coreBuild = @('test', '--locked', '--offline', '-p', 'sheetcore') + $missingCoreArgs.ToArray()
        foreach ($kv in (Build-TargetExecutables -CargoArgs $coreBuild).GetEnumerator()) {
            $targetExecutables[$kv.Key] = $kv.Value
        }
    }
    if ($pendingByTarget.Contains('app-bin') -and -not $targetExecutables.ContainsKey('app-bin')) {
        $appBuild = @('test', '--locked', '--offline', '-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app')
        foreach ($kv in (Build-TargetExecutables -CargoArgs $appBuild).GetEnumerator()) {
            $targetExecutables[$kv.Key] = $kv.Value
        }
    }
    if ($pendingByTarget.Contains('epaint-lib') -and -not $targetExecutables.ContainsKey('epaint-lib')) {
        $epBuild = @('test', '--locked', '--offline', '-p', 'epaint', '--lib')
        foreach ($kv in (Build-TargetExecutables -CargoArgs $epBuild).GetEnumerator()) {
            $targetExecutables[$kv.Key] = $kv.Value
        }
    }

    function Invoke-RequiredBatch([string]$TargetKey, [string[]]$Names) {
        $entry = $targetExecutables[$TargetKey]
        if (-not $entry -or -not $entry.exe -or -not (Test-Path -LiteralPath $entry.exe)) {
            throw "Missing compiled test binary for $TargetKey"
        }
        $runArgs = New-Object 'System.Collections.Generic.List[string]'
        if (Test-TargetRunsSerial $TargetKey) {
            $runArgs.Add('--test-threads=1')
        }
        foreach ($n in $Names) { $runArgs.Add($n) }
        # Run compiled test binary directly in its crate manifest directory (matching Cargo runtime semantics)
        # to avoid repeated Cargo fingerprint & lock overhead.
        $prevManifestDir = [Environment]::GetEnvironmentVariable('CARGO_MANIFEST_DIR', 'Process')
        Push-Location -LiteralPath $entry.dir
        try {
            [Environment]::SetEnvironmentVariable('CARGO_MANIFEST_DIR', $entry.dir, 'Process')
            $output = @(& $entry.exe @($runArgs.ToArray()))
            $exitCode = $LASTEXITCODE
        } finally {
            Pop-Location
            if ($null -eq $prevManifestDir) {
                Remove-Item -LiteralPath 'Env:CARGO_MANIFEST_DIR' -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable('CARGO_MANIFEST_DIR', $prevManifestDir, 'Process')
            }
        }
        $output | ForEach-Object { Write-Host $_ }
        if ($exitCode -ne 0) { throw "Data integrity tests failed ($exitCode) for $TargetKey" }
        # Substring filters may select an additional ignored test alongside a passing one.
        # This gate has no optional probes. Require the libtest summary as well as each name.
        $summaries = @($output -cmatch '^test result: ok\. \d+ passed; 0 failed; 0 ignored;')
        if ($summaries.Count -ne 1 -or ($output -cmatch '^test \S+ \.\.\. ignored(?:,.*)?$')) {
            throw "Missing summary or ignored data integrity tests for $TargetKey"
        }
        foreach ($name in $Names) {
            $pattern = "^test (?:\S+::)?" + [regex]::Escape($name) + " \.\.\. ok$"
            if (@($output -cmatch $pattern).Count -ne 1) { throw "Expected exactly one passing data integrity test: $name" }
            if (!$verifiedNames.Add($name)) { throw "Duplicate required test: $name" }
        }
    }

    function Invoke-RequiredTests([string]$TargetKey, [string[]]$Names) {
        # Windows limits a process command line to 32,767 UTF-16 code units.
        if (!$Names.Count) { return }
        $start = 0
        $length = 0
        for ($i = 0; $i -lt $Names.Count; $i++) {
            $size = $Names[$i].Length + 3
            if ($length + $size -gt 24000 -and $i -gt $start) {
                Invoke-RequiredBatch -TargetKey $TargetKey -Names $Names[$start..($i - 1)]
                $start = $i
                $length = 0
            }
            $length += $size
        }
        Invoke-RequiredBatch -TargetKey $TargetKey -Names $Names[$start..($Names.Count - 1)]
    }

    foreach ($targetKey in $pendingByTarget.Keys) {
        Invoke-RequiredTests -TargetKey $targetKey -Names @($pendingByTarget[$targetKey].ToArray())
    }

    # Preserve individual assertions, even if an unrelated test was added in
    # the same commit. Check the tests actually executed or verified in this run.
    Assert-NoRegressionsRemoved -PresentNames $verifiedNames
    if ($dedupCount -gt 0) {
        Write-Host "[gate-dedup] Reused $dedupCount tests already verified by Gate suites in this run."
    }
    Write-Host "[gate] All required data integrity regressions passed ($($verifiedNames.Count) unique names, $($verifiedNames.Count - $dedupCount) executed here)."
} finally {
    foreach ($key in $prior.Keys) {
        if ($null -eq $prior[$key]) {
            Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($key, $prior[$key], 'Process')
        }
    }
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($runDir))) -eq $targetRoot -and (Test-Path -LiteralPath $runDir)) {
        Remove-Item -LiteralPath $runDir -Recurse -Force
    }
    Pop-Location
}
