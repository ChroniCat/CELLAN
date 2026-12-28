param(
    [ValidateSet("Metrics", "Fast", "Gate", "Perf", "All", "Release")]
    [string]$Mode = "Gate",
    [string]$DiffBase = "",
    [string[]]$RelatedTests = @(),
    [string]$WorktreePath = "",
    [string]$OutJson = "",
    [string]$CompareJson = "",
    [double]$PerfTimeWarnPct = 10.0,
    [double]$PerfMemWarnPct = 15.0,
    [double]$PerfMinMs = 1.0,
    [switch]$SkipAppPerf,
    [switch]$FailOnRegression,
    # Use [profile.release] fat LTO for perf benchmarks & regressions (default uses lto=off/codegen-32 to match test-performance.ps1).
    [switch]$FatLtoPerf,
    # Reuse an optimized test harness for targeted performance work.
    [ValidateSet("test", "bench")]
    [string]$FastProfile = "test"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($WorktreePath)) {
    $WorktreePath = Split-Path -Parent $PSScriptRoot
}
$WorktreePath = (Resolve-Path -LiteralPath $WorktreePath).Path

. (Join-Path $PSScriptRoot "performance-report.ps1")
Ensure-CellanCargoPath
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
$cargo = Join-Path $cargoBin "cargo.exe"
if (-not (Test-Path -LiteralPath $cargo)) {
    $cargo = "cargo"
}

function Strip-RustCommentsAndTests {
    param([string[]]$Lines)

    $out = New-Object System.Collections.Generic.List[object]
    $inBlockComment = $false
    $inTestBlock = $false
    $pendingCfgTest = $false
    $testDepth = 0

    for ($idx = 0; $idx -lt $Lines.Count; $idx++) {
        $lineNo = $idx + 1
        $raw = $Lines[$idx]

        # Fast path: most lines have no comment delimiters and are outside block comments
        $hasSlash = ($raw.IndexOf('/') -ge 0)
        if (-not $inBlockComment -and (-not $hasSlash -or ($raw.IndexOf('//') -lt 0 -and $raw.IndexOf('/*') -lt 0))) {
            $code = $raw
        } else {
            # Strip block comments /* ... */ and line comments // ... outside double-quoted strings
            $sb = New-Object System.Text.StringBuilder($raw.Length)
            $inStr = $false
            $escape = $false
            $i = 0
            while ($i -lt $raw.Length) {
                $ch = $raw[$i]
                $next = if ($i + 1 -lt $raw.Length) { $raw[$i + 1] } else { [char]0 }
                if ($inBlockComment) {
                    if ($ch -eq '*' -and $next -eq '/') {
                        $inBlockComment = $false
                        $i += 2
                        continue
                    }
                    $i += 1
                    continue
                }
                if ($inStr) {
                    [void]$sb.Append($ch)
                    if ($escape) {
                        $escape = $false
                    } elseif ($ch -eq '\') {
                        $escape = $true
                    } elseif ($ch -eq '"') {
                        $inStr = $false
                    }
                    $i += 1
                    continue
                }
                if ($ch -eq '/' -and $next -eq '/') {
                    break
                }
                if ($ch -eq '/' -and $next -eq '*') {
                    $inBlockComment = $true
                    $i += 2
                    continue
                }
                if ($ch -eq '"') {
                    $inStr = $true
                    [void]$sb.Append($ch)
                    $i += 1
                    continue
                }
                [void]$sb.Append($ch)
                $i += 1
            }
            $code = $sb.ToString()
        }

        $trimmed = $code.Trim()
        if ($trimmed.Length -eq 0 -and -not $inTestBlock) {
            continue
        }

        $opens = 0
        $closes = 0
        if ($inTestBlock -or $pendingCfgTest -or $trimmed.StartsWith('#[cfg(test)]')) {
            if ($code.IndexOf('{') -ge 0) { $opens = ($code.Split('{').Count - 1) }
            if ($code.IndexOf('}') -ge 0) { $closes = ($code.Split('}').Count - 1) }
        }

        if ($inTestBlock) {
            $testDepth += ($opens - $closes)
            if ($testDepth -le 0) {
                $inTestBlock = $false
                $testDepth = 0
            }
            continue
        }

        if ($trimmed.StartsWith('#[cfg(test)]')) {
            if ($trimmed.IndexOf(';') -ge 0) {
                continue
            }
            if ($opens -gt 0) {
                $testDepth = $opens - $closes
                if ($testDepth -gt 0) {
                    $inTestBlock = $true
                }
            } else {
                $pendingCfgTest = $true
            }
            continue
        }

        if ($pendingCfgTest) {
            if ($trimmed.StartsWith('#[') -or $trimmed.Length -eq 0) {
                continue
            }
            if ($trimmed.IndexOf(';') -ge 0 -and $opens -eq 0) {
                $pendingCfgTest = $false
                continue
            }
            if ($opens -gt 0) {
                $pendingCfgTest = $false
                $testDepth = $opens - $closes
                if ($testDepth -gt 0) {
                    $inTestBlock = $true
                }
                continue
            }
            continue
        }

        $out.Add([PSCustomObject]@{ LineNo = $lineNo; Code = $code })
    }

    return $out
}

function Count-StructTopLevelFields {
    param(
        [string[]]$Lines,
        [string]$StructName
    )
    $pattern = "^(?:pub(?:\([^)]*\))?\s+)?struct\s+" + [regex]::Escape($StructName) + "\b.*\{"
    $start = -1
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        if ($Lines[$i] -match $pattern) {
            $start = $i
            break
        }
    }
    if ($start -lt 0) {
        throw "Could not locate struct $StructName"
    }
    $depth = 0
    $count = 0
    $end = $start
    for ($i = $start; $i -lt $Lines.Count; $i++) {
        $code = ($Lines[$i] -split '//', 2)[0]
        if ($i -eq $start) {
            $depth += ([regex]::Matches($code, '\{')).Count - ([regex]::Matches($code, '\}')).Count
            continue
        }
        if ($depth -eq 1) {
            $s = $code.Trim()
            if ($s -and -not $s.StartsWith('#[') -and -not $s.StartsWith('}')) {
                if ($s -match '^(?:pub(?:\([^)]*\))?\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*:(?!:)') {
                    $count += 1
                }
            }
        }
        $depth += ([regex]::Matches($code, '\{')).Count - ([regex]::Matches($code, '\}')).Count
        if ($depth -eq 0) {
            $end = $i
            break
        }
    }
    return [ordered]@{
        start_line = $start + 1
        end_line   = $end + 1
        span_lines = $end - $start + 1
        fields     = $count
    }
}

function Test-HasTwoArgGetMut {
    param([string]$Code)
    $pos = 0
    while ($true) {
        $idx = $Code.IndexOf('.get_mut(', $pos)
        if ($idx -lt 0) { return $false }
        $i = $idx + 9
        $depth = 1
        $topCommas = 0
        while ($i -lt $Code.Length -and $depth -gt 0) {
            $ch = $Code[$i]
            if ($ch -eq '(' -or $ch -eq '[' -or $ch -eq '{') {
                $depth += 1
            } elseif ($ch -eq ')' -or $ch -eq ']' -or $ch -eq '}') {
                $depth -= 1
            } elseif ($ch -eq ',' -and $depth -eq 1) {
                $topCommas += 1
            }
            $i += 1
        }
        if ($depth -eq 0 -and $topCommas -eq 1) {
            return $true
        }
        $pos = $idx + 9
    }
}

function Collect-StructuralMetrics {
    param([string]$RepoRoot)

    Write-Host "==> [Metrics] Collecting structural & git metrics..." -ForegroundColor Cyan

    $mainPath = Join-Path $RepoRoot "crates\app\src\main.rs"
    $mainLines = [System.IO.File]::ReadAllLines($mainPath)
    $sheetAppInfo = Count-StructTopLevelFields -Lines $mainLines -StructName "SheetApp"
    $docSessionPath = Join-Path $RepoRoot "crates\app\src\doc_session.rs"
    $docSessionInfo = $null
    if (Test-Path -LiteralPath $docSessionPath) {
        $docSessionLines = [System.IO.File]::ReadAllLines($docSessionPath)
        $ds = Count-StructTopLevelFields -Lines $docSessionLines -StructName "DocSession"
        $dc = Count-StructTopLevelFields -Lines $docSessionLines -StructName "DocCore"
        $dst = Count-StructTopLevelFields -Lines $docSessionLines -StructName "DocState"
        $docSessionInfo = [ordered]@{
            file                 = "crates/app/src/doc_session.rs"
            start_line           = $ds.start_line
            end_line             = $ds.end_line
            span_lines           = $ds.span_lines
            fields               = $ds.fields
            doc_core_fields      = $dc.fields
            doc_state_substructs = $dst.fields
        }
        $parkedDocInfo = [ordered]@{
            start_line = $ds.start_line
            end_line   = $ds.end_line
            span_lines = $ds.span_lines
            fields     = $ds.fields
        }
    } else {
        $parkedDocInfo = Count-StructTopLevelFields -Lines $mainLines -StructName "ParkedDoc"
    }

    $inlineTestStart = $mainLines.Count
    for ($i = 0; $i -lt $mainLines.Count; $i++) {
        if ($mainLines[$i] -match '^\s*mod\s+wave5_ui_tests\s*\{') {
            $inlineTestStart = $i
            break
        }
    }
    $mainProdLines = $inlineTestStart
    $mainTestLines = $mainLines.Count - $inlineTestStart

    # Single-pass git log for rolling main.rs touch rates (30 and 50 non-merge commits)
    $gitRaw = & git -C $RepoRoot log --no-merges -n 100 --name-only --format="===COMMIT===%H`t%s"
    $commits = New-Object System.Collections.Generic.List[object]
    $cur = $null
    foreach ($line in $gitRaw) {
        if ($line.StartsWith("===COMMIT===")) {
            if ($null -ne $cur) { $commits.Add($cur) }
            $payload = $line.Substring(12)
            $parts = $payload -split "`t", 2
            $cur = [PSCustomObject]@{
                Hash          = $parts[0]
                Subject       = if ($parts.Count -gt 1) { $parts[1] } else { "" }
                TouchedMainRs = $false
            }
        } elseif ($null -ne $cur -and -not [string]::IsNullOrWhiteSpace($line)) {
            if ($line.Trim() -eq "crates/app/src/main.rs") {
                $cur.TouchedMainRs = $true
            }
        }
    }
    if ($null -ne $cur) { $commits.Add($cur) }

    function Get-RollingRate([object[]]$Items, [int]$Window, [bool]$ExcludeChore) {
        $selected = New-Object System.Collections.Generic.List[object]
        foreach ($c in $Items) {
            if ($ExcludeChore -and ($c.Subject -match '^(chore|docs|style|ci)(\(|:)')) {
                continue
            }
            $selected.Add($c)
            if ($selected.Count -ge $Window) { break }
        }
        $touched = @($selected | Where-Object { $_.TouchedMainRs }).Count
        $denom = $selected.Count
        $pct = if ($denom -gt 0) { [Math]::Round(($touched * 100.0) / $denom, 1) } else { 0.0 }
        return [ordered]@{
            touched     = $touched
            denominator = $denom
            pct         = $pct
        }
    }

    # Scan production Rust files for raw mutation & transaction coverage metrics
    $coreSrcDir = Join-Path $RepoRoot "crates\core\src"
    $appSrcDir = Join-Path $RepoRoot "crates\app\src"
    $sheetGetMutCallers = New-Object System.Collections.Generic.List[string]

    foreach ($rootDir in @($coreSrcDir, $appSrcDir)) {
        $rsFiles = Get-ChildItem -Path $rootDir -Recurse -Filter "*.rs" | Sort-Object FullName
        foreach ($f in $rsFiles) {
            $rel = $f.FullName.Substring($RepoRoot.Length + 1).Replace('\', '/')
            if ($f.Name -like "*_tests.rs" -or $f.Name -eq "tests.rs") { continue }
            $rawText = [System.IO.File]::ReadAllText($f.FullName)
            if ($rawText.IndexOf('.get_mut(') -lt 0) { continue }
            $prod = Strip-RustCommentsAndTests -Lines ($rawText -split "`r?`n")
            foreach ($entry in $prod) {
                if ($entry.Code.IndexOf('.get_mut(') -ge 0 -and (Test-HasTwoArgGetMut -Code $entry.Code)) {
                    # Exclude Sheet::get_mut internal delegation to Store::get_mut in model.rs / store.rs
                    if ($rel -eq "crates/core/src/model.rs" -and $entry.Code -match 'self\.cells\.get_mut\(') { continue }
                    if ($rel -eq "crates/core/src/store.rs" -or $rel -eq "crates/core/src/store/state_machine.rs") { continue }
                    $sheetGetMutCallers.Add(("{0}:{1}" -f $rel, $entry.LineNo))
                }
            }
        }
    }

    $appWbSheetMut = 0
    $appUndoPushRaw = 0
    $appWbDirtyRaw = 0
    $appExecTx = 0
    $appCommitWrapperTx = 0
    $mainWbSheetMut = 0
    $mainUndoPushRaw = 0
    $mainWbDirtyRaw = 0
    $rxWbSheetMut = [regex]'wb\.sheet_mut\('
    $rxUndoRaw = [regex]'\.undo\.push[a-z0-9_]*\('
    $rxDirtyRaw = [regex]'\bwb\.dirty\s*=\s*true\b'
    $rxExecTx = [regex]'\bexecute_(?:local|cell_batch)_tx(?:_with_recalc|_opts|_detailed)?\('
    $rxCommitTx = [regex]'\bcommit_(?:meta|chart|pivot|structure|cell_action|cow_batch|rich_cell_batch)_tx\('

    $appFiles = Get-ChildItem -Path $appSrcDir -Recurse -Filter "*.rs" | Sort-Object FullName
    $implSheetAppFiles = New-Object System.Collections.Generic.List[string]
    $rxImplSheetApp = [regex]'\bimpl\b[^{;]*\bSheetApp\b'
    foreach ($f in $appFiles) {
        $rel = $f.FullName.Substring($RepoRoot.Length + 1).Replace('\', '/')
        if ($f.Name -like "*_tests.rs" -or $f.Name -eq "tests.rs" -or $f.Name -eq "perf_wave_bench.rs") { continue }
        $rawText = [System.IO.File]::ReadAllText($f.FullName)
        $hasImplCandidate = ($rawText.IndexOf('SheetApp') -ge 0 -and $rawText.IndexOf('impl') -ge 0)
        $hasMutCandidate = ($rawText.IndexOf('wb.sheet_mut(') -ge 0 -or $rawText.IndexOf('.undo.push') -ge 0 -or `
            $rawText.IndexOf('wb.dirty') -ge 0 -or $rawText.IndexOf('_tx(') -ge 0 -or $rawText.IndexOf('_tx_') -ge 0)
        if (-not $hasImplCandidate -and -not $hasMutCandidate) {
            continue
        }
        $isTxExec = ($rel -eq "crates/app/src/tx_exec.rs")
        $isMain = ($rel -eq "crates/app/src/main.rs")
        $prod = Strip-RustCommentsAndTests -Lines ($rawText -split "`r?`n")
        $fileHasImplSheetApp = $false
        foreach ($entry in $prod) {
            $c = $entry.Code
            if ($hasImplCandidate -and -not $fileHasImplSheetApp -and $c.IndexOf('impl') -ge 0 -and $c.IndexOf('SheetApp') -ge 0 -and $rxImplSheetApp.IsMatch($c)) {
                $fileHasImplSheetApp = $true
            }
            if ($c.IndexOf('wb.sheet_mut(') -ge 0) {
                $mSheetMut = $rxWbSheetMut.Matches($c).Count
                $appWbSheetMut += $mSheetMut
                if ($isMain) { $mainWbSheetMut += $mSheetMut }
            }

            if (-not $isTxExec) {
                if ($c.IndexOf('.undo.push') -ge 0) {
                    $mUndo = $rxUndoRaw.Matches($c).Count
                    $appUndoPushRaw += $mUndo
                    if ($isMain) { $mainUndoPushRaw += $mUndo }
                }
                if ($c.IndexOf('wb.dirty') -ge 0) {
                    $mDirty = $rxDirtyRaw.Matches($c).Count
                    $appWbDirtyRaw += $mDirty
                    if ($isMain) { $mainWbDirtyRaw += $mDirty }
                }
                if ($c.IndexOf('execute_') -ge 0) {
                    $appExecTx += $rxExecTx.Matches($c).Count
                }
                if ($c.IndexOf('commit_') -ge 0) {
                    $appCommitWrapperTx += $rxCommitTx.Matches($c).Count
                }
            }
        }
        if ($fileHasImplSheetApp) {
            $implSheetAppFiles.Add($rel)
        }
    }

    # Count Msg::Hello bool capability flags & SheetMetaKind variants in sync.rs
    $syncLines = [System.IO.File]::ReadAllLines((Join-Path $RepoRoot "crates\core\src\sync.rs"))
    $helloBoolFlags = New-Object System.Collections.Generic.List[string]
    $inHello = $false
    foreach ($l in $syncLines) {
        if (-not $inHello -and $l -match '^\s+Hello\s*\{') {
            $inHello = $true
            continue
        }
        if ($inHello) {
            if ($l.Trim() -eq '},') { break }
            if ($l -match '^\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*:\s*bool\s*,') {
                $helloBoolFlags.Add($Matches[1])
            }
        }
    }

    $metaVariants = New-Object System.Collections.Generic.List[string]
    $inMeta = $false
    foreach ($l in $syncLines) {
        if (-not $inMeta -and $l -match '^pub enum SheetMetaKind\b') {
            $inMeta = $true
            continue
        }
        if ($inMeta) {
            if ($l -eq '}') { break }
            if ($l -match '^    ([A-Z][A-Za-z0-9_]+)\b') {
                $metaVariants.Add($Matches[1])
            }
        }
    }

    $metrics = [ordered]@{
        main_rs_total_lines          = $mainLines.Count
        main_rs_prod_lines           = $mainProdLines
        main_rs_inline_test_lines    = $mainTestLines
        sheet_app_struct             = $sheetAppInfo
        parked_doc_struct            = $parkedDocInfo
        doc_session_struct           = $docSessionInfo
        impl_sheet_app_file_count    = $implSheetAppFiles.Count
        impl_sheet_app_files         = $implSheetAppFiles.ToArray()
        rolling_main_touch_30_all    = Get-RollingRate -Items $commits -Window 30 -ExcludeChore $false
        rolling_main_touch_30_feat   = Get-RollingRate -Items $commits -Window 30 -ExcludeChore $true
        rolling_main_touch_50_all    = Get-RollingRate -Items $commits -Window 50 -ExcludeChore $false
        rolling_main_touch_50_feat   = Get-RollingRate -Items $commits -Window 50 -ExcludeChore $true
        sheet_get_mut_2arg_prod      = $sheetGetMutCallers.Count
        sheet_get_mut_2arg_callsites = $sheetGetMutCallers.ToArray()
        app_wb_sheet_mut_prod        = $appWbSheetMut
        main_wb_sheet_mut_prod       = $mainWbSheetMut
        app_undo_push_raw_prod       = $appUndoPushRaw
        main_undo_push_raw_prod      = $mainUndoPushRaw
        app_wb_dirty_raw_prod        = $appWbDirtyRaw
        main_wb_dirty_raw_prod       = $mainWbDirtyRaw
        app_execute_tx_calls_prod    = $appExecTx
        app_commit_wrapper_tx_prod   = $appCommitWrapperTx
        sync_hello_bool_flag_count   = $helloBoolFlags.Count
        sync_hello_bool_flags        = $helloBoolFlags.ToArray()
        sync_meta_kind_variant_count = $metaVariants.Count
    }

    Write-Host ("    main.rs: {0} lines ({1} prod, {2} inline tests)" -f $metrics.main_rs_total_lines, $metrics.main_rs_prod_lines, $metrics.main_rs_inline_test_lines) -ForegroundColor Green
    if ($null -ne $metrics.doc_session_struct) {
        Write-Host ("    SheetApp top-level fields: {0} (DocSession: {1}, DocCore={2}, DocState domains={3}; impl SheetApp files={4})" -f `
            $metrics.sheet_app_struct.fields, $metrics.doc_session_struct.fields, $metrics.doc_session_struct.doc_core_fields, `
            $metrics.doc_session_struct.doc_state_substructs, $metrics.impl_sheet_app_file_count) -ForegroundColor Green
    } else {
        Write-Host ("    SheetApp top-level fields: {0} (ParkedDoc: {1}; impl SheetApp files={2})" -f `
            $metrics.sheet_app_struct.fields, $metrics.parked_doc_struct.fields, $metrics.impl_sheet_app_file_count) -ForegroundColor Green
    }
    Write-Host ("    Rolling main.rs touch: 30-commit={0}% ({1}/{2}, non-chore={3}%), 50-commit={4}% ({5}/{6}, non-chore={7}%)" -f `
        $metrics.rolling_main_touch_30_all.pct, $metrics.rolling_main_touch_30_all.touched, $metrics.rolling_main_touch_30_all.denominator, $metrics.rolling_main_touch_30_feat.pct, `
        $metrics.rolling_main_touch_50_all.pct, $metrics.rolling_main_touch_50_all.touched, $metrics.rolling_main_touch_50_all.denominator, $metrics.rolling_main_touch_50_feat.pct) -ForegroundColor Green
    Write-Host ("    Sheet::get_mut(r,c) prod: {0} ({1})" -f $metrics.sheet_get_mut_2arg_prod, ($metrics.sheet_get_mut_2arg_callsites -join ", ")) -ForegroundColor Green
    Write-Host ("    app prod mutations: wb.sheet_mut={0} (main={1}), raw undo.push={2} (main={3}), raw wb.dirty={4} (main={5}), execute_*_tx={6}, commit_*_tx={7}" -f `
        $metrics.app_wb_sheet_mut_prod, $metrics.main_wb_sheet_mut_prod, $metrics.app_undo_push_raw_prod, $metrics.main_undo_push_raw_prod, `
        $metrics.app_wb_dirty_raw_prod, $metrics.main_wb_dirty_raw_prod, $metrics.app_execute_tx_calls_prod, $metrics.app_commit_wrapper_tx_prod) -ForegroundColor Green
    Write-Host ("    sync.rs protocol: Msg::Hello bool flags={0}, SheetMetaKind variants={1}" -f $metrics.sync_hello_bool_flag_count, $metrics.sync_meta_kind_variant_count) -ForegroundColor Green

    return $metrics
}

function Invoke-IsolatedRun {
    param(
        [string]$RepoRoot,
        [scriptblock]$Body
    )
    $targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoRoot "target" }
    $runDir = Join-Path $targetRoot ("arch-baseline-" + [guid]::NewGuid().ToString("N"))
    $prior = @{}
    Push-Location -LiteralPath $RepoRoot
    try {
        foreach ($key in @("LOCALAPPDATA", "TEMP", "TMP")) {
            $prior[$key] = [Environment]::GetEnvironmentVariable($key, "Process")
            $dir = Join-Path $runDir $key
            [void][IO.Directory]::CreateDirectory($dir)
            [Environment]::SetEnvironmentVariable($key, $dir, "Process")
        }
        return & $Body
    } finally {
        foreach ($key in $prior.Keys) {
            [Environment]::SetEnvironmentVariable($key, $prior[$key], "Process")
        }
        if ((Split-Path -Parent ([IO.Path]::GetFullPath($runDir))) -eq ([IO.Path]::GetFullPath($targetRoot)) -and (Test-Path -LiteralPath $runDir)) {
            Remove-Item -LiteralPath $runDir -Recurse -Force -ErrorAction SilentlyContinue
        }
        Pop-Location
    }
}

# libtest runs the union of substring filters once. Keep the logical suites
# separate for report thresholds, and hand off each passing name only once.
# Only group filters that have no optional probes.
function Split-AppTestBatch {
    param([string[]]$Filters, [string[]]$Lines, [double]$Seconds,
        [System.Collections.Generic.List[string]]$PassedCollector = $null)

    $summaries = @($Lines -cmatch '^test result:')
    if ($summaries.Count -ne 1 -or
        $summaries[0] -cnotmatch '^test result: ok\. (\d+) passed; 0 failed; 0 ignored;' -or
        @($Lines -cmatch '^test \S+ \.\.\. (ignored|FAILED)').Count) {
        throw "Incomplete or failed app batch: $Filters"
    }
    $expected = [int]$Matches[1]
    $names = [System.Collections.Generic.List[string]]::new()
    foreach ($line in $Lines) {
        if ($line -cmatch '^test (\S+) \.\.\. ok$') { $names.Add($Matches[1]) }
    }
    if ($names.Count -ne $expected) { throw "Missing app batch results: $Filters" }
    $seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    foreach ($filter in $Filters) {
        $passed = 0
        $reused = 0
        foreach ($n in $names) {
            if ($n.Contains($filter)) {
                $passed++
                if (!$seen.Add($n)) { $reused++ }
            }
        }
        if (!$passed) { throw "No passing tests for app::$filter in combined run" }
        [ordered]@{
            suite = "app::$filter"
            passed = $passed
            reused = $reused
            failed = 0
            ignored = 0
            ignored_names = @()
            seconds = $Seconds
            batch_filters = $Filters
            status = "PASS"
        }
    }
    if ($seen.Count -ne $expected) { throw "Duplicate or unmatched test in app batch: $Filters" }
    if ($null -ne $PassedCollector) {
        foreach ($n in $names) { $PassedCollector.Add("app-bin`t$n") }
    }
    Write-Host "    ok: $expected unique tests in batch ($Seconds s)" -ForegroundColor Green
}

function Invoke-CargoTestSuite {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string[]]$CargoArgs,
        [switch]$BuildOnly,
        [string[]]$AppFilters = @()
    )
    if ($AppFilters.Count) { $CargoArgs += $AppFilters }
    Write-Host ("==> [{0}] cargo {1}" -f $Name, ($CargoArgs -join " ")) -ForegroundColor Cyan
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $cargo @CargoArgs 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
    }
    $sw.Stop()
    $lines = @($output | ForEach-Object { $_.ToString() })

    if ($AppFilters.Count -and $exitCode -eq 0) {
        return Split-AppTestBatch $AppFilters $lines ([Math]::Round($sw.Elapsed.TotalSeconds, 2))
    }
    if ($BuildOnly) {
        if ($exitCode -ne 0) {
            $lines | ForEach-Object { Write-Host $_ }
            throw ("Build failed [{0}] (exit={1})" -f $Name, $exitCode)
        }
        Write-Host ("    build ok ({0:F2}s)" -f $sw.Elapsed.TotalSeconds) -ForegroundColor DarkGray
        return [ordered]@{
            suite   = $Name
            passed  = 0
            failed  = 0
            ignored = 0
            seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 2)
            status  = "BUILD_OK"
        }
    }

    $passed = 0
    $failed = 0
    $ignored = 0
    $ignoredNames = New-Object System.Collections.Generic.List[string]
    $summaryHits = 0
    foreach ($line in $lines) {
        if ($line -match '^test (\S+) \.\.\. ignored(?:,.*)?$') {
            $ignoredNames.Add($Matches[1])
        }
        if ($line -match 'test result:\s+\w+\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;') {
            $passed += [int]$Matches[1]
            $failed += [int]$Matches[2]
            $ignored += [int]$Matches[3]
            $summaryHits += 1
        }
    }

    $matched = $passed + $failed + $ignored
    $status = if ($exitCode -ne 0 -or $failed -gt 0) {
        "FAIL"
    } elseif ($summaryHits -eq 0) {
        "FAIL(NO_SUMMARY)"
    } elseif ($matched -eq 0) {
        "FAIL(0_MATCH)"
    } elseif ($passed -eq 0) {
        "FAIL(0_PASSED)"
    } else {
        "PASS"
    }

    if ($status -ne "PASS") {
        $lines | ForEach-Object { Write-Host $_ }
        throw ("Test suite [{0}] failed with status {1} (exit={2})" -f $Name, $status, $exitCode)
    }

    Write-Host ("    ok: {0} passed, {1} ignored ({2:F2}s)" -f $passed, $ignored, $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    return [ordered]@{
        suite   = $Name
        passed  = $passed
        failed  = $failed
        ignored = $ignored
        ignored_names = $ignoredNames.ToArray()
        seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 2)
        status  = $status
    }
}

function Build-GateTestExecutables {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string[]]$CargoArgs,
        [Parameter(Mandatory = $true)][string]$RepoRoot
    )
    Write-Host ("==> [{0}] cargo {1}" -f $Name, ($CargoArgs -join " ")) -ForegroundColor Cyan
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $cargo @CargoArgs --message-format=json 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
    }
    $sw.Stop()
    $lines = @($output | ForEach-Object { $_.ToString() })
    if ($exitCode -ne 0) {
        $lines | Where-Object { -not $_.StartsWith('{') } | ForEach-Object { Write-Host $_ }
        throw ("Build failed [{0}] (exit={1})" -f $Name, $exitCode)
    }
    $executables = @{}
    foreach ($line in $lines) {
        if (-not $line.StartsWith('{')) { continue }
        try { $msg = $line | ConvertFrom-Json } catch { continue }
        if ($msg.reason -cne 'compiler-artifact' -or -not $msg.executable -or -not $msg.profile.test) { continue }
        $pkgName = [string]$msg.target.name
        $kinds = @($msg.target.kind)
        $manifestDir = if ($msg.manifest_path) { Split-Path -Parent ([string]$msg.manifest_path) } else { $RepoRoot }
        $info = @{ exe = [string]$msg.executable; dir = $manifestDir }
        if ($kinds -contains 'lib' -and $pkgName -ceq 'sheetcore') {
            $executables['core-lib'] = $info
        } elseif ($kinds -contains 'lib' -and $pkgName -ceq 'epaint') {
            $executables['epaint-lib'] = $info
        } elseif ($kinds -contains 'bin' -and $pkgName -ceq 'app') {
            $executables['app-bin'] = $info
        } elseif ($kinds -contains 'test') {
            $executables["core-test:$pkgName"] = $info
        }
    }
    Write-Host ("    build ok ({0:F2}s, {1} test binaries)" -f $sw.Elapsed.TotalSeconds, $executables.Count) -ForegroundColor DarkGray
    return @{
        Suite = [ordered]@{
            suite   = $Name
            passed  = 0
            failed  = 0
            ignored = 0
            seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 2)
            status  = "BUILD_OK"
        }
        Executables = $executables
    }
}

function Invoke-PrebuiltTestSuite {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string]$TargetKey,
        [Parameter(Mandatory = $true)][System.Collections.IDictionary]$TargetInfo,
        [string[]]$TestArgs = @(),
        [string[]]$AppFilters = @(),
        [System.Collections.Generic.List[string]]$PassedCollector = $null
    )
    if ($AppFilters.Count) {
        if ($TargetKey -cne 'app-bin') { throw 'Only app-bin supports grouped filters' }
        $TestArgs += $AppFilters
    }
    Write-Host ("==> [{0}] {1} {2}" -f $Name, (Split-Path -Leaf $TargetInfo.exe), ($TestArgs -join " ")) -ForegroundColor Cyan
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevPref = $ErrorActionPreference
    $prevManifestDir = [Environment]::GetEnvironmentVariable("CARGO_MANIFEST_DIR", "Process")
    $ErrorActionPreference = "Continue"
    Push-Location -LiteralPath $TargetInfo.dir
    try {
        [Environment]::SetEnvironmentVariable("CARGO_MANIFEST_DIR", $TargetInfo.dir, "Process")
        $output = & $TargetInfo.exe @TestArgs 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        Pop-Location
        if ($null -eq $prevManifestDir) {
            Remove-Item -LiteralPath "Env:CARGO_MANIFEST_DIR" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable("CARGO_MANIFEST_DIR", $prevManifestDir, "Process")
        }
        $ErrorActionPreference = $prevPref
    }
    $sw.Stop()
    $lines = @($output | ForEach-Object { $_.ToString() })

    if ($AppFilters.Count -and $exitCode -eq 0) {
        return Split-AppTestBatch $AppFilters $lines ([Math]::Round($sw.Elapsed.TotalSeconds, 2)) $PassedCollector
    }
    $passed = 0
    $failed = 0
    $ignored = 0
    $ignoredNames = New-Object System.Collections.Generic.List[string]
    $passedNames = New-Object System.Collections.Generic.List[string]
    $summaryHits = 0
    foreach ($line in $lines) {
        if ($line -match '^test (\S+) \.\.\. ok$') {
            $passedNames.Add($Matches[1])
        } elseif ($line -match '^test (\S+) \.\.\. ignored(?:,.*)?$') {
            $ignoredNames.Add($Matches[1])
        }
        if ($line -match 'test result:\s+\w+\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;') {
            $passed += [int]$Matches[1]
            $failed += [int]$Matches[2]
            $ignored += [int]$Matches[3]
            $summaryHits += 1
        }
    }

    $matched = $passed + $failed + $ignored
    $status = if ($exitCode -ne 0 -or $failed -gt 0) {
        "FAIL"
    } elseif ($summaryHits -eq 0) {
        "FAIL(NO_SUMMARY)"
    } elseif ($matched -eq 0) {
        "FAIL(0_MATCH)"
    } elseif ($passed -eq 0) {
        "FAIL(0_PASSED)"
    } else {
        "PASS"
    }

    if ($status -ne "PASS") {
        $lines | ForEach-Object { Write-Host $_ }
        throw ("Test suite [{0}] failed with status {1} (exit={2})" -f $Name, $status, $exitCode)
    }

    if ($null -ne $PassedCollector) {
        foreach ($pn in $passedNames) {
            $PassedCollector.Add("$TargetKey`t$pn")
        }
    }

    Write-Host ("    ok: {0} passed, {1} ignored ({2:F2}s)" -f $passed, $ignored, $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    return [ordered]@{
        suite   = $Name
        passed  = $passed
        failed  = $failed
        ignored = $ignored
        ignored_names = $ignoredNames.ToArray()
        seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 2)
        status  = $status
    }
}

function Run-FastSuites {
    param([string]$RepoRoot)
    $strict = $env:CELLAN_ARCH_STRICT_RATCHET
    try {
        $env:CELLAN_ARCH_STRICT_RATCHET = "1"
        return Invoke-IsolatedRun -RepoRoot $RepoRoot -Body {
            $argsForTest = @("test", "--locked", "--offline", "-p", "app", "--no-default-features",
                "--features", "glow", "--bin", "app", "--profile", $FastProfile, "--", "--test-threads=1")
            $filters = @("arch_guard_tests::", "m6_")
            $checks = @(Invoke-CargoTestSuite -Name "app fast guards" -CargoArgs $argsForTest -AppFilters $filters)
            foreach ($filter in $RelatedTests) {
                if ([string]::IsNullOrWhiteSpace($filter) -or $filter.StartsWith("-")) {
                    throw "Provide a nonempty test name, not a libtest flag"
                }
                if ($filter -cin $filters) { continue }
                $checks += Invoke-CargoTestSuite -Name "app::$filter" -CargoArgs ($argsForTest + $filter)
                $filters += $filter
            }
            return [ordered]@{ strict_ratchet = $true; suites = $checks }
        }
    } finally {
        $env:CELLAN_ARCH_STRICT_RATCHET = $strict
    }
}

function Run-GateSuites {
    param([string]$RepoRoot)

    $prevStrictRatchet = [Environment]::GetEnvironmentVariable("CELLAN_ARCH_STRICT_RATCHET", "Process")
    [Environment]::SetEnvironmentVariable("CELLAN_ARCH_STRICT_RATCHET", "1", "Process")
    Write-Host "==> [Gate] Strict architecture ratchet enabled (CELLAN_ARCH_STRICT_RATCHET=1)" -ForegroundColor Cyan

    try {
        return Invoke-IsolatedRun -RepoRoot $RepoRoot -Body {
            $suites = New-Object System.Collections.Generic.List[object]
            $swAll = [System.Diagnostics.Stopwatch]::StartNew()

            $coreLibFilters = @(
                [ordered]@{ name = "sheetcore::lib::transfer"; filter = "transfer" },
                [ordered]@{ name = "sheetcore::lib::sync::protocol"; filter = "sync::tests::protocol_" }
            )

            # Consolidated sheetcore integration test suites: each Gate suite filters its module inside
            # the domain hub binary, avoiding compiling/linking dozens of fragmented executables while
            # keeping every Gate suite entry and exact check count intact.
            $coreTestSpecs = New-Object System.Collections.Generic.List[object]
            foreach ($spec in @(
                [ordered]@{ suite = "sheetcore::tx_invariants"; target = "core_tx_sync"; filter = "tx_invariants::" },
                [ordered]@{ suite = "sheetcore::workbook_tx"; target = "core_tx_sync"; filter = "workbook_tx::" },
                [ordered]@{ suite = "sheetcore::search_matches"; target = "core_features"; filter = "search_matches::" },
                [ordered]@{ suite = "sheetcore::formula_state_machine"; target = "core_formula"; filter = "formula_state_machine::" },
                [ordered]@{ suite = "sheetcore::room_transaction_state_machine"; target = "core_tx_sync"; filter = "room_transaction_state_machine::" },
                [ordered]@{ suite = "sheetcore::peer_delivery_state_machine"; target = "core_tx_sync"; filter = "peer_delivery_state_machine::" },
                [ordered]@{ suite = "sheetcore::layout_state_machine"; target = "core_tx_sync"; filter = "layout_state_machine::" },
                [ordered]@{ suite = "sheetcore::multi_table_filters"; target = "core_features"; filter = "multi_table_filters::" },
                [ordered]@{ suite = "sheetcore::biff8_rich_source"; target = "core_biff8"; filter = "biff8_rich_source::" },
                [ordered]@{ suite = "sheetcore::biff8_validation"; target = "core_biff8"; filter = "biff8_validation::" },
                [ordered]@{ suite = "sheetcore::biff8_semantic_roundtrip"; target = "core_biff8"; filter = "biff8_semantic_roundtrip::" },
                [ordered]@{ suite = "sheetcore::biff_formula_state_machine"; target = "core_biff8"; filter = "biff_formula_state_machine::" }
            )) {
                $coreTestSpecs.Add($spec)
            }

            # Auto-detect M4 core suites when present (required to run with passed > 0 once landed)
            $m4Detections = New-Object System.Collections.Generic.List[object]
            $m4SuiteIndex = @{}
            $m4CoreSpecs = @(
                [ordered]@{ target = "core_io"; filter = "format_contracts::"; rel = "crates/core/tests/format_contracts.rs"; suite = "sheetcore::format_contracts" },
                [ordered]@{ target = "core_tx_sync"; filter = "m4_cross_invariants::"; rel = "crates/core/tests/m4_cross_invariants.rs"; suite = "sheetcore::m4_cross_invariants" }
            )
            foreach ($spec in $m4CoreSpecs) {
                $fullPath = Join-Path $RepoRoot ($spec.rel.Replace('/', '\'))
                $exists = Test-Path -LiteralPath $fullPath
                $entry = [ordered]@{
                    suite   = $spec.suite
                    file    = $spec.rel
                    present = $exists
                    status  = if ($exists) { "PENDING" } else { "NOT_PRESENT" }
                    passed  = 0
                    ignored = 0
                    seconds = 0.0
                }
                $m4Detections.Add($entry)
                $m4SuiteIndex[$spec.suite] = $entry
                if ($exists) {
                    Write-Host ("==> [Gate] Auto-detected M4 core suite: {0} ({1})" -f $spec.suite, $spec.rel) -ForegroundColor Cyan
                    $coreTestSpecs.Add([ordered]@{ suite = $spec.suite; target = $spec.target; filter = $spec.filter })
                } else {
                    Write-Host ("    [Gate] M4 core suite not present yet (auto-enrolled when added): {0}" -f $spec.rel) -ForegroundColor DarkGray
                }
            }

            # Pre-compile sheetcore lib + all consolidated hubs needed by both Gate and test-data-integrity.ps1
            # in ONE single parallel Cargo build so sheetcore is never compiled twice.
            $prebuiltTargets = [ordered]@{}
            $verifiedPassRecords = New-Object System.Collections.Generic.List[string]
            $coreBuildTargets = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
            foreach ($spec in $coreTestSpecs) { [void]$coreBuildTargets.Add($spec.target) }
            foreach ($extraHub in @('core_biff8', 'core_formula', 'core_pivot', 'core_tx_sync', 'core_io', 'core_features', 'core_office_compat', 'save_failure_injection')) {
                [void]$coreBuildTargets.Add($extraHub)
            }
            $buildCoreArgsList = New-Object System.Collections.Generic.List[string]
            foreach ($a in @("test", "--locked", "--offline", "-p", "sheetcore", "--no-run", "--lib")) {
                $buildCoreArgsList.Add($a)
            }
            foreach ($t in ($coreBuildTargets | Sort-Object)) {
                $buildCoreArgsList.Add("--test")
                $buildCoreArgsList.Add($t)
            }
            $coreBuildRes = Build-GateTestExecutables -Name "sheetcore (compile gate tests)" -CargoArgs $buildCoreArgsList.ToArray() -RepoRoot $RepoRoot
            $suites.Add($coreBuildRes.Suite)
            foreach ($kv in $coreBuildRes.Executables.GetEnumerator()) {
                $prebuiltTargets[$kv.Key] = $kv.Value
            }

            foreach ($libSpec in $coreLibFilters) {
                $suites.Add((Invoke-PrebuiltTestSuite -Name $libSpec.name -TargetKey 'core-lib' -TargetInfo $prebuiltTargets['core-lib'] `
                    -TestArgs @($libSpec.filter) -PassedCollector $verifiedPassRecords))
            }

            foreach ($spec in $coreTestSpecs) {
                $targetKey = "core-test:$($spec.target)"
                $res = Invoke-PrebuiltTestSuite -Name $spec.suite -TargetKey $targetKey -TargetInfo $prebuiltTargets[$targetKey] `
                    -TestArgs @($spec.filter) -PassedCollector $verifiedPassRecords
                $suites.Add($res)
                if ($m4SuiteIndex.ContainsKey($spec.suite)) {
                    $m4SuiteIndex[$spec.suite].status = $res.status
                    $m4SuiteIndex[$spec.suite].passed = $res.passed
                    $m4SuiteIndex[$spec.suite].ignored = $res.ignored
                    $m4SuiteIndex[$spec.suite].seconds = $res.seconds
                }
            }

            # Pre-compile app test binary ONCE and run all app suites directly against the compiled executable.
            $appBuildRes = Build-GateTestExecutables -Name "app (compile glow tests)" -CargoArgs @(
                "test", "--locked", "--offline", "-p", "app", "--no-default-features", "--features", "glow", "--bin", "app", "--no-run"
            ) -RepoRoot $RepoRoot
            $suites.Add($appBuildRes.Suite)
            foreach ($kv in $appBuildRes.Executables.GetEnumerator()) {
                $prebuiltTargets[$kv.Key] = $kv.Value
            }

            # Only group overlapping filters on the same serial binary.
            # Keep unrelated suites and optional probes in separate processes.
            $appBatches = @(
                @("arch_guard_tests", "m6_", "tx_exec::tests"),
                "doc_io::tests",
                "perf_typing_input_tests",
                "multi_table_filter_tests",
                "find_navigation",
                "clipboard::regression_tests",
                "pivot_collab_sync_tests",
                "ai_sandbox::tests",
                "ai_agent::workflow_tests"
            )
            $protocolFilters = @("m3c_protocol_")

            # Auto-detect M4 app E2E invariant suite when present (required to run with passed > 0 once landed)
            $m4AppSpecs = @(
                [ordered]@{ filter = "m4_e2e_invariant_tests"; rel = "crates/app/src/m4_e2e_invariant_tests.rs"; suite = "app::m4_e2e_invariant_tests" }
            )
            foreach ($spec in $m4AppSpecs) {
                $fullPath = Join-Path $RepoRoot ($spec.rel.Replace('/', '\'))
                $exists = Test-Path -LiteralPath $fullPath
                $entry = [ordered]@{
                    suite   = $spec.suite
                    file    = $spec.rel
                    present = $exists
                    status  = if ($exists) { "PENDING" } else { "NOT_PRESENT" }
                    passed  = 0
                    ignored = 0
                    seconds = 0.0
                }
                $m4Detections.Add($entry)
                $m4SuiteIndex[$spec.suite] = $entry
                if ($exists) {
                    Write-Host ("==> [Gate] Auto-detected M4 app suite: {0} ({1})" -f $spec.suite, $spec.rel) -ForegroundColor Cyan
                    $protocolFilters += $spec.filter
                } else {
                    Write-Host ("    [Gate] M4 app suite not present yet (auto-enrolled when added): {0}" -f $spec.rel) -ForegroundColor DarkGray
                }
            }
            $appBatches += ,$protocolFilters
            foreach ($batch in $appBatches) {
                $run = @{
                    Name = "app::$($batch -join ', ')"
                    TargetKey = 'app-bin'
                    TargetInfo = $prebuiltTargets['app-bin']
                    PassedCollector = $verifiedPassRecords
                    TestArgs = @("--test-threads=1")
                }
                if ($batch -is [array]) { $run.AppFilters = $batch }
                else { $run.TestArgs += $batch }
                foreach ($res in (Invoke-PrebuiltTestSuite @run)) {
                    $suites.Add($res)
                    if ($m4SuiteIndex.ContainsKey($res.suite)) {
                        $entry = $m4SuiteIndex[$res.suite]
                        $entry.status = $res.status
                        $entry.passed = $res.passed
                        $entry.ignored = $res.ignored
                        $entry.seconds = $res.seconds
                    }
                }
            }

            # Also execute the release data-integrity gate script so Gate stays a strict superset (inherits CELLAN_ARCH_STRICT_RATCHET=1),
            # passing pre-built executables and tests already verified in this Gate pass to eliminate redundant builds and re-runs.
            Write-Host "==> [release-gate] scripts/test-data-integrity.ps1" -ForegroundColor Cyan
            $swDi = [System.Diagnostics.Stopwatch]::StartNew()
            $diScript = Join-Path $RepoRoot "scripts\test-data-integrity.ps1"
            $gateMetaDir = Join-Path $env:TEMP ("cellan-gate-handoff-" + [guid]::NewGuid().ToString("N"))
            [void][IO.Directory]::CreateDirectory($gateMetaDir)
            $alreadyVerifiedPath = Join-Path $gateMetaDir "already-verified.tsv"
            $prebuiltJsonPath = Join-Path $gateMetaDir "prebuilt-targets.json"
            $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
            [System.IO.File]::WriteAllLines($alreadyVerifiedPath, $verifiedPassRecords.ToArray(), $utf8NoBom)
            [System.IO.File]::WriteAllText($prebuiltJsonPath, ($prebuiltTargets | ConvertTo-Json -Depth 4), $utf8NoBom)
            $prevPrefDi = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            try {
                $diOut = & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $diScript `
                    -AlreadyVerifiedFile $alreadyVerifiedPath -PrebuiltTargetsJson $prebuiltJsonPath 2>&1
                $diExit = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = $prevPrefDi
                Remove-Item -LiteralPath $gateMetaDir -Recurse -Force -ErrorAction SilentlyContinue
            }
            $swDi.Stop()
            $diLines = @($diOut | ForEach-Object { $_.ToString() })
            if ($diExit -ne 0) {
                $diLines | ForEach-Object { Write-Host $_ }
                throw ("scripts/test-data-integrity.ps1 failed with exit code {0}" -f $diExit)
            }
            $diPassed = 0
            $diDeduped = 0
            foreach ($dl in $diLines) {
                if ($dl -match '^test .+ \.\.\. ok$') { $diPassed += 1 }
                elseif ($dl -match '^\[gate-dedup\] Reused (\d+) tests') { $diDeduped = [int]$Matches[1] }
            }
            if ($diPassed -le 0) {
                $diLines | ForEach-Object { Write-Host $_ }
                throw "scripts/test-data-integrity.ps1 reported 0 passing checks"
            }
            Write-Host ("    ok: data-integrity gate passed ({0} executed, {1} deduped from Gate, {2:F2}s)" -f $diPassed, $diDeduped, $swDi.Elapsed.TotalSeconds) -ForegroundColor Green
            $suites.Add([ordered]@{
                suite   = "scripts/test-data-integrity.ps1"
                passed  = $diPassed
                failed  = 0
                ignored = 0
                seconds = [Math]::Round($swDi.Elapsed.TotalSeconds, 2)
                status  = "PASS"
            })

            $swAll.Stop()
            $totalSuitesPassed = 0
            $totalPassed = 0
            $totalIgnored = 0
            # These pre-existing probes require separate environments or explicit benchmarks.
            # Never let another test silently take a probe's place in the ignored count.
            $optionalProbes = @{
                'sheetcore::biff8_rich_source' = 'biff8_rich_source::enabling_office_still_opens_supported_character_formats_natively'
                'sheetcore::biff8_validation' = 'biff8_validation::excel_structural_save_of_validation_workbook_preserves_real_ole_properties'
                'app::find_navigation' = 'find_navigation::tests::benchmark_large_replace_ui_commit'
                'app::ai_sandbox::tests' = 'ai_sandbox::tests::release_binary_real_subprocess_smoke_security_and_oom'
            }
            foreach ($s in $suites) {
                if ($s.status -eq "PASS") {
                    if ($s.ignored -gt 0 -and ($s.ignored -ne 1 -or $s.ignored_names.Count -ne 1 -or
                        $s.ignored_names[0] -cne $optionalProbes[$s.suite])) {
                        throw "Unexpected ignored tests in $($s.suite): $($s.ignored_names -join ', ')"
                    }
                    $totalSuitesPassed += 1
                    $totalPassed += [int]$s.passed - [int]$s["reused"]
                    $totalIgnored += [int]$s.ignored
                }
            }
            $suiteArray = $suites.ToArray()
            $m4Array = $m4Detections.ToArray()
            return [ordered]@{
                strict_ratchet      = $true
                total_seconds       = [Math]::Round($swAll.Elapsed.TotalSeconds, 2)
                total_suites_passed = $totalSuitesPassed
                total_passed        = $totalPassed
                total_ignored       = $totalIgnored
                m4_suites           = $m4Array
                suites              = $suiteArray
            }
        }
    } finally {
        [Environment]::SetEnvironmentVariable("CELLAN_ARCH_STRICT_RATCHET", $prevStrictRatchet, "Process")
    }
}

function Run-PerfBaseline {
    param(
        [string]$RepoRoot,
        [bool]$SkipApp,
        [bool]$FatLto = $false
    )

    $perfEnvPrior = @{}
    $appliedFastPerfProfile = $false
    if (-not $FatLto -and [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable("CARGO_PROFILE_RELEASE_LTO", "Process")) -and
        [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "Process"))) {
        $perfOverrides = @{
            CARGO_PROFILE_RELEASE_LTO           = "off"
            CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "32"
        }
        foreach ($key in $perfOverrides.Keys) {
            $perfEnvPrior[$key] = [Environment]::GetEnvironmentVariable($key, "Process")
            [Environment]::SetEnvironmentVariable($key, $perfOverrides[$key], "Process")
        }
        $appliedFastPerfProfile = $true
        Write-Host "==> [Perf] Using release/lto-off/codegen-32 for benchmarks & regressions (pass -FatLtoPerf for fat LTO)" -ForegroundColor Cyan
    }

    try {
    return Invoke-IsolatedRun -RepoRoot $RepoRoot -Body {
        $swAll = [System.Diagnostics.Stopwatch]::StartNew()
        . (Join-Path $PSScriptRoot "performance-inventory.ps1")
        $coreBenches = [ordered]@{}
        $appBenches = [ordered]@{}
        $perfRegressionSuites = New-Object System.Collections.Generic.List[object]

        # 1. Core release wave benchmarks (19 structured benchmarks covering 1M memory, recalc, undo, sort, XLSX/XLS IO)
        Write-Host "==> [Perf:core] Building & running sheetcore --example perf_wave_bench (--release --locked --offline)" -ForegroundColor Cyan
        $swCore = [System.Diagnostics.Stopwatch]::StartNew()
        $prevPref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $coreOut = & $cargo run --release --locked --offline -p sheetcore --example perf_wave_bench 2>&1
            $coreExit = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevPref
        }
        $swCore.Stop()
        if ($coreExit -ne 0) {
            $coreOut | ForEach-Object { Write-Host $_ }
            throw ("perf_wave_bench (core) failed (exit={0})" -f $coreExit)
        }
        foreach ($line in @($coreOut | ForEach-Object { $_.ToString() })) {
            if ($line -match 'PERF_WAVE_JSON:\s*(\{.*\})$') {
                $obj = $Matches[1] | ConvertFrom-Json
                Add-CellanBenchmark -Table $coreBenches -Record $obj -Section core_wave_benches
                Write-Host ("    [core] {0}: {1}" -f $obj.bench, ($obj.metrics | ConvertTo-Json -Compress)) -ForegroundColor Green
            }
        }
        if ($coreBenches.Count -eq 0) {
            throw "perf_wave_bench (core) emitted 0 PERF_WAVE_JSON records"
        }

        # 2. Core release perf regression assertions (pre-compile all targets in one parallel cargo invocation)
        $perfRegTargets = @(
            "perf_calc_regressions",
            "perf_formula_regressions",
            "perf_io_regressions",
            "perf_storage_regressions",
            "perf_data_ops_regressions",
            "perf_blindspot_regressions"
        )
        $buildPerfRegArgs = New-Object System.Collections.Generic.List[string]
        foreach ($a in @("test", "--release", "--locked", "--offline", "-p", "sheetcore", "--no-run")) {
            $buildPerfRegArgs.Add($a)
        }
        foreach ($t in $perfRegTargets) {
            $buildPerfRegArgs.Add("--test")
            $buildPerfRegArgs.Add($t)
        }
        [void](Invoke-CargoTestSuite -Name "sheetcore::release (compile perf regressions)" -CargoArgs $buildPerfRegArgs.ToArray() -BuildOnly)
        foreach ($t in $perfRegTargets) {
            $perfRegressionSuites.Add((Invoke-CargoTestSuite -Name ("sheetcore::release::{0}" -f $t) -CargoArgs @(
                "test", "--release", "--locked", "--offline", "-p", "sheetcore", "--test", $t
            )))
        }

        # 3. App release wave benchmark suite (startup, 1440px UI frames, 30 single-cell edits, charts, AI footprint, collab)
        if (-not $SkipApp) {
            Write-Host "==> [Perf:app] Building & running app perf_wave_app_suite (--release --locked --offline)" -ForegroundColor Cyan
            $swApp = [System.Diagnostics.Stopwatch]::StartNew()
            $prevPref = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            try {
                $appOut = & $cargo test --release --locked --offline -p app --no-default-features --features glow --bin app perf_wave_app_suite -- --ignored --nocapture --test-threads=1 2>&1
                $appExit = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = $prevPref
            }
            $swApp.Stop()
            if ($appExit -ne 0) {
                $appOut | ForEach-Object { Write-Host $_ }
                throw ("perf_wave_app_suite failed (exit={0})" -f $appExit)
            }
            foreach ($line in @($appOut | ForEach-Object { $_.ToString() })) {
                if ($line -match 'PERF_WAVE_APP_JSON:\s*(\{.*\})$') {
                    $obj = $Matches[1] | ConvertFrom-Json
                    Add-CellanBenchmark -Table $appBenches -Record $obj -Section app_wave_benches
                    Write-Host ("    [app]  {0}: {1}" -f $obj.bench, ($obj.metrics | ConvertTo-Json -Compress)) -ForegroundColor Green
                }
            }
            if ($appBenches.Count -eq 0) {
                throw "perf_wave_app_suite emitted 0 PERF_WAVE_APP_JSON records"
            }
        }

        $swAll.Stop()
        $perfRegArray = $perfRegressionSuites.ToArray()
        $result = [ordered]@{
            total_seconds          = [Math]::Round($swAll.Elapsed.TotalSeconds, 2)
            core_wave_benches      = $coreBenches
            core_perf_regressions  = $perfRegArray
            app_wave_benches       = $appBenches
        }
        Assert-CellanPerformanceInventory -Performance $result -SkipApp:$SkipApp
        return $result
    }
    } finally {
        if ($appliedFastPerfProfile) {
            foreach ($key in $perfEnvPrior.Keys) {
                if ($null -eq $perfEnvPrior[$key]) {
                    Remove-Item -LiteralPath "Env:$key" -ErrorAction SilentlyContinue
                } else {
                    [Environment]::SetEnvironmentVariable($key, $perfEnvPrior[$key], "Process")
                }
            }
        }
    }
}

function Compare-AgainstBaseline {
    param(
        [System.Collections.IDictionary]$Current,
        [string]$BaselinePath,
        [double]$TimeWarnPct,
        [double]$MemWarnPct,
        [double]$MinMs
    )

    $base = Get-Content -LiteralPath $BaselinePath -Raw -Encoding UTF8 | ConvertFrom-Json
    $metricComparisons = New-Object System.Collections.Generic.List[object]
    $structuralWarnings = New-Object System.Collections.Generic.List[string]
    $perfWarnings = New-Object System.Collections.Generic.List[string]
    $allWarnings = New-Object System.Collections.Generic.List[string]
    $structuralBasePath = $BaselinePath
    $structuralBase = $base
    if ((Split-Path -Leaf $BaselinePath) -ceq "architecture-baseline-m0.json") {
        $tightCandidate = Join-Path (Split-Path -Parent $BaselinePath) "architecture-baseline-structural.json"
        if (Test-Path -LiteralPath $tightCandidate) {
            $structuralBasePath = $tightCandidate
            $structuralBase = Get-Content -LiteralPath $tightCandidate -Raw -Encoding UTF8 | ConvertFrom-Json
        }
    }

    Write-Host ""
    Write-Host ("================ Baseline Comparison vs {0} ================" -f $structuralBasePath) -ForegroundColor White

    $baseMetricsProp = $structuralBase.PSObject.Properties["metrics"]
    if ($Current.Contains("metrics") -and $null -ne $baseMetricsProp -and $null -ne $baseMetricsProp.Value) {
        $cm = $Current["metrics"]
        $bm = $baseMetricsProp.Value
        $checkUpper = @(
            @{ Key = "sheet_app_fields"; Cur = $cm.sheet_app_struct.fields; Base = $bm.sheet_app_struct.fields },
            @{ Key = "sheet_get_mut_2arg_prod"; Cur = $cm.sheet_get_mut_2arg_prod; Base = $bm.sheet_get_mut_2arg_prod },
            @{ Key = "app_wb_sheet_mut_prod"; Cur = $cm.app_wb_sheet_mut_prod; Base = $bm.app_wb_sheet_mut_prod },
            @{ Key = "app_undo_push_raw_prod"; Cur = $cm.app_undo_push_raw_prod; Base = $bm.app_undo_push_raw_prod },
            @{ Key = "app_wb_dirty_raw_prod"; Cur = $cm.app_wb_dirty_raw_prod; Base = $bm.app_wb_dirty_raw_prod },
            @{ Key = "sync_hello_bool_flag_count"; Cur = $cm.sync_hello_bool_flag_count; Base = $bm.sync_hello_bool_flag_count }
        )
        foreach ($item in $checkUpper) {
            $curInt = [int]$item.Cur
            $baseInt = [int]$item.Base
            $delta = $curInt - $baseInt
            $sign = if ($delta -gt 0) { "+" } else { "" }
            $color = if ($delta -gt 0) { "Yellow" } elseif ($delta -lt 0) { "Green" } else { "Gray" }
            Write-Host ("  [metric] {0,-28} {1,6} -> {2,6} ({3}{4})" -f $item.Key, $baseInt, $curInt, $sign, $delta) -ForegroundColor $color
            $metricComparisons.Add([ordered]@{
                key       = $item.Key
                baseline  = $baseInt
                current   = $curInt
                delta     = $delta
                regressed = ($delta -gt 0)
            })
            if ($delta -gt 0) {
                $msg = ("Structural metric regression: {0} grew {1} -> {2} (+{3})" -f $item.Key, $baseInt, $curInt, $delta)
                $structuralWarnings.Add($msg)
                $allWarnings.Add($msg)
            }
        }
    }

    if ($Current.Contains("perf")) {
        . (Join-Path $PSScriptRoot "performance-inventory.ps1")
        $basePerfObj = $base.perf
        Assert-CellanPerformanceInventory -Performance $basePerfObj -SkipApp:$SkipAppPerf
        foreach ($section in @("core_wave_benches", "app_wave_benches")) {
            $curSec = $Current["perf"][$section]
            $baseSecProp = $basePerfObj.PSObject.Properties[$section]
            $baseSec = if ($null -ne $baseSecProp) { $baseSecProp.Value } else { $null }
            if ($null -eq $curSec -or $null -eq $baseSec) { continue }
            foreach ($benchName in $curSec.Keys) {
                $bBench = $baseSec.PSObject.Properties[$benchName]
                if ($null -eq $bBench) { continue }
                $curObj = $curSec[$benchName]
                $baseObj = $bBench.Value
                foreach ($prop in $curObj.PSObject.Properties) {
                    $k = $prop.Name
                    if (!(Get-CellanMetricUnit -Name $k)) { continue }
                    $bProp = $baseObj.PSObject.Properties[$k]
                    if ($null -eq $bProp) { continue }
                    $curVal = [double]$prop.Value
                    $baseVal = [double]$bProp.Value
                    $isMs = ($k -like "*_ms" -or $k -eq "ms")
                    if (!$isMs -and $baseVal -le 0.0) { continue }
                    # Time uses the joint threshold max(base * (1 + pct), base + MinMs), so sub-ms and zero baselines stay bounded.
                    $pct = if ($baseVal -gt 0.0) { (($curVal - $baseVal) / $baseVal) * 100.0 } else { 0.0 }
                    $limit = if ($k -like "*_mb") { $MemWarnPct } else { $TimeWarnPct }
                    $floorAbs = if ($isMs) { $MinMs } else { 0.0 }
                    if (Test-CellanPerformanceRegression $curVal $baseVal $limit $floorAbs) {
                        $msg = if ($baseVal -gt 0.0) {
                            $threshText = if ($isMs) { ">{0:F0}% & >+{1:F1} ms" -f $limit, $floorAbs } else { ">{0:F0}%" -f $limit }
                            ("Perf warning [{0}.{1}]: {2:F2} -> {3:F2} (+{4:F1}%, threshold {5})" -f $benchName, $k, $baseVal, $curVal, $pct, $threshText)
                        } else {
                            ("Perf warning [{0}.{1}]: {2:F2} -> {3:F2} (threshold >+{4:F1} ms)" -f $benchName, $k, $baseVal, $curVal, $floorAbs)
                        }
                        Write-Host ("  [WARN]   " + $msg) -ForegroundColor Yellow
                        $perfWarnings.Add($msg)
                        $allWarnings.Add($msg)
                    }
                }
            }
        }
    }

    if ($allWarnings.Count -eq 0) {
        Write-Host "  No structural or performance regressions above threshold." -ForegroundColor Green
    }
    return [ordered]@{
        baseline_path       = $BaselinePath
        structural_metrics  = $metricComparisons.ToArray()
        structural_warnings = $structuralWarnings.ToArray()
        perf_warnings       = $perfWarnings.ToArray()
        warnings            = $allWarnings.ToArray()
        total_warnings      = $allWarnings.Count
    }
}

function Write-ReleaseGoNoGoSummary {
    param(
        [System.Collections.IDictionary]$Report,
        [System.Collections.IDictionary]$Comparison,
        [bool]$SkipApp,
        [bool]$FailOnReg,
        [double]$TimeWarnPct,
        [double]$MemWarnPct,
        [double]$MinMs
    )

    $m = $Report["metrics"]
    $g = $Report["gate"]
    $p = $Report["perf"]

    $structWarnCount = if ($null -ne $Comparison) { @($Comparison["structural_warnings"]).Count } else { 0 }
    $perfWarnCount = if ($null -ne $Comparison) { @($Comparison["perf_warnings"]).Count } else { 0 }
    $totalWarnCount = if ($null -ne $Comparison) { [int]$Comparison["total_warnings"] } else { 0 }
    $baselineLabel = if ($null -ne $Comparison) { [string]$Comparison["baseline_path"] } else { "(none)" }

    $archGuardSuite = $null
    $txExecSuite = $null
    $diSuite = $null
    foreach ($s in @($g["suites"])) {
        if ($s.suite -eq "app::arch_guard_tests") { $archGuardSuite = $s }
        elseif ($s.suite -eq "app::tx_exec::tests") { $txExecSuite = $s }
        elseif ($s.suite -eq "scripts/test-data-integrity.ps1") { $diSuite = $s }
    }

    $coreBenchCount = $p["core_wave_benches"].Count
    $appBenchCount = $p["app_wave_benches"].Count
    $perfRegSuites = @($p["core_perf_regressions"])
    $perfRegPassed = 0
    $perfRegIgnored = 0
    foreach ($rs in $perfRegSuites) {
        if ($rs.status -eq "PASS") {
            $perfRegPassed += [int]$rs.passed
            $perfRegIgnored += [int]$rs.ignored
        }
    }

    $verdict = "GO"
    $verdictDetail = "All structural metrics, strict ratchet guards, gate suites, and perf checks passed within thresholds."
    $verdictColor = "Green"
    if ($structWarnCount -gt 0) {
        $verdict = "NO-GO"
        $verdictDetail = ("Structural regression detected ({0} metric(s) exceeded baseline)." -f $structWarnCount)
        $verdictColor = "Red"
    } elseif ($FailOnReg -and $totalWarnCount -gt 0) {
        $verdict = "NO-GO"
        $verdictDetail = ("{0} regression warning(s) detected with -FailOnRegression." -f $totalWarnCount)
        $verdictColor = "Red"
    } elseif ($perfWarnCount -gt 0 -or $SkipApp) {
        $verdict = "GO_WITH_WARNINGS"
        $reasons = New-Object System.Collections.Generic.List[string]
        if ($perfWarnCount -gt 0) {
            $reasons.Add(("{0} perf warning(s) above threshold (re-run 2-3x to verify disk/AV jitter)" -f $perfWarnCount))
        }
        if ($SkipApp) {
            $reasons.Add("app perf suite skipped via -SkipAppPerf")
        }
        $verdictDetail = ($reasons.ToArray() -join "; ")
        $verdictColor = "Yellow"
    }

    Write-Host ""
    Write-Host "================================================================================" -ForegroundColor Cyan
    Write-Host "                  CELLAN RELEASE ACCEPTANCE (GO / NO-GO SUMMARY)                " -ForegroundColor Cyan
    Write-Host "================================================================================" -ForegroundColor Cyan
    Write-Host ("  Commit    : {0} ({1})" -f $Report["short_commit"], $Report["branch"]) -ForegroundColor White
    Write-Host ("  Timestamp : {0}" -f $Report["timestamp_utc"]) -ForegroundColor White
    Write-Host ("  Baseline  : {0}" -f $baselineLabel) -ForegroundColor White
    Write-Host ""

    Write-Host "  [1] Structural Metrics" -ForegroundColor Cyan
    Write-Host ("      {0,-32} : {1} total ({2} prod, {3} inline tests)" -f "main.rs lines", $m.main_rs_total_lines, $m.main_rs_prod_lines, $m.main_rs_inline_test_lines) -ForegroundColor Gray
    if ($null -ne $m.doc_session_struct) {
        Write-Host ("      {0,-32} : {1} (DocSession={2}, DocCore={3}, DocState={4}, impl files={5})" -f "SheetApp top-level fields", $m.sheet_app_struct.fields, $m.doc_session_struct.fields, $m.doc_session_struct.doc_core_fields, $m.doc_session_struct.doc_state_substructs, $m.impl_sheet_app_file_count) -ForegroundColor Gray
    } else {
        Write-Host ("      {0,-32} : {1} (ParkedDoc={2}, impl files={3})" -f "SheetApp top-level fields", $m.sheet_app_struct.fields, $m.parked_doc_struct.fields, $m.impl_sheet_app_file_count) -ForegroundColor Gray
    }
    Write-Host ("      {0,-32} : {1}" -f "Sheet::get_mut(r,c) prod", $m.sheet_get_mut_2arg_prod) -ForegroundColor Gray
    Write-Host ("      {0,-32} : wb.sheet_mut={1}, raw undo.push={2}, raw wb.dirty={3}" -f "app raw mutations", $m.app_wb_sheet_mut_prod, $m.app_undo_push_raw_prod, $m.app_wb_dirty_raw_prod) -ForegroundColor Gray
    Write-Host ("      {0,-32} : execute_*_tx={1}, commit_*_tx={2}" -f "app tx coverage", $m.app_execute_tx_calls_prod, $m.app_commit_wrapper_tx_prod) -ForegroundColor Gray
    Write-Host ("      {0,-32} : Msg::Hello bool flags={1}, SheetMetaKind={2}" -f "sync.rs protocol", $m.sync_hello_bool_flag_count, $m.sync_meta_kind_variant_count) -ForegroundColor Gray
    Write-Host ("      {0,-32} : 30-commit={1}% (non-chore={2}%), 50-commit={3}% (non-chore={4}%)" -f "main.rs rolling touch", $m.rolling_main_touch_30_all.pct, $m.rolling_main_touch_30_feat.pct, $m.rolling_main_touch_50_all.pct, $m.rolling_main_touch_50_feat.pct) -ForegroundColor Gray
    if ($null -eq $Comparison) {
        $structStatusText = "SKIPPED (no baseline)"
        $structStatusColor = "Gray"
    } elseif ($structWarnCount -eq 0) {
        $structStatusText = "PASS (0 regressions)"
        $structStatusColor = "Green"
    } else {
        $structStatusText = "NO-GO ($structWarnCount regression(s))"
        $structStatusColor = "Red"
    }
    Write-Host ("      {0,-32} : {1}" -f "Baseline structural check", $structStatusText) -ForegroundColor $structStatusColor
    Write-Host ""

    Write-Host "  [2] Architecture Guardrails & Strict Ratchet" -ForegroundColor Cyan
    Write-Host ("      {0,-32} : ACTIVE (zero-slack ratchet enforced)" -f "CELLAN_ARCH_STRICT_RATCHET=1") -ForegroundColor Green
    if ($null -ne $archGuardSuite) {
        Write-Host ("      {0,-32} : {1} ({2} passed, {3} ignored, {4:F2}s)" -f "app::arch_guard_tests", $archGuardSuite.status, $archGuardSuite.passed, $archGuardSuite.ignored, $archGuardSuite.seconds) -ForegroundColor Green
    }
    if ($null -ne $txExecSuite) {
        Write-Host ("      {0,-32} : {1} ({2} passed, {3} ignored, {4:F2}s)" -f "app::tx_exec::tests (M3b guard)", $txExecSuite.status, $txExecSuite.passed, $txExecSuite.ignored, $txExecSuite.seconds) -ForegroundColor Green
    }
    if ($null -ne $diSuite) {
        Write-Host ("      {0,-32} : {1} ({2} checks, {3:F2}s)" -f "scripts/test-data-integrity.ps1", $diSuite.status, $diSuite.passed, $diSuite.seconds) -ForegroundColor Green
    }
    $m4PresentCount = 0
    $m4TotalCount = @($g["m4_suites"]).Count
    foreach ($m4 in @($g["m4_suites"])) {
        if ($m4.present) { $m4PresentCount += 1 }
        $m4StatusText = if ($m4.present) { "{0} ({1} passed, {2} ignored, {3:F2}s)" -f $m4.status, $m4.passed, $m4.ignored, $m4.seconds } else { "NOT_PRESENT (pending merge: {0})" -f $m4.file }
        $m4Color = if ($m4.present) { "Green" } else { "DarkYellow" }
        Write-Host ("      {0,-32} : {1}" -f $m4.suite, $m4StatusText) -ForegroundColor $m4Color
    }
    Write-Host ""

    Write-Host "  [3] Gate Suite Totals" -ForegroundColor Cyan
    Write-Host ("      {0,-32} : {1} suites PASS, {2} tests passed, 0 failed, {3} ignored ({4:F2}s)" -f "Gate aggregate", $g["total_suites_passed"], $g["total_passed"], $g["total_ignored"], $g["total_seconds"]) -ForegroundColor Green
    Write-Host ""

    Write-Host "  [4] Performance & Regression Warnings" -ForegroundColor Cyan
    Write-Host ("      {0,-32} : {1} core benches, {2} regression suites ({3} passed, {4} ignored)" -f "Core perf (--release)", $coreBenchCount, $perfRegSuites.Count, $perfRegPassed, $perfRegIgnored) -ForegroundColor Green
    $appPerfText = if ($SkipApp) { "SKIPPED (-SkipAppPerf)" } else { "{0} app benches PASS" -f $appBenchCount }
    $appPerfColor = if ($SkipApp) { "Yellow" } else { "Green" }
    Write-Host ("      {0,-32} : {1} (total perf {2:F2}s)" -f "App perf (--release)", $appPerfText, $p["total_seconds"]) -ForegroundColor $appPerfColor
    Write-Host ("      {0,-32} : time >{1:F0}% (base >={2:F1}ms), mem >{3:F0}%" -f "Warning thresholds", $TimeWarnPct, $MinMs, $MemWarnPct) -ForegroundColor Gray
    if ($null -eq $Comparison) {
        Write-Host ("      {0,-32} : SKIPPED (no baseline)" -f "Perf warnings count") -ForegroundColor Gray
    } else {
        $perfWarnColor = if ($perfWarnCount -eq 0) { "Green" } else { "Yellow" }
        Write-Host ("      {0,-32} : {1}" -f "Perf warnings count", $perfWarnCount) -ForegroundColor $perfWarnColor
    }
    if ($perfWarnCount -gt 0) {
        foreach ($pw in @($Comparison["perf_warnings"])) {
            Write-Host ("        - {0}" -f $pw) -ForegroundColor Yellow
        }
    }
    Write-Host ""
    Write-Host "--------------------------------------------------------------------------------" -ForegroundColor Cyan
    Write-Host ("  FINAL VERDICT : {0} -- {1}" -f $verdict, $verdictDetail) -ForegroundColor $verdictColor
    Write-Host "================================================================================" -ForegroundColor Cyan
    Write-Host ""

    return [ordered]@{
        verdict                = $verdict
        detail                 = $verdictDetail
        baseline_path          = $baselineLabel
        strict_ratchet         = [bool]$g["strict_ratchet"]
        structural_regressions = $structWarnCount
        perf_warnings          = $perfWarnCount
        gate_suites_passed     = [int]$g["total_suites_passed"]
        gate_tests_passed      = [int]$g["total_passed"]
        gate_tests_ignored     = [int]$g["total_ignored"]
        m4_suites_present      = $m4PresentCount
        m4_suites_total        = $m4TotalCount
        core_wave_bench_count  = $coreBenchCount
        core_perf_reg_passed   = $perfRegPassed
        app_wave_bench_count   = $appBenchCount
        skip_app_perf          = $SkipApp
    }
}

$commit = (& git -C $WorktreePath rev-parse HEAD).Trim()
$shortCommit = (& git -C $WorktreePath rev-parse --short=8 HEAD).Trim()
$branch = (& git -C $WorktreePath rev-parse --abbrev-ref HEAD).Trim()
$rustcVer = (& rustc --version).Trim()
$osVer = [System.Environment]::OSVersion.VersionString

$report = [ordered]@{
    schema_version = 1
    mode           = $Mode
    timestamp_utc  = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    commit         = $commit
    short_commit   = $shortCommit
    branch         = $branch
    environment    = [ordered]@{
        rustc      = $rustcVer
        os         = $osVer
        cpu_count  = [System.Environment]::ProcessorCount
    }
}

$runMetrics = ($Mode -eq "Metrics" -or $Mode -eq "All" -or $Mode -eq "Release")
$runGate = ($Mode -eq "Gate" -or $Mode -eq "All" -or $Mode -eq "Release")
$runPerf = ($Mode -eq "Perf" -or $Mode -eq "All" -or $Mode -eq "Release")

$effectiveCompareJson = $CompareJson
if ([string]::IsNullOrWhiteSpace($effectiveCompareJson)) {
    if ($Mode -eq "Release") {
        $defaultBaseline = Join-Path $WorktreePath "docs\architecture-baseline-m0.json"
        if (Test-Path -LiteralPath $defaultBaseline) {
            $effectiveCompareJson = $defaultBaseline
            Write-Host ("==> [Release] Using default baseline for comparison: {0}" -f $effectiveCompareJson) -ForegroundColor Cyan
        }
    } elseif ($Mode -eq "Metrics") {
        $defaultStruct = Join-Path $WorktreePath "docs\architecture-baseline-structural.json"
        if (Test-Path -LiteralPath $defaultStruct) {
            $effectiveCompareJson = $defaultStruct
        }
    }
}

if ($runMetrics) {
    $report["metrics"] = Collect-StructuralMetrics -RepoRoot $WorktreePath
}
$prevCargoTargetDir = [Environment]::GetEnvironmentVariable("CARGO_TARGET_DIR", "Process")
try {
    if ($runGate -or $Mode -eq "Fast" -or $runPerf) {
        $verifyTarget = Resolve-CellanVerifyTargetDir $WorktreePath
        [void][IO.Directory]::CreateDirectory($verifyTarget)
        [Environment]::SetEnvironmentVariable("CARGO_TARGET_DIR", $verifyTarget, "Process")
    }
    if ($runGate -or $Mode -eq "Fast") {
        $prevBase = $env:CELLAN_ARCH_DIFF_BASE
        try {
            if (!$DiffBase) { $DiffBase = $prevBase }
            if (!$DiffBase) {
                # Prefer the fork point. A clean main/release checkout still checks its last commit.
                $DiffBase = & git -C $WorktreePath merge-base HEAD refs/remotes/origin/main
                if ($LASTEXITCODE -ne 0 -or !$DiffBase) { throw "Fetch origin/main or pass -DiffBase <commit>" }
                if ($DiffBase -eq $commit -and !(& git -C $WorktreePath status --porcelain)) { $DiffBase = "HEAD^" }
            }
            $base = & git -C $WorktreePath rev-parse --verify --end-of-options "$DiffBase^{commit}"
            if ($LASTEXITCODE -ne 0 -or $base -notmatch '^[0-9a-f]{40}$') { throw "Invalid -DiffBase $DiffBase" }
            $env:CELLAN_ARCH_DIFF_BASE = $base
            $report["diff_base"] = $base
            Write-Host "==> [Admission] Base $base -> $commit and worktree"
            if ($Mode -eq "Fast") {
                $report["fast"] = Run-FastSuites -RepoRoot $WorktreePath
            } else {
                $report["gate"] = Run-GateSuites -RepoRoot $WorktreePath
            }
        } finally {
            $env:CELLAN_ARCH_DIFF_BASE = $prevBase
        }
    }
    if ($runPerf) {
        $report["perf"] = Run-PerfBaseline -RepoRoot $WorktreePath -SkipApp ([bool]$SkipAppPerf) -FatLto ([bool]$FatLtoPerf)
    }
} finally {
    [Environment]::SetEnvironmentVariable("CARGO_TARGET_DIR", $prevCargoTargetDir, "Process")
}

$comparison = $null
if (-not [string]::IsNullOrWhiteSpace($effectiveCompareJson)) {
    $cmpFull = if ([System.IO.Path]::IsPathRooted($effectiveCompareJson)) { $effectiveCompareJson } else { [System.IO.Path]::GetFullPath((Join-Path (Get-Location).Path $effectiveCompareJson)) }
    $comparison = Compare-AgainstBaseline -Current $report -BaselinePath $cmpFull `
        -TimeWarnPct $PerfTimeWarnPct -MemWarnPct $PerfMemWarnPct -MinMs $PerfMinMs
}

if ($Mode -eq "Release") {
    $report["release_summary"] = Write-ReleaseGoNoGoSummary `
        -Report $report `
        -Comparison $comparison `
        -SkipApp ([bool]$SkipAppPerf) `
        -FailOnReg ([bool]$FailOnRegression) `
        -TimeWarnPct $PerfTimeWarnPct `
        -MemWarnPct $PerfMemWarnPct `
        -MinMs $PerfMinMs
}

if (-not [string]::IsNullOrWhiteSpace($OutJson)) {
    $outFull = if ([System.IO.Path]::IsPathRooted($OutJson)) { $OutJson } else { [System.IO.Path]::GetFullPath((Join-Path (Get-Location).Path $OutJson)) }
    $outParent = Split-Path -Parent $outFull
    if ($outParent) {
        New-Item -ItemType Directory -Force -Path $outParent | Out-Null
    }
    $json = $report | ConvertTo-Json -Depth 12
    [System.IO.File]::WriteAllText($outFull, $json + "`n", (New-Object System.Text.UTF8Encoding($false)))
    Write-Host ("==> Wrote baseline snapshot JSON: {0}" -f $outFull) -ForegroundColor Cyan
}

if ($null -ne $comparison) {
    if ($FailOnRegression -and $comparison.total_warnings -gt 0) {
        Write-Host ("FAILED: {0} regression warning(s) detected with -FailOnRegression." -f $comparison.total_warnings) -ForegroundColor Red
        exit 2
    }
    if ($Mode -eq "Release" -and @($comparison["structural_warnings"]).Count -gt 0) {
        Write-Host ("FAILED: {0} structural regression(s) detected in Release acceptance mode." -f @($comparison["structural_warnings"]).Count) -ForegroundColor Red
        exit 2
    }
}

Write-Host ("Done: CELLAN architecture gate ({0}) @ {1}" -f $Mode, $shortCommit) -ForegroundColor Green
exit 0
