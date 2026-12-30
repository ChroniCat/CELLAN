#requires -Version 5.1
<#
.SYNOPSIS
    CELLAN BIFF8 (.xls) M4 可复用发布门禁脚本（PowerShell 5.1）。

.DESCRIPTION
    支持两种模式：
    - Offline（默认）：在禁用 Office COM 的纯 Rust 环境下运行全量 BIFF8/XLS 单元与集成回归（含 M0–M4、伪 .xls、加密与安全守卫）以及 crates/app .xls 相关测试。
    - Full：先运行全部 Offline 门禁，再分别在独立进程中执行实机 WPS（主）+ Excel（辅）纯 CELLAN 发布矩阵与 Office COM 辅助边界测试，合并输出结构化 JSON 台账与 Markdown 门禁报告。

    只要任一测试套件或台账条目出现 FAIL（或缺少预期用例、违反逐场景台账契约），脚本返回非零退出码。
#>
[CmdletBinding()]
param(
    [ValidateSet('Offline', 'Full')]
    [string]$Mode = 'Offline',
    [string]$TargetDir = '',
    [string]$TempDir = '',
    [string]$LedgerJsonOut = '',
    [string]$ReportMdOut = '',
    [switch]$Online,
    [switch]$RequireCleanTree
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Write-Utf8NoBom([string]$Path, [string]$Text) {
    $parent = Split-Path -Parent $Path
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        [void](New-Item -ItemType Directory -Force -Path $parent)
    }
    $enc = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText($Path, $Text, $enc)
}

function Ensure-CargoOnPath {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if (Test-Path -LiteralPath $cargoBin) {
        $parts = @($env:PATH -split ';')
        $found = $false
        foreach ($p in $parts) {
            if ($p.TrimEnd('\').Equals($cargoBin.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
                $found = $true
                break
            }
        }
        if (-not $found) {
            $env:PATH = "$cargoBin;$env:PATH"
        }
    }
}

function Parse-CargoTestSummary([string[]]$Lines) {
    $passed = 0
    $failed = 0
    $ignored = 0
    $matchedLines = 0
    foreach ($line in $Lines) {
        if ($line -match 'test result:\s+\w+\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;') {
            $passed += [int]$Matches[1]
            $failed += [int]$Matches[2]
            $ignored += [int]$Matches[3]
            $matchedLines += 1
        }
    }
    return [pscustomobject]@{
        passed       = $passed
        failed       = $failed
        ignored      = $ignored
        matchedLines = $matchedLines
    }
}

function Invoke-CargoStep {
    param(
        [Parameter(Mandatory = $true)][string]$Label,
        [Parameter(Mandatory = $true)][string]$Group,
        [Parameter(Mandatory = $true)][string[]]$CargoArgs,
        [bool]$RequirePositivePassed = $true,
        [bool]$StreamOutput = $false
    )

    Write-Host ("==> [{0}] {1}" -f $Group, $Label) -ForegroundColor Cyan
    Assert-M4Candidate "before $Label"
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevEap = $ErrorActionPreference
    $lines = @()
    $exitCode = 0
    try {
        $ErrorActionPreference = 'Continue'
        if ($StreamOutput) {
            $raw = & cargo @CargoArgs 2>&1 | ForEach-Object {
                $s = $_.ToString()
                Write-Host $s
                $s
            }
            $lines = @($raw)
        } else {
            $raw = & cargo @CargoArgs 2>&1
            $lines = @($raw | ForEach-Object { $_.ToString() })
        }
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    $sw.Stop()
    Assert-M4Candidate "after $Label"

    $stats = Parse-CargoTestSummary -Lines $lines
    $ok = ($exitCode -eq 0) -and ($stats.failed -eq 0)
    if ($RequirePositivePassed -and $stats.passed -le 0) {
        $ok = $false
    }

    if (-not $ok) {
        if (-not $StreamOutput) {
            foreach ($ln in $lines) {
                Write-Host $ln
            }
        }
        Write-Host ("FAIL [{0}] {1}: exit={2}, passed={3}, failed={4}, ignored={5} ({6:N2}s)" -f `
            $Group, $Label, $exitCode, $stats.passed, $stats.failed, $stats.ignored, $sw.Elapsed.TotalSeconds) -ForegroundColor Red
    } else {
        Write-Host ("PASS [{0}] {1}: passed={2}, failed={3}, ignored={4} ({5:N2}s)" -f `
            $Group, $Label, $stats.passed, $stats.failed, $stats.ignored, $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    }

    return [pscustomobject]@{
        suite     = $Label
        group     = $Group
        status    = $(if ($ok) { 'PASS' } else { 'FAIL' })
        exit_code = $exitCode
        passed    = $stats.passed
        failed    = $stats.failed
        ignored   = $stats.ignored
        elapsed_s = [math]::Round($sw.Elapsed.TotalSeconds, 2)
    }
}

function Get-RowValue($Obj, [string]$Prop, [string]$DefaultVal = 'NA') {
    if ($null -eq $Obj) { return $DefaultVal }
    if ($Obj -is [System.Collections.IDictionary]) {
        if (-not $Obj.Contains($Prop)) { return $DefaultVal }
        $v = $Obj[$Prop]
        if ($null -eq $v) { return $DefaultVal }
        $s = [string]$v
        if ([string]::IsNullOrWhiteSpace($s)) { return $DefaultVal }
        return $s.Trim()
    }
    $p = $Obj.PSObject.Properties[$Prop]
    if ($null -eq $p -or $null -eq $p.Value) { return $DefaultVal }
    $s = [string]$p.Value
    if ([string]::IsNullOrWhiteSpace($s)) { return $DefaultVal }
    return $s.Trim()
}

function Merge-StatusField([string]$Existing, [string]$Incoming) {
    $a = if ($null -eq $Existing) { '' } else { $Existing.Trim() }
    $b = if ($null -eq $Incoming) { '' } else { $Incoming.Trim() }
    if ($a -ceq $b) { return $a }
    if ($a -ceq 'FAIL' -or $b -ceq 'FAIL') { return 'FAIL' }
    $aDisp = if ([string]::IsNullOrEmpty($a)) { '<empty>' } else { $a }
    $bDisp = if ([string]::IsNullOrEmpty($b)) { '<empty>' } else { $b }
    return "CONFLICT($aDisp|$bDisp)"
}

function Read-LedgerRows([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) {
        throw "未找到实机台账输出文件：$Path"
    }
    $raw = Get-Content -LiteralPath $Path -Raw -Encoding UTF8
    if ([string]::IsNullOrWhiteSpace($raw)) {
        throw "实机台账输出文件为空：$Path"
    }
    $obj = $raw | ConvertFrom-Json
    $rowsProp = $obj.PSObject.Properties['rows']
    if ($null -eq $rowsProp) {
        $rowsProp = $obj.PSObject.Properties['entries']
    }
    if ($null -eq $rowsProp -or $null -eq $rowsProp.Value) {
        throw "实机台账 JSON 缺少 rows 数组：$Path"
    }
    return @($rowsProp.Value)
}

function Merge-LedgerRows([object[]]$PureRows = @(), [object[]]$ComRows = @()) {
    $ordered = [System.Collections.Specialized.OrderedDictionary]::new([System.StringComparer]::OrdinalIgnoreCase)

    $ingest = {
        param([object[]]$Batch)
        if ($null -eq $Batch) { return }
        foreach ($r in $Batch) {
            if ($null -eq $r) { continue }
            $id = Get-RowValue $r 'id' ''
            if ([string]::IsNullOrWhiteSpace($id)) {
                throw "台账条目缺少 id 字段"
            }
            $rowObj = [pscustomobject]@{
                id                    = $id
                category              = Get-RowValue $r 'category' 'uncategorized'
                fixture               = Get-RowValue $r 'fixture' ''
                scenario              = Get-RowValue $r 'scenario' ''
                pure_cellan           = Get-RowValue $r 'pure_cellan' ''
                office_com            = Get-RowValue $r 'office_com' ''
                wps12                 = Get-RowValue $r 'wps12' ''
                excel16               = Get-RowValue $r 'excel16' ''
                external_resave_cycle = Get-RowValue $r 'external_resave_cycle' ''
                notes                 = Get-RowValue $r 'notes' ''
            }
            if (-not $ordered.Contains($id)) {
                $ordered[$id] = $rowObj
            } else {
                $cur = $ordered[$id]
                $cur.pure_cellan = Merge-StatusField $cur.pure_cellan $rowObj.pure_cellan
                $cur.office_com = Merge-StatusField $cur.office_com $rowObj.office_com
                $cur.wps12 = Merge-StatusField $cur.wps12 $rowObj.wps12
                $cur.excel16 = Merge-StatusField $cur.excel16 $rowObj.excel16
                $cur.external_resave_cycle = Merge-StatusField $cur.external_resave_cycle $rowObj.external_resave_cycle
                if ($rowObj.notes -and -not $cur.notes.Contains($rowObj.notes)) {
                    if ([string]::IsNullOrWhiteSpace($cur.notes)) {
                        $cur.notes = $rowObj.notes
                    } else {
                        $cur.notes = "$($cur.notes); $($rowObj.notes)"
                    }
                }
            }
        }
    }

    & $ingest $PureRows
    & $ingest $ComRows

    $merged = @()
    foreach ($k in $ordered.Keys) {
        $merged += $ordered[$k]
    }
    return $merged
}

function Get-LiveLedgerContracts {
    $contracts = [System.Collections.Specialized.OrderedDictionary]::new([System.StringComparer]::OrdinalIgnoreCase)
    $contracts['M4-01'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+CELLAN', 'WPS+EXCEL+CELLAN')
    }
    $contracts['M4-02'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-03'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+CELLAN', 'WPS+EXCEL+CELLAN')
    }
    $contracts['M4-04'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-05'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+EXCEL+CELLAN')
    }
    $contracts['M4-06'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+CELLAN', 'WPS+EXCEL+CELLAN')
    }
    $contracts['M4-07'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+CELLAN', 'WPS+EXCEL+CELLAN')
    }
    $contracts['M4-08'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('WPS+CELLAN', 'WPS+EXCEL+CELLAN')
    }
    $contracts['M4-09a'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-09b'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS', 'LIMITATION')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-10'] = [ordered]@{
        pure_cellan           = @('PURE_CELLAN_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-11'] = [ordered]@{
        pure_cellan           = @('PROTECTED_REFUSE_PASS')
        office_com            = @('NA')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-12'] = [ordered]@{
        pure_cellan           = @('PROTECTED_REFUSE_PASS')
        office_com            = @('NA')
        wps12                 = @('NA')
        excel16               = @('NA')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-COM-01'] = [ordered]@{
        pure_cellan           = @('PROTECTED_REFUSE_PASS')
        office_com            = @('OFFICE_COM_ASSISTED_PASS')
        wps12                 = @('PASS')
        excel16               = @('PASS')
        external_resave_cycle = @('NA')
    }
    $contracts['M4-COM-02'] = [ordered]@{
        pure_cellan           = @('PROTECTED_REFUSE_PASS')
        office_com            = @('OFFICE_COM_ASSISTED_PASS')
        wps12                 = @('PASS')
        excel16               = @('SKIP', 'PASS')
        external_resave_cycle = @('NA')
    }
    return $contracts
}

function Get-ExpectedLiveScenarioIds {
    $contracts = Get-LiveLedgerContracts
    $ids = @()
    foreach ($k in $contracts.Keys) {
        $ids += [string]$k
    }
    return $ids
}

function Test-ExpectedLedgerIds([object[]]$Rows, [string[]]$ExpectedIds) {
    $Rows = @($Rows)
    $ExpectedIds = @($ExpectedIds)
    $present = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($r in $Rows) {
        $id = Get-RowValue $r 'id' ''
        if (-not [string]::IsNullOrWhiteSpace($id)) {
            [void]$present.Add($id)
        }
    }
    $missing = @()
    foreach ($exp in $ExpectedIds) {
        if (-not $present.Contains($exp)) {
            $missing += $exp
        }
    }
    return [pscustomobject]@{
        ok             = ($missing.Count -eq 0)
        expected_count = $ExpectedIds.Count
        actual_count   = $Rows.Count
        missing        = @($missing)
    }
}

function Test-LiveLedgerContracts([object[]]$Rows) {
    $Rows = @($Rows)
    $contracts = Get-LiveLedgerContracts
    $statusFields = @('pure_cellan', 'office_com', 'wps12', 'excel16', 'external_resave_cycle')

    $seenRows = [System.Collections.Specialized.OrderedDictionary]::new([System.StringComparer]::OrdinalIgnoreCase)
    $violatedSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    $missingIds = @()
    $unknownIds = @()
    $duplicateIds = @()
    $violations = @()

    for ($i = 0; $i -lt $Rows.Count; $i++) {
        $r = $Rows[$i]
        $id = Get-RowValue $r 'id' ''
        if ([string]::IsNullOrWhiteSpace($id)) {
            $violations += ("row[{0}]: missing or empty id" -f $i)
            continue
        }

        if (-not $contracts.Contains($id)) {
            $unknownIds += $id
            [void]$violatedSet.Add($id)
            $violations += ("{0}: unknown scenario id (not in expected 15-scenario M4 contract)" -f $id)
            continue
        }

        if ($seenRows.Contains($id)) {
            $prev = $seenRows[$id]
            $conflicts = @()
            foreach ($field in $statusFields) {
                $vPrev = Get-RowValue $prev $field ''
                $vCur = Get-RowValue $r $field ''
                if ($vPrev -cne $vCur) {
                    $dPrev = if ([string]::IsNullOrEmpty($vPrev)) { '<empty>' } else { $vPrev }
                    $dCur = if ([string]::IsNullOrEmpty($vCur)) { '<empty>' } else { $vCur }
                    $conflicts += ("{0}: '{1}' vs '{2}'" -f $field, $dPrev, $dCur)
                }
            }
            if ($duplicateIds -notcontains $id) { $duplicateIds += $id }
            [void]$violatedSet.Add($id)
            if ($conflicts.Count -gt 0) {
                $violations += ("{0}: duplicate conflicting row ({1})" -f $id, ($conflicts -join '; '))
            } else {
                $violations += ("{0}: duplicate scenario row" -f $id)
            }
            continue
        }

        $seenRows[$id] = $r
        $rule = $contracts[$id]
        $rowProblems = @()
        foreach ($field in $statusFields) {
            $actual = Get-RowValue $r $field ''
            $allowed = @($rule[$field])
            if ([string]::IsNullOrEmpty($actual)) {
                $rowProblems += ("{0}='<empty>' (allowed: {1})" -f $field, ($allowed -join '|'))
            } elseif ($actual.StartsWith('CONFLICT(', [System.StringComparison]::Ordinal)) {
                $rowProblems += ("{0}='{1}' [duplicate conflict] (allowed: {2})" -f $field, $actual, ($allowed -join '|'))
            } elseif ($allowed -cnotcontains $actual) {
                $rowProblems += ("{0}='{1}' (allowed: {2})" -f $field, $actual, ($allowed -join '|'))
            }
        }
        if ($rowProblems.Count -gt 0) {
            [void]$violatedSet.Add($id)
            $violations += ("{0}: {1}" -f $id, ($rowProblems -join '; '))
        }
    }

    foreach ($exp in $contracts.Keys) {
        if (-not $seenRows.Contains($exp)) {
            $missingIds += [string]$exp
            [void]$violatedSet.Add([string]$exp)
            $violations += ("{0}: missing required scenario row" -f $exp)
        }
    }

    $violatedIds = @()
    foreach ($vid in $violatedSet) {
        $violatedIds += [string]$vid
    }

    return [pscustomobject]@{
        ok             = ($violations.Count -eq 0)
        expected_count = $contracts.Count
        actual_count   = $Rows.Count
        violated_ids   = @($violatedIds)
        missing_ids    = @($missingIds)
        unknown_ids    = @($unknownIds)
        duplicate_ids  = @($duplicateIds)
        violations     = @($violations)
    }
}

function Assert-M4Candidate([string]$Phase) {
    if (!$gitState.git_dirty) {
        Assert-CellanCandidate $repoRoot $gitState.commit $Phase
        return
    }
    # An initially dirty diagnostic can never be a clean admission, even if the
    # list of paths is stable. Do not present it as evidence for a commit.
    $now = Get-CellanCandidateState $repoRoot
    if ($gitState.commit -cne $now.commit -or
        ($gitState.dirty_entries -join [char]10) -cne ($now.dirty_entries -join [char]10)) {
        throw "Diagnostic inputs changed during $Phase"
    }
}

function Compute-LiveSummary([object[]]$Rows) {
    $Rows = @($Rows)
    $purePass = 0
    $comPass = 0
    $refusePass = 0
    $failRows = 0
    $wpsPass = 0
    $wpsLim = 0
    $wpsSkip = 0
    $wpsNa = 0
    $wpsFail = 0
    $xlPass = 0
    $xlLim = 0
    $xlSkip = 0
    $xlNa = 0
    $xlFail = 0

    foreach ($r in $Rows) {
        $isFail = ($r.pure_cellan -ceq 'FAIL') -or ($r.office_com -ceq 'FAIL') -or `
                  ($r.wps12 -ceq 'FAIL') -or ($r.excel16 -ceq 'FAIL') -or `
                  ($r.external_resave_cycle -ceq 'FAIL') -or `
                  ($r.pure_cellan -like 'CONFLICT(*') -or ($r.office_com -like 'CONFLICT(*') -or `
                  ($r.wps12 -like 'CONFLICT(*') -or ($r.excel16 -like 'CONFLICT(*') -or `
                  ($r.external_resave_cycle -like 'CONFLICT(*')
        if ($isFail) { $failRows += 1 }
        if ($r.pure_cellan -ceq 'PURE_CELLAN_PASS') { $purePass += 1 }
        if ($r.office_com -ceq 'OFFICE_COM_ASSISTED_PASS') { $comPass += 1 }
        if ($r.pure_cellan -ceq 'PROTECTED_REFUSE_PASS' -or $r.office_com -ceq 'PROTECTED_REFUSE_PASS') { $refusePass += 1 }

        switch -CaseSensitive ($r.wps12) {
            'PASS'       { $wpsPass += 1 }
            'LIMITATION' { $wpsLim += 1 }
            'SKIP'       { $wpsSkip += 1 }
            'NA'         { $wpsNa += 1 }
            'FAIL'       { $wpsFail += 1 }
        }
        switch -CaseSensitive ($r.excel16) {
            'PASS'       { $xlPass += 1 }
            'LIMITATION' { $xlLim += 1 }
            'SKIP'       { $xlSkip += 1 }
            'NA'         { $xlNa += 1 }
            'FAIL'       { $xlFail += 1 }
        }
    }

    return [pscustomobject]@{
        total_rows               = $Rows.Count
        PURE_CELLAN_PASS         = $purePass
        OFFICE_COM_ASSISTED_PASS = $comPass
        PROTECTED_REFUSE_PASS    = $refusePass
        FAIL                     = $failRows
        wps12_pass               = $wpsPass
        wps12_limitation         = $wpsLim
        wps12_skip               = $wpsSkip
        wps12_na                 = $wpsNa
        wps12_fail               = $wpsFail
        excel16_pass             = $xlPass
        excel16_limitation       = $xlLim
        excel16_skip             = $xlSkip
        excel16_na               = $xlNa
        excel16_fail             = $xlFail
    }
}

function Escape-MdCell([string]$s) {
    if ($null -eq $s) { return '' }
    return (($s -replace '\|', '\|') -replace "`r?`n", ' ')
}

function Build-MarkdownReport {
    param(
        [string]$CommitSha,
        [bool]$GitDirty = $false,
        [int]$GitDirtyCount = 0,
        [bool]$RequireClean = $false,
        [string]$TimestampUtc,
        [string]$GateMode,
        [object[]]$SuiteResults,
        [object]$OfflineSummary,
        [object[]]$LiveRows,
        [object]$LiveSummary,
        [string[]]$MissingExpectedIds = @(),
        [string[]]$ContractViolations = @(),
        [bool]$OverallPass
    )

    $LiveRows = @($LiveRows)
    $SuiteResults = @($SuiteResults)
    $MissingExpectedIds = @($MissingExpectedIds)
    $ContractViolations = @($ContractViolations)
    $treeBadge = if ($GitDirty) { "DIRTY ($GitDirtyCount paths)" } else { 'clean' }
    $sb = [System.Text.StringBuilder]::new()
    [void]$sb.AppendLine('# CELLAN BIFF8 (.xls) M4 发布门禁报告')
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine("- **状态**: $(if ($OverallPass) { 'PASS' } else { 'FAIL' })")
    [void]$sb.AppendLine("- **模式**: ``$GateMode``")
    [void]$sb.AppendLine("- **Git 提交**: ``$CommitSha``（工作区：``$treeBadge``$(if ($RequireClean) { '，已启用 `-RequireCleanTree`' } else { '' })）")
    [void]$sb.AppendLine("- **生成时间 (UTC)**: ``$TimestampUtc``")
    if ($GitDirty) {
        [void]$sb.AppendLine("- **脏工作区标记**: ``git_dirty = true``（共 $GitDirtyCount 项未提交/未跟踪改动；正式签发前请提交并开启 ``-RequireCleanTree`` 复跑）")
    }
    if ($MissingExpectedIds.Count -gt 0) {
        [void]$sb.AppendLine("- **缺失预期场景 ID**: ``$($MissingExpectedIds -join ', ')``")
    }
    if ($ContractViolations.Count -gt 0) {
        [void]$sb.AppendLine("- **台账契约违例（$($ContractViolations.Count) 项）**:")
        foreach ($v in $ContractViolations) {
            [void]$sb.AppendLine("  - ``$(Escape-MdCell $v)``")
        }
    }
    [void]$sb.AppendLine('')

    [void]$sb.AppendLine('## 1. 离线纯 Rust 门禁（`sheetcore` + `app`）')
    [void]$sb.AppendLine('')
    [void]$sb.AppendLine(("- 套件汇总：**{0}/{1} PASS**，通过用例 **{2}**，失败 **{3}**，忽略 **{4}**" -f `
        $OfflineSummary.suites_passed, $OfflineSummary.suites_total, $OfflineSummary.total_passed, $OfflineSummary.total_failed, $OfflineSummary.total_ignored))
    [void]$sb.AppendLine('')
    $offlineSuites = @($SuiteResults | Where-Object { $_.group -notlike 'live-*' })
    $liveRunnerSuites = @($SuiteResults | Where-Object { $_.group -like 'live-*' })
    [void]$sb.AppendLine('| 分组 | 套件 | 状态 | Passed | Failed | Ignored | 耗时 (s) |')
    [void]$sb.AppendLine('|---|---|---|---:|---:|---:|---:|')
    foreach ($s in $offlineSuites) {
        [void]$sb.AppendLine(("| {0} | ``{1}`` | {2} | {3} | {4} | {5} | {6} |" -f `
            (Escape-MdCell $s.group), (Escape-MdCell $s.suite), $s.status, $s.passed, $s.failed, $s.ignored, $s.elapsed_s))
    }

    if ($liveRunnerSuites.Count -gt 0 -or ($null -ne $LiveSummary -and $LiveRows.Count -gt 0)) {
        [void]$sb.AppendLine('')
        [void]$sb.AppendLine('## 2. 实机宿主验证台账（WPS 主 / Excel 辅）')
        [void]$sb.AppendLine('')
        foreach ($ls in $liveRunnerSuites) {
            [void]$sb.AppendLine(("- 实机测试进程 ``{0}``：**{1}**（passed={2}, failed={3}, 耗时 {4}s）" -f `
                (Escape-MdCell $ls.suite), $ls.status, $ls.passed, $ls.failed, $ls.elapsed_s))
        }
        if ($null -ne $LiveSummary -and $LiveRows.Count -gt 0) {
            [void]$sb.AppendLine(("- 3 类结果统计：``PURE_CELLAN_PASS`` = **{0}** | ``OFFICE_COM_ASSISTED_PASS`` = **{1}** | ``PROTECTED_REFUSE_PASS`` = **{2}** | ``FAIL`` = **{3}**（共 **{4}** 项）" -f `
                $LiveSummary.PURE_CELLAN_PASS, $LiveSummary.OFFICE_COM_ASSISTED_PASS, $LiveSummary.PROTECTED_REFUSE_PASS, $LiveSummary.FAIL, $LiveSummary.total_rows))
            [void]$sb.AppendLine(("- 宿主结论统计：WPS（PASS={0}, LIMITATION={1}, SKIP={2}, NA={3}, FAIL={4}）；Excel（PASS={5}, LIMITATION={6}, SKIP={7}, NA={8}, FAIL={9}）" -f `
                $LiveSummary.wps12_pass, $LiveSummary.wps12_limitation, $LiveSummary.wps12_skip, $LiveSummary.wps12_na, $LiveSummary.wps12_fail, `
                $LiveSummary.excel16_pass, $LiveSummary.excel16_limitation, $LiveSummary.excel16_skip, $LiveSummary.excel16_na, $LiveSummary.excel16_fail))
            [void]$sb.AppendLine('')
            [void]$sb.AppendLine('| ID | 分类 | 样本 | 场景 | 纯 CELLAN | Office COM 辅助 | WPS | Excel | 外部重存回环 | 备注 |')
            [void]$sb.AppendLine('|---|---|---|---|---|---|---|---|---|---|')
            foreach ($r in $LiveRows) {
                [void]$sb.AppendLine(("| {0} | ``{1}`` | ``{2}`` | {3} | ``{4}`` | ``{5}`` | ``{6}`` | ``{7}`` | ``{8}`` | {9} |" -f `
                    (Escape-MdCell $r.id), (Escape-MdCell $r.category), (Escape-MdCell $r.fixture), `
                    (Escape-MdCell $r.scenario), (Escape-MdCell $r.pure_cellan), (Escape-MdCell $r.office_com), `
                    (Escape-MdCell $r.wps12), (Escape-MdCell $r.excel16), (Escape-MdCell $r.external_resave_cycle), `
                    (Escape-MdCell $r.notes)))
            }
        }
    }

    return $sb.ToString()
}

if ($MyInvocation.InvocationName -eq '.') {
    return
}

$repoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'candidate-state.ps1')
$savedTarget = $env:CARGO_TARGET_DIR
$savedTemp = $env:TEMP
$savedTmp = $env:TMP
$savedLedgerEnv = $env:CELLAN_M4_LEDGER_OUT

$tempLedgerFiles = @()
$suiteResults = @()
$liveRows = @()
$liveSummary = $null
$overallPass = $true

Push-Location $repoRoot
try {
    Ensure-CargoOnPath

    if (-not [string]::IsNullOrWhiteSpace($TargetDir)) {
        if (-not (Test-Path -LiteralPath $TargetDir)) {
            [void](New-Item -ItemType Directory -Force -Path $TargetDir)
        }
        $env:CARGO_TARGET_DIR = $TargetDir
    }
    if (-not [string]::IsNullOrWhiteSpace($TempDir)) {
        if (-not (Test-Path -LiteralPath $TempDir)) {
            [void](New-Item -ItemType Directory -Force -Path $TempDir)
        }
        $env:TEMP = $TempDir
        $env:TMP = $TempDir
    }

    $workTemp = if (-not [string]::IsNullOrWhiteSpace($TempDir)) { $TempDir } else { [System.IO.Path]::GetTempPath() }
    $testArgs = @('test','--locked')
    if (!$Online) { $testArgs += '--offline' }

    $gitState = Get-CellanCandidateState $repoRoot
    $commitSha = $gitState.commit
    $gitDirty = [bool]$gitState.git_dirty
    $gitDirtyCount = [int]$gitState.dirty_count
    $gitDirtyEntries = @($gitState.dirty_entries)
    $missingExpectedIds = @()
    $contractViolations = @()
    $timestampUtc = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')

    Write-Host "============================================================" -ForegroundColor White
    Write-Host "CELLAN BIFF8 (.xls) M4 Release Gate" -ForegroundColor White
    Write-Host "  Mode      : $Mode"
    Write-Host "  Worktree  : $repoRoot"
    Write-Host ("  Commit    : {0} ({1})" -f $commitSha, $(if ($gitDirty) { "DIRTY: $gitDirtyCount paths" } else { 'clean' })) -ForegroundColor $(if ($gitDirty) { 'Yellow' } else { 'White' })
    Write-Host "  TargetDir : $($env:CARGO_TARGET_DIR)"
    Write-Host "  TempDir   : $($env:TEMP)"
    if ($RequireCleanTree) {
        Write-Host "  CleanTree : REQUIRED (-RequireCleanTree)" -ForegroundColor Cyan
    }
    Write-Host "============================================================" -ForegroundColor White

    if ($RequireCleanTree -and $gitDirty) {
        Write-Host ("ERROR: 工作区存在 {0} 项未提交/未跟踪改动，且已启用 -RequireCleanTree，门禁中止：" -f $gitDirtyCount) -ForegroundColor Red
        foreach ($entry in ($gitDirtyEntries | Select-Object -First 20)) {
            Write-Host "  $entry" -ForegroundColor Red
        }
        $overallPass = $false
    }

    # 1. Pre-compile sheetcore BIFF8/XLS test binaries in a single parallel cargo pass
    $coreUnitFilters = @(
        'biff8_reloc',
        'biff8_rowblock',
        'biff8_structural',
        'xls_print_names',
        'xls_autofilter',
        'sort_filter::',
        'xls_cf',
        'xls_table',
        'xls_pseudo',
        'xls_formula',
        'xls_read',
        'crypto::biff'
    )
    $coreIntegrationSuites = @(
        'biff8_m0_baseline',
        'biff8_m1_varlen',
        'biff8_m2_objects',
        'biff8_m3_structural',
        'biff8_m4_release_matrix',
        'xls_pseudo_import',
        'biff8_sst_review_fixes',
        'biff8_structural_review_fixes',
        'xls_af_read_save_fixes',
        'xls_defined_name_scope',
        'biff8_rich_source',
        'biff8_validation',
        'biff8_semantic_roundtrip',
        'biff8_export_interop',
        'biff8_note_export',
        'biff8_rich_export',
        'biff_formula_state_machine',
        'biff_record_boundaries',
        'ui152_xls_protect',
        'xls_formula_cache',
        'xls_pagesetup_and_shapes',
        'save_password_and_biff',
        'office_file_compat',
        'format_contracts',
        'binary_boundaries',
        'format_audit_roundtrip'
    )

    if ($overallPass) {
        $prebuildArgs = $testArgs + @('-p', 'sheetcore', '--no-run', '--lib', '--test', 'core_biff8', '--test', 'core_io')
        $prebuildRes = Invoke-CargoStep -Label 'sheetcore::prebuild' -Group 'build' -CargoArgs $prebuildArgs -RequirePositivePassed $false
        if ($prebuildRes.status -ne 'PASS') {
            $overallPass = $false
            $suiteResults += $prebuildRes
        }
    }

    if ($overallPass) {
        foreach ($flt in $coreUnitFilters) {
            $argsList = $testArgs + @('-p', 'sheetcore', '--lib', $flt)
            $res = Invoke-CargoStep -Label "sheetcore::lib::$flt" -Group 'sheetcore-unit' -CargoArgs $argsList -RequirePositivePassed $true
            $suiteResults += $res
            if ($res.status -ne 'PASS') { $overallPass = $false }
        }

        foreach ($suite in $coreIntegrationSuites) {
            $hub = if ($suite -in @('format_contracts', 'format_audit_roundtrip')) { 'core_io' } else { 'core_biff8' }
            $argsList = $testArgs + @('-p', 'sheetcore', '--test', $hub, "${suite}::")
            $res = Invoke-CargoStep -Label "sheetcore::test::$suite" -Group 'sheetcore-int' -CargoArgs $argsList -RequirePositivePassed $true
            $suiteResults += $res
            if ($res.status -ne 'PASS') { $overallPass = $false }
        }

        # 2. crates/app .xls regression suites (glow feature, no default wgpu build overhead)
        $appPrebuildArgs = $testArgs + @('-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app', '--no-run')
        $appPrebuildRes = Invoke-CargoStep -Label 'app::prebuild' -Group 'build' -CargoArgs $appPrebuildArgs -RequirePositivePassed $false
        if ($appPrebuildRes.status -ne 'PASS') {
            $overallPass = $false
            $suiteResults += $appPrebuildRes
        } else {
            $appFilters = @(
                'xls_perf_ux_tests',
                'filter_choices::',
                'open_formula_tests::preserved_biff_reference_',
                'validation::tests::dv_dialog_open_smart_lookup_literal_list_quoting_and_xls_error_message',
                'validation::tests::split_biff8_rules_keep_the_same_validation_result',
                'doc_io::',
                'edit_regression_tests::load_banner_distinguishes_compat_inplace_biff_from_damaged_document',
                'm4_e2e_invariant_tests::m4_e2e_standalone_m1_m2_m3_pipeline_s0_s1_s2_s3_xlsx_xls_and_recalc_equivalence'
            )
            foreach ($flt in $appFilters) {
                $argsList = $testArgs + @('-p', 'app', '--no-default-features', '--features', 'glow', '--bin', 'app', $flt)
                $res = Invoke-CargoStep -Label "app::$flt" -Group 'app-xls' -CargoArgs $argsList -RequirePositivePassed $true
                $suiteResults += $res
                if ($res.status -ne 'PASS') { $overallPass = $false }
            }
        }
    }

    # Summarize offline suites
    $offPassedSuites = @($suiteResults | Where-Object { $_.status -eq 'PASS' }).Count
    $offTotalPassed = 0
    $offTotalFailed = 0
    $offTotalIgnored = 0
    foreach ($s in $suiteResults) {
        $offTotalPassed += $s.passed
        $offTotalFailed += $s.failed
        $offTotalIgnored += $s.ignored
    }
    $offlineSummary = [pscustomobject]@{
        suites_total  = $suiteResults.Count
        suites_passed = $offPassedSuites
        suites_failed = $suiteResults.Count - $offPassedSuites
        total_passed  = $offTotalPassed
        total_failed  = $offTotalFailed
        total_ignored = $offTotalIgnored
    }

    # 3. Full Mode: Live WPS (primary) + Excel (auxiliary) host release matrix
    if ($Mode -eq 'Full') {
        if (-not $overallPass) {
            Write-Host '离线纯 Rust 门禁未通过，跳过实机 Office COM 矩阵执行。' -ForegroundColor Red
        } else {
            $runTag = [guid]::NewGuid().ToString('N').Substring(0, 8)
            $pureLedgerPath = Join-Path $workTemp ("m4_ledger_pure_{0}.json" -f $runTag)
            $comLedgerPath = Join-Path $workTemp ("m4_ledger_com_{0}.json" -f $runTag)
            $tempLedgerFiles += $pureLedgerPath
            $tempLedgerFiles += $comLedgerPath

            # 3a. Pure CELLAN live host matrix (Office COM disabled inside CELLAN saves)
            $env:CELLAN_M4_LEDGER_OUT = $pureLedgerPath
            $pureArgs = $testArgs + @(
                '-p', 'sheetcore', '--test', 'core_biff8',
                'biff8_m4_release_matrix::m4_live_wps_and_excel_release_matrix', '--', '--ignored', '--exact', '--nocapture'
            )
            $pureRes = Invoke-CargoStep -Label 'live::m4_live_wps_and_excel_release_matrix' -Group 'live-pure' -CargoArgs $pureArgs -RequirePositivePassed $true -StreamOutput $true
            $suiteResults += $pureRes
            if ($pureRes.status -ne 'PASS') { $overallPass = $false }

            # 3b. Office-COM-assisted boundary test in isolated subprocess
            $env:CELLAN_M4_LEDGER_OUT = $comLedgerPath
            $comArgs = $testArgs + @(
                '--features','office-provider-comparison',
                '-p', 'sheetcore', '--test', 'core_biff8',
                'biff8_m4_release_matrix::m4_live_office_com_assisted_boundary', '--', '--ignored', '--exact', '--nocapture'
            )
            $priorBiffProvider = $env:CELLAN_BIFF8_PROVIDER
            try {
                $env:CELLAN_BIFF8_PROVIDER = 'office'
                $comRes = Invoke-CargoStep -Label 'live::m4_live_office_com_assisted_boundary' -Group 'live-com' -CargoArgs $comArgs -RequirePositivePassed $true -StreamOutput $true
                $suiteResults += $comRes
                if ($comRes.status -ne 'PASS') { $overallPass = $false }

                $formatArgs = $testArgs + @(
                    '-p', 'sheetcore', '--features', 'office-provider-comparison', '--test', 'core_office_compat',
                    'native_office_formats::genuine_excel_wps_roundtrip_general_edit_and_source_conflict',
                    '--', '--ignored', '--exact', '--nocapture'
                )
                $formatRes = Invoke-CargoStep -Label 'live::general_edit_and_source_conflict' -Group 'live-com' -CargoArgs $formatArgs -RequirePositivePassed $true -StreamOutput $true
                $suiteResults += $formatRes
                if ($formatRes.status -ne 'PASS') { $overallPass = $false }
            } finally {
                if ($null -eq $priorBiffProvider) {
                    Remove-Item -LiteralPath Env:CELLAN_BIFF8_PROVIDER -ErrorAction SilentlyContinue
                } else {
                    $env:CELLAN_BIFF8_PROVIDER = $priorBiffProvider
                }
            }

            $env:CELLAN_M4_LEDGER_OUT = $null

            $pureRows = @()
            $comRows = @()
            if (Test-Path -LiteralPath $pureLedgerPath) {
                $pureRows = @(Read-LedgerRows -Path $pureLedgerPath)
            } else {
                Write-Host "ERROR: 缺少纯 CELLAN 实机台账文件 $pureLedgerPath" -ForegroundColor Red
                $overallPass = $false
            }
            if (Test-Path -LiteralPath $comLedgerPath) {
                $comRows = @(Read-LedgerRows -Path $comLedgerPath)
            } else {
                Write-Host "ERROR: 缺少 Office COM 辅助边界台账文件 $comLedgerPath" -ForegroundColor Red
                $overallPass = $false
            }

            if ($pureRows.Count -eq 0 -or $comRows.Count -eq 0) {
                Write-Host ("ERROR: 实机台账条目不足（pure={0}, com={1}）" -f $pureRows.Count, $comRows.Count) -ForegroundColor Red
                $overallPass = $false
            }

            $liveRows = @(Merge-LedgerRows -PureRows $pureRows -ComRows $comRows)
            $liveSummary = Compute-LiveSummary -Rows $liveRows
            if ($liveSummary.FAIL -gt 0) {
                $overallPass = $false
            }
            $expectedIds = @(Get-ExpectedLiveScenarioIds)
            $idCheck = Test-ExpectedLedgerIds -Rows $liveRows -ExpectedIds $expectedIds
            $missingExpectedIds = @($idCheck.missing)
            if (-not $idCheck.ok) {
                Write-Host ("ERROR: 实机台账缺少预期场景 ID（{0}/{1}）：{2}" -f `
                    $missingExpectedIds.Count, $idCheck.expected_count, ($missingExpectedIds -join ', ')) -ForegroundColor Red
                $overallPass = $false
            }
            $contractCheck = Test-LiveLedgerContracts -Rows $liveRows
            $contractViolations = @($contractCheck.violations)
            if (-not $contractCheck.ok) {
                Write-Host ("ERROR: 实机台账违反逐场景契约（{0} 项违例，涉及 {1} 个场景）：" -f `
                    $contractViolations.Count, $contractCheck.violated_ids.Count) -ForegroundColor Red
                foreach ($v in $contractViolations) {
                    Write-Host ("  - {0}" -f $v) -ForegroundColor Red
                }
                $overallPass = $false
            }

            Write-Host ''
            Write-Host '================ M4 Live Host Ledger Summary ================' -ForegroundColor White
            Write-Host ("PURE_CELLAN_PASS         : {0}" -f $liveSummary.PURE_CELLAN_PASS) -ForegroundColor Green
            Write-Host ("OFFICE_COM_ASSISTED_PASS : {0}" -f $liveSummary.OFFICE_COM_ASSISTED_PASS) -ForegroundColor Cyan
            Write-Host ("PROTECTED_REFUSE_PASS    : {0}" -f $liveSummary.PROTECTED_REFUSE_PASS) -ForegroundColor Yellow
            Write-Host ("FAIL                     : {0}" -f $liveSummary.FAIL) -ForegroundColor $(if ($liveSummary.FAIL -gt 0) { 'Red' } else { 'Green' })
            Write-Host ("Expected Scenario IDs    : {0}/{1} present{2}" -f `
                ($idCheck.expected_count - $missingExpectedIds.Count), $idCheck.expected_count, `
                $(if ($missingExpectedIds.Count -gt 0) { " (MISSING: $($missingExpectedIds -join ', '))" } else { '' })) -ForegroundColor $(if ($missingExpectedIds.Count -gt 0) { 'Red' } else { 'Green' })
            Write-Host ("Ledger Contracts         : {0}" -f `
                $(if ($contractCheck.ok) { "PASS ($($contractCheck.expected_count)/$($contractCheck.expected_count))" } else { "FAIL ($($contractViolations.Count) violations across $($contractCheck.violated_ids.Count) IDs)" })) -ForegroundColor $(if ($contractCheck.ok) { 'Green' } else { 'Red' })
            Write-Host ("WPS                      : PASS={0}, LIMITATION={1}, SKIP={2}, NA={3}, FAIL={4}" -f `
                $liveSummary.wps12_pass, $liveSummary.wps12_limitation, $liveSummary.wps12_skip, $liveSummary.wps12_na, $liveSummary.wps12_fail)
            Write-Host ("Excel                    : PASS={0}, LIMITATION={1}, SKIP={2}, NA={3}, FAIL={4}" -f `
                $liveSummary.excel16_pass, $liveSummary.excel16_limitation, $liveSummary.excel16_skip, $liveSummary.excel16_na, $liveSummary.excel16_fail)
            Write-Host ''
            $liveRows | Format-Table -AutoSize id, category, fixture, pure_cellan, office_com, wps12, excel16, external_resave_cycle | Out-String | Write-Host
        }
    }

    # 4. Write final JSON ledger & Markdown report if requested
    Assert-M4Candidate 'report generation'
    if (-not [string]::IsNullOrWhiteSpace($LedgerJsonOut)) {
        $ledgerPayload = [ordered]@{
            schema_version       = 1
            generated_at         = $timestampUtc
            commit               = $commitSha
            git_dirty            = $gitDirty
            admission_eligible   = (!$gitDirty -and $overallPass)
            git_dirty_count      = $gitDirtyCount
            require_clean_tree   = [bool]$RequireCleanTree
            mode                 = $(if ($Mode -eq 'Full') { 'full_merged' } else { 'offline' })
            overall_status       = $(if ($overallPass) { 'PASS' } else { 'FAIL' })
            missing_expected_ids = @($missingExpectedIds)
            contract_violations  = @($contractViolations)
            offline_summary      = $offlineSummary
            live_summary         = $liveSummary
            suites               = @($suiteResults)
            rows                 = @($liveRows)
        }
        $jsonText = $ledgerPayload | ConvertTo-Json -Depth 8
        Write-Utf8NoBom -Path $LedgerJsonOut -Text $jsonText
        Write-Host "已写入 JSON 台账：$LedgerJsonOut" -ForegroundColor Cyan
    }

    if (-not [string]::IsNullOrWhiteSpace($ReportMdOut)) {
        $mdText = Build-MarkdownReport `
            -CommitSha $commitSha `
            -GitDirty $gitDirty `
            -GitDirtyCount $gitDirtyCount `
            -RequireClean ([bool]$RequireCleanTree) `
            -TimestampUtc $timestampUtc `
            -GateMode $Mode `
            -SuiteResults $suiteResults `
            -OfflineSummary $offlineSummary `
            -LiveRows $liveRows `
            -LiveSummary $liveSummary `
            -MissingExpectedIds $missingExpectedIds `
            -ContractViolations $contractViolations `
            -OverallPass $overallPass
        Assert-M4Candidate 'Markdown report'
        Write-Utf8NoBom -Path $ReportMdOut -Text $mdText
        Write-Host "已写入 Markdown 报告：$ReportMdOut" -ForegroundColor Cyan
    }

    Write-Host '============================================================' -ForegroundColor White
    Assert-M4Candidate 'M4 completion'
    if ($overallPass) {
        Write-Host ("M4 GATE PASSED (Mode={0}, Offline={1}/{2} suites / {3} tests)" -f `
            $Mode, $offlineSummary.suites_passed, $offlineSummary.suites_total, $offlineSummary.total_passed) -ForegroundColor Green
        exit 0
    } else {
        Write-Host ("M4 GATE FAILED (Mode={0}, OfflineFailedSuites={1})" -f $Mode, $offlineSummary.suites_failed) -ForegroundColor Red
        exit 1
    }
} finally {
    foreach ($tmp in $tempLedgerFiles) {
        if (Test-Path -LiteralPath $tmp) {
            Remove-Item -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
        }
    }
    $env:CARGO_TARGET_DIR = $savedTarget
    $env:TEMP = $savedTemp
    $env:TMP = $savedTmp
    $env:CELLAN_M4_LEDGER_OUT = $savedLedgerEnv
    Pop-Location
}
