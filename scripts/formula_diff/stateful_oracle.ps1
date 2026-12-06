<#
.SYNOPSIS
  Stateful Dynamic Edit Sequence COM Oracle (Excel & WPS, Schema v1).

.DESCRIPTION
  Reads plan.json (single plan or array of plans), initializes workbook sheets/cells,
  executes each edit step (set_value, set_formula, clear_range/clear_cell, insert_rows,
  delete_rows, insert_cols, delete_cols, copy_paste without clipboard race, sort_range,
  set_row_hidden), recalculates via CalculateFullRebuild, and exports step-by-step
  snapshots matching Schema v1 (`snapshots_excel.jsonl` / `snapshots_wps.jsonl`).

  Process safety:
  - Never kills pre-existing EXCEL.EXE or et.exe processes by name.
  - Only calls Quit() on newly spawned private COM instances.
#>
[CmdletBinding()]
param(
    [ValidateSet('excel', 'wps', 'both')]
    [string]$Engine = 'both',

    [Parameter(Mandatory = $true)]
    [string]$Plan,

    [Parameter(Mandatory = $true)]
    [string]$OutDir,

    [ValidateRange(10, 3600)]
    [int]$TimeoutSeconds = 180
)

$ErrorActionPreference = 'Stop'

if (-not ('CellanStatefulUtil' -as [type])) {
    Add-Type -ReferencedAssemblies ([System.Management.Automation.PSObject].Assembly.Location) -TypeDefinition @'
using System;
using System.Collections;
using System.Globalization;
using System.Management.Automation;
using System.Runtime.InteropServices;
using System.Text;

public static class CellanStatefulUtil
{
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    public static int GetPidFromHwnd(long hwnd)
    {
        uint pid = 0;
        GetWindowThreadProcessId(new IntPtr(hwnd), out pid);
        return (int)pid;
    }

    public static string ToJson(object obj)
    {
        var sb = new StringBuilder(256);
        WriteJson(obj, sb);
        return sb.ToString();
    }

    private static void WriteString(string s, StringBuilder sb)
    {
        sb.Append('"');
        for (int i = 0; i < s.Length; i++)
        {
            char c = s[i];
            switch (c)
            {
                case '"': sb.Append("\\\""); break;
                case '\\': sb.Append("\\\\"); break;
                case '\b': sb.Append("\\b"); break;
                case '\f': sb.Append("\\f"); break;
                case '\n': sb.Append("\\n"); break;
                case '\r': sb.Append("\\r"); break;
                case '\t': sb.Append("\\t"); break;
                default:
                    if (c < 0x20)
                    {
                        sb.Append("\\u");
                        sb.Append(((int)c).ToString("x4", CultureInfo.InvariantCulture));
                    }
                    else sb.Append(c);
                    break;
            }
        }
        sb.Append('"');
    }

    private static void WriteJson(object obj, StringBuilder sb)
    {
        while (obj is PSObject) obj = ((PSObject)obj).BaseObject;
        if (obj == null || obj is DBNull) { sb.Append("null"); return; }
        if (obj is bool) { sb.Append(((bool)obj) ? "true" : "false"); return; }
        if (obj is string) { WriteString((string)obj, sb); return; }
        if (obj is int || obj is long || obj is short || obj is byte || obj is uint || obj is ulong)
        {
            sb.Append(Convert.ToString(obj, CultureInfo.InvariantCulture));
            return;
        }
        if (obj is double || obj is float || obj is decimal)
        {
            double d = Convert.ToDouble(obj, CultureInfo.InvariantCulture);
            if (double.IsNaN(d) || double.IsInfinity(d)) WriteString(d.ToString(CultureInfo.InvariantCulture), sb);
            else { if (d == 0.0) d = 0.0; sb.Append(d.ToString("G17", CultureInfo.InvariantCulture)); }
            return;
        }
        var dict = obj as IDictionary;
        if (dict != null)
        {
            sb.Append('{');
            bool first = true;
            foreach (DictionaryEntry de in dict)
            {
                if (!first) sb.Append(',');
                first = false;
                WriteString(Convert.ToString(de.Key, CultureInfo.InvariantCulture), sb);
                sb.Append(':');
                WriteJson(de.Value, sb);
            }
            sb.Append('}');
            return;
        }
        var en = obj as IEnumerable;
        if (en != null)
        {
            sb.Append('[');
            bool first = true;
            foreach (var item in en)
            {
                if (!first) sb.Append(',');
                first = false;
                WriteJson(item, sb);
            }
            sb.Append(']');
            return;
        }
        WriteString(Convert.ToString(obj, CultureInfo.InvariantCulture), sb);
    }
}
'@
}

$script:CvErrMap = @{
    -2146826288 = '#NULL!'
    -2146826281 = '#DIV/0!'
    -2146826273 = '#VALUE!'
    -2146826265 = '#REF!'
    -2146826259 = '#NAME?'
    -2146826252 = '#NUM!'
    -2146826246 = '#N/A'
    -2146826245 = '#GETTING_DATA'
    -2146826243 = '#SPILL!'
    -2146826242 = '#CONNECT!'
    -2146826241 = '#BLOCKED!'
    -2146826240 = '#UNKNOWN!'
    -2146826239 = '#FIELD!'
    -2146826238 = '#CALC!'
    -2146826237 = '#BUSY!'
    -2146826236 = '#TIMEOUT!'
}
$script:KnownErrorTexts = @(
    '#NULL!', '#DIV/0!', '#VALUE!', '#REF!', '#NAME?', '#NUM!', '#N/A',
    '#GETTING_DATA', '#SPILL!', '#CALC!', '#FIELD!', '#BLOCKED!',
    '#CONNECT!', '#UNKNOWN!', '#BUSY!', '#TIMEOUT!'
)
$script:LocalizedErrorMap = @{
    '#溢出!'   = '#SPILL!'
    '#计算!'   = '#CALC!'
    '#字段!'   = '#FIELD!'
    '#阻止!'   = '#BLOCKED!'
    '#连接!'   = '#CONNECT!'
    '#未知!'   = '#UNKNOWN!'
    '#繁忙!'   = '#BUSY!'
    '#超时!'   = '#TIMEOUT!'
    '#获取数据' = '#GETTING_DATA'
}

function Release-ComObj {
    param([object]$Obj)
    if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) {
        try { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($Obj) } catch { }
    }
}

function FinalRelease-ComObj {
    param([object]$Obj)
    if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) {
        try { [void][System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($Obj) } catch { }
    }
}

function Convert-ColIndexToLetters {
    param([int]$Col)
    $s = ''
    $n = $Col
    while ($n -gt 0) {
        $rem = ($n - 1) % 26
        $s = [char](65 + $rem) + $s
        $n = [math]::Floor(($n - 1) / 26)
    }
    return $s
}

function Convert-LettersToColIndex {
    param([string]$Letters)
    $n = 0
    foreach ($ch in $Letters.ToUpperInvariant().ToCharArray()) {
        $n = $n * 26 + ([int]$ch - 64)
    }
    return $n
}

function Ensure-LeadingEq {
    param([string]$Formula)
    if ($null -eq $Formula) { return '' }
    $t = $Formula.Trim()
    if (-not $t.StartsWith('=')) { return '=' + $t }
    return $t
}

function Decode-ComScalar {
    param([object]$Raw, [object]$Sheet, [int]$Row, [int]$Col)
    if ($null -eq $Raw -or $Raw -is [System.DBNull]) {
        return [ordered]@{ type = 'blank'; value = $null }
    }
    if ($Raw -is [bool]) {
        return [ordered]@{ type = 'boolean'; value = [bool]$Raw }
    }
    if ($Raw -is [string]) {
        return [ordered]@{ type = 'string'; value = [string]$Raw }
    }
    $code = $null
    if ($Raw -is [System.Runtime.InteropServices.ErrorWrapper]) {
        $code = [int]$Raw.ErrorCode
    } elseif (($Raw -is [int] -or $Raw -is [int32]) -and ([int]$Raw -le -2146826200 -and [int]$Raw -ge -2146826300)) {
        $code = [int]$Raw
    }
    if ($null -ne $code) {
        $mapped = if ($script:CvErrMap.ContainsKey($code)) { $script:CvErrMap[$code] } else { $null }
        if ($null -ne $Sheet -and ($null -eq $mapped -or $code -eq -2146826273)) {
            $colL = Convert-ColIndexToLetters $Col
            $cObj = $null
            try {
                $cObj = $Sheet.Range("${colL}${Row}")
                $t = $cObj.Text
                if ($t -is [string]) {
                    $tr = $t.Trim()
                    if ($script:LocalizedErrorMap.ContainsKey($tr)) { $mapped = $script:LocalizedErrorMap[$tr] }
                    elseif ($script:KnownErrorTexts -contains $tr.ToUpperInvariant()) { $mapped = $tr.ToUpperInvariant() }
                }
            } catch { } finally { Release-ComObj $cObj }
        }
        if ($null -eq $mapped) { $mapped = '#VALUE!' }
        return [ordered]@{ type = 'error'; value = $mapped }
    }
    if ($Raw -is [double] -or $Raw -is [float] -or $Raw -is [decimal] -or $Raw -is [int] -or $Raw -is [long]) {
        $d = [double]$Raw
        if ([double]::IsNaN($d)) { return [ordered]@{ type = 'nonfinite'; value = 'NaN' } }
        if ([double]::IsPositiveInfinity($d)) { return [ordered]@{ type = 'nonfinite'; value = 'Inf' } }
        if ([double]::IsNegativeInfinity($d)) { return [ordered]@{ type = 'nonfinite'; value = '-Inf' } }
        if ($d -eq 0.0) { $d = [double]0.0 }
        return [ordered]@{ type = 'number'; value = $d }
    }
    return [ordered]@{ type = 'string'; value = [string]$Raw }
}

function Invoke-AppRecalc {
    param([object]$App, [ref]$CalcMethod, [int]$TimeoutSec)
    $methods = if ($CalcMethod.Value) { @($CalcMethod.Value) } else { @('CalculateFullRebuild', 'CalculateFull', 'Calculate') }
    foreach ($m in $methods) {
        try {
            $App.$m()
            $CalcMethod.Value = $m
            $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSec)
            $pendingSince = $null
            $retried = $false
            try {
                while ($true) {
                    $st = [int]$App.CalculationState
                    if ($st -eq 0) { break }
                    if ([DateTime]::UtcNow -gt $deadline) { throw "Calculation timeout" }
                    if ($st -eq 1) { $pendingSince = $null; Start-Sleep -Milliseconds 50; continue }
                    if (-not $retried) { $retried = $true; try { $App.Calculate() } catch { }; $pendingSince = [DateTime]::UtcNow; Start-Sleep -Milliseconds 50; continue }
                    if ($null -ne $pendingSince -and ([DateTime]::UtcNow - $pendingSince).TotalMilliseconds -ge 250) { break }
                    Start-Sleep -Milliseconds 50
                }
            } catch { if ($_.Exception.Message -like '*timeout*') { throw } }
            return
        } catch { if ($_.Exception.Message -like '*timeout*') { throw } }
    }
}

function Set-CellTyped {
    param([object]$Cell, [object]$Item, [bool]$UseFormula2)
    if ($null -ne $Item.formula -and [string]$Item.formula -ne '') {
        $f = Ensure-LeadingEq ([string]$Item.formula)
        if ($UseFormula2) { $Cell.Formula2 = [string]$f } else { $Cell.Formula = [string]$f }
        return
    }
    $valObj = if ($Item.PSObject.Properties['value'] -and $Item.value -is [PSCustomObject] -and $Item.value.PSObject.Properties['type']) {
        $Item.value
    } else {
        $Item
    }
    $t = if ($valObj.PSObject.Properties['type']) { [string]$valObj.type } else { '' }
    $v = if ($valObj.PSObject.Properties['value']) { $valObj.value } else { $null }

    if ($t -eq 'blank' -or ($t -eq '' -and $null -eq $v)) {
        $Cell.ClearContents()
    } elseif ($t -eq 'number' -or ($t -eq '' -and ($v -is [int] -or $v -is [long] -or $v -is [double] -or $v -is [decimal]))) {
        $Cell.NumberFormat = 'General'
        $Cell.Value2 = [double]$v
    } elseif ($t -eq 'boolean' -or ($t -eq '' -and $v -is [bool])) {
        $Cell.Value2 = [bool]$v
    } elseif ($t -eq 'string' -or ($t -eq '' -and $v -is [string])) {
        $Cell.NumberFormat = '@'
        $Cell.Value2 = [string]$v
    } elseif ($t -eq 'error') {
        $Cell.Formula = '=' + [string]$v
    } else {
        $Cell.Value2 = $v
    }
    if ($Item.PSObject.Properties['format'] -and $Item.format) {
        $Cell.NumberFormat = [string]$Item.format
    }
}

function Execute-StatefulOp {
    param([object]$Workbook, [object]$Op, [bool]$UseFormula2)
    $opKind = [string]$Op.op
    $ws = $null
    try {
        if ($opKind -eq 'copy_paste') {
            $srcSheetName = if ($Op.PSObject.Properties['src_sheet'] -and $Op.src_sheet) { [string]$Op.src_sheet } else { [string]$Op.sheet }
            $dstSheetName = if ($Op.PSObject.Properties['dst_sheet'] -and $Op.dst_sheet) { [string]$Op.dst_sheet } else { $srcSheetName }
            $srcAddr = if ($Op.PSObject.Properties['src_range'] -and $Op.src_range) { [string]$Op.src_range } else { [string]$Op.src }
            $dstAddr = if ($Op.PSObject.Properties['dst_cell'] -and $Op.dst_cell) { [string]$Op.dst_cell } else { [string]$Op.dst }
            $mode = if ($Op.PSObject.Properties['mode'] -and $Op.mode) { [string]$Op.mode } else { 'all' }

            $srcWs = $Workbook.Worksheets.Item($srcSheetName)
            $dstWs = $Workbook.Worksheets.Item($dstSheetName)
            $srcRng = $srcWs.Range($srcAddr)
            $dstTop = $dstWs.Range($dstAddr)
            $rCnt = [int]$srcRng.Rows.Count
            $cCnt = [int]$srcRng.Columns.Count
            $dstStartRow = [int]$dstTop.Row
            $dstStartCol = [int]$dstTop.Column
            $dstEndA1 = "$(Convert-ColIndexToLetters ($dstStartCol + $cCnt - 1))$($dstStartRow + $rCnt - 1)"
            $dstFull = $dstWs.Range("${dstAddr}:${dstEndA1}")
            try {
                if ($mode -eq 'values') {
                    # Direct Value2 assignment — zero clipboard race!
                    $dstFull.Value2 = $srcRng.Value2
                } elseif ($mode -eq 'formulas') {
                    # Formula2R1C1 preserves relative ref translation & $ absolute anchors without clipboard!
                    try {
                        if ($UseFormula2) { $dstFull.Formula2R1C1 = $srcRng.Formula2R1C1 }
                        else { $dstFull.FormulaR1C1 = $srcRng.FormulaR1C1 }
                    } catch {
                        $dstFull.FormulaR1C1 = $srcRng.FormulaR1C1
                    }
                } else {
                    # Direct Copy(Destination) avoids clipboard race
                    [void]$srcRng.Copy($dstTop)
                }
            } finally {
                Release-ComObj $dstFull; Release-ComObj $dstTop; Release-ComObj $srcRng
                Release-ComObj $dstWs; Release-ComObj $srcWs
            }
            return
        }

        $ws = $Workbook.Worksheets.Item([string]$Op.sheet)
        switch ($opKind) {
            'set_value' {
                $cell = $ws.Range([string]$Op.cell)
                try { Set-CellTyped -Cell $cell -Item $Op -UseFormula2 $UseFormula2 }
                finally { Release-ComObj $cell }
            }
            'set_formula' {
                $cell = $ws.Range([string]$Op.cell)
                try {
                    $f = Ensure-LeadingEq ([string]$Op.formula)
                    if ($UseFormula2) { $cell.Formula2 = [string]$f } else { $cell.Formula = [string]$f }
                } finally { Release-ComObj $cell }
            }
            { $_ -eq 'clear_cell' -or $_ -eq 'clear_range' } {
                $addr = if ($Op.PSObject.Properties['range'] -and $Op.range) { [string]$Op.range } else { [string]$Op.cell }
                $rng = $ws.Range($addr)
                try { $rng.ClearContents() } finally { Release-ComObj $rng }
            }
            'insert_rows' {
                $at = if ($Op.PSObject.Properties['row'] -and $null -ne $Op.row) { [int]$Op.row } else { [int]$Op.at }
                $cnt = if ($Op.PSObject.Properties['count'] -and $null -ne $Op.count) { [int]$Op.count } else { 1 }
                $rng = $ws.Range("${at}:$($at + $cnt - 1)")
                $er = $rng.EntireRow
                try { [void]$er.Insert(-4121) } finally { Release-ComObj $er; Release-ComObj $rng }
            }
            'delete_rows' {
                $at = if ($Op.PSObject.Properties['row'] -and $null -ne $Op.row) { [int]$Op.row } else { [int]$Op.at }
                $cnt = if ($Op.PSObject.Properties['count'] -and $null -ne $Op.count) { [int]$Op.count } else { 1 }
                $rng = $ws.Range("${at}:$($at + $cnt - 1)")
                $er = $rng.EntireRow
                try { [void]$er.Delete(-4162) } finally { Release-ComObj $er; Release-ComObj $rng }
            }
            'insert_cols' {
                $at = if ($Op.PSObject.Properties['col'] -and $null -ne $Op.col) { [int]$Op.col } else { [int]$Op.at }
                $cnt = if ($Op.PSObject.Properties['count'] -and $null -ne $Op.count) { [int]$Op.count } else { 1 }
                $c1 = Convert-ColIndexToLetters $at
                $c2 = Convert-ColIndexToLetters ($at + $cnt - 1)
                $rng = $ws.Range("${c1}:${c2}")
                $ec = $rng.EntireColumn
                try { [void]$ec.Insert(-4161) } finally { Release-ComObj $ec; Release-ComObj $rng }
            }
            'delete_cols' {
                $at = if ($Op.PSObject.Properties['col'] -and $null -ne $Op.col) { [int]$Op.col } else { [int]$Op.at }
                $cnt = if ($Op.PSObject.Properties['count'] -and $null -ne $Op.count) { [int]$Op.count } else { 1 }
                $c1 = Convert-ColIndexToLetters $at
                $c2 = Convert-ColIndexToLetters ($at + $cnt - 1)
                $rng = $ws.Range("${c1}:${c2}")
                $ec = $rng.EntireColumn
                try { [void]$ec.Delete(-4159) } finally { Release-ComObj $ec; Release-ComObj $rng }
            }
            'sort_range' {
                $rng = $ws.Range([string]$Op.range)
                $rawKey = if ($Op.PSObject.Properties['key_col'] -and $null -ne $Op.key_col) { $Op.key_col } else { $Op.by_col }
                $keyColIdx = if ($rawKey -is [int] -or $rawKey -is [long] -or ("$rawKey" -match '^\d+$')) { [int]$rawKey } else { Convert-LettersToColIndex ([string]$rawKey) }
                $keyColL = Convert-ColIndexToLetters $keyColIdx
                $topRow = [int]$rng.Row
                $keyRng = $ws.Range("${keyColL}${topRow}")
                $order = if ([bool]$Op.ascending) { 1 } else { 2 }  # xlAscending=1, xlDescending=2
                $hdr = if ($Op.PSObject.Properties['has_header'] -and [bool]$Op.has_header) { 1 } else { 2 }  # xlYes=1, xlNo=2
                try {
                    [void]$rng.Sort(
                        $keyRng, $order,
                        [System.Type]::Missing, [System.Type]::Missing, [System.Type]::Missing,
                        [System.Type]::Missing, [System.Type]::Missing,
                        $hdr
                    )
                } finally {
                    Release-ComObj $keyRng; Release-ComObj $rng
                }
            }
            'set_row_hidden' {
                $hiddenVal = [bool]$Op.hidden
                $rowNums = New-Object System.Collections.ArrayList
                if ($Op.PSObject.Properties['rows'] -and $null -ne $Op.rows) {
                    foreach ($rn in $Op.rows) { [void]$rowNums.Add([int]$rn) }
                } elseif ($Op.PSObject.Properties['row'] -and $null -ne $Op.row) {
                    $cnt = if ($Op.PSObject.Properties['count'] -and $null -ne $Op.count) { [int]$Op.count } else { 1 }
                    for ($k = 0; $k -lt $cnt; $k++) { [void]$rowNums.Add([int]$Op.row + $k) }
                }
                foreach ($rn in $rowNums) {
                    $rRng = $ws.Range("${rn}:${rn}")
                    $er = $rRng.EntireRow
                    try { $er.Hidden = $hiddenVal } finally { Release-ComObj $er; Release-ComObj $rRng }
                }
            }
            default {
                throw "Unsupported stateful op: $opKind"
            }
        }
    } finally {
        Release-ComObj $ws
    }
}

function Capture-Snapshot {
    param(
        [object]$Workbook,
        [object]$PlanObj,
        [string]$EngineName,
        [int]$StepNum,
        [string]$StepName,
        [bool]$UseFormula2,
        [bool]$HasSpillSupported
    )
    $cellsMap = [ordered]@{}

    # 1) Watch ranges (alias: watches)
    $wRanges = if ($PlanObj.PSObject.Properties['watch_ranges'] -and $null -ne $PlanObj.watch_ranges) {
        $PlanObj.watch_ranges
    } elseif ($PlanObj.PSObject.Properties['watches'] -and $null -ne $PlanObj.watches) {
        $PlanObj.watches
    } else {
        @()
    }

    foreach ($wr in $wRanges) {
        $sName = [string]$wr.sheet
        $ws = $Workbook.Worksheets.Item($sName)
        $rng = $ws.Range([string]$wr.range)
        try {
            $r0 = [int]$rng.Row
            $c0 = [int]$rng.Column
            $rCnt = [int]$rng.Rows.Count
            $cCnt = [int]$rng.Columns.Count
            $vals = $rng.Value2
            $forms = $null
            if ($UseFormula2) { $forms = $rng.Formula2 } else { $forms = $rng.Formula }

            if ($rCnt -eq 1 -and $cCnt -eq 1) {
                $vDec = Decode-ComScalar -Raw $vals -Sheet $ws -Row $r0 -Col $c0
                $fStr = if ($forms -is [string] -and $forms.StartsWith('=')) { $forms } else { $null }
                if ($vDec.type -ne 'blank' -or $null -ne $fStr) {
                    $addr = "$(Convert-ColIndexToLetters $c0)$r0"
                    $cellsMap["${sName}!${addr}"] = [ordered]@{ formula = $fStr; result = $vDec; spilled = $false }
                }
            } else {
                $vLbR = $vals.GetLowerBound(0); $vLbC = $vals.GetLowerBound(1)
                $fLbR = $forms.GetLowerBound(0); $fLbC = $forms.GetLowerBound(1)
                for ($ri = 0; $ri -lt $rCnt; $ri++) {
                    for ($ci = 0; $ci -lt $cCnt; $ci++) {
                        $rawV = $vals.GetValue($vLbR + $ri, $vLbC + $ci)
                        $rawF = $forms.GetValue($fLbR + $ri, $fLbC + $ci)
                        $fStr = if ($rawF -is [string] -and $rawF.StartsWith('=')) { $rawF } else { $null }
                        $vDec = Decode-ComScalar -Raw $rawV -Sheet $ws -Row ($r0 + $ri) -Col ($c0 + $ci)
                        if ($vDec.type -ne 'blank' -or $null -ne $fStr) {
                            $addr = "$(Convert-ColIndexToLetters ($c0 + $ci))$($r0 + $ri)"
                            $isSpilled = $false
                            if ($null -eq $fStr -and $HasSpillSupported) {
                                $cObj = $ws.Range($addr)
                                try { $isSpilled = [bool]$cObj.HasSpill } catch { } finally { Release-ComObj $cObj }
                            }
                            $cellsMap["${sName}!${addr}"] = [ordered]@{ formula = $fStr; result = $vDec; spilled = $isSpilled }
                        }
                    }
                }
            }
        } finally {
            Release-ComObj $rng; Release-ComObj $ws
        }
    }

    # 2) Explicit anchor watches (including is_array spill matrices)
    if ($PlanObj.PSObject.Properties['watch'] -and $null -ne $PlanObj.watch) {
        foreach ($w in $PlanObj.watch) {
            $sName = [string]$w.sheet
            $cAddr = [string]$w.cell
            $ws = $Workbook.Worksheets.Item($sName)
            $aCell = $ws.Range($cAddr)
            try {
                $r0 = [int]$aCell.Row
                $c0 = [int]$aCell.Column
                $rawF = if ($UseFormula2) { $aCell.Formula2 } else { $aCell.Formula }
                $fStr = if ($rawF -is [string] -and $rawF.StartsWith('=')) { $rawF } else { $null }

                $spillR = 1; $spillC = 1
                if ([bool]$w.is_array -and $HasSpillSupported) {
                    try {
                        if ([bool]$aCell.HasSpill) {
                            $spRng = $aCell.SpillingToRange
                            try {
                                $spillR = [int]$spRng.Rows.Count
                                $spillC = [int]$spRng.Columns.Count
                            } finally { Release-ComObj $spRng }
                        }
                    } catch { }
                }

                if ($spillR -eq 1 -and $spillC -eq 1) {
                    $resVal = Decode-ComScalar -Raw $aCell.Value2 -Sheet $ws -Row $r0 -Col $c0
                } else {
                    $endA1 = "$(Convert-ColIndexToLetters ($c0 + $spillC - 1))$($r0 + $spillR - 1)"
                    $arrRng = $ws.Range("${cAddr}:${endA1}")
                    try {
                        $av = $arrRng.Value2
                        $aLbR = $av.GetLowerBound(0); $aLbC = $av.GetLowerBound(1)
                        $rowsList = New-Object System.Collections.ArrayList
                        for ($rr = 0; $rr -lt $spillR; $rr++) {
                            $rowArr = New-Object System.Collections.ArrayList
                            for ($cc = 0; $cc -lt $spillC; $cc++) {
                                [void]$rowArr.Add((Decode-ComScalar -Raw ($av.GetValue($aLbR + $rr, $aLbC + $cc)) -Sheet $ws -Row ($r0 + $rr) -Col ($c0 + $cc)))
                            }
                            [void]$rowsList.Add($rowArr)
                        }
                        $resVal = [ordered]@{ type = 'array'; rows = $spillR; cols = $spillC; value = $rowsList }
                    } finally { Release-ComObj $arrRng }
                }
                $cellsMap["${sName}!${cAddr}"] = [ordered]@{ formula = $fStr; result = $resVal; spilled = $false }
            } finally {
                Release-ComObj $aCell; Release-ComObj $ws
            }
        }
    }

    $planId = if ($PlanObj.PSObject.Properties['plan_id'] -and $PlanObj.plan_id) { [string]$PlanObj.plan_id } else { [string]$PlanObj.id }
    return [ordered]@{
        plan_id = $planId
        engine = $EngineName
        step = $StepNum
        name = $StepName
        incremental_matches_full = $null
        incremental_diffs = @()
        cells = $cellsMap
    }
}

function Run-StatefulEngine {
    param([string]$EngineName, [array]$Plans, [string]$OutDirectory)
    $jsonlPath = Join-Path $OutDirectory ("snapshots_${EngineName}.jsonl")
    $metaPath  = Join-Path $OutDirectory ("snapshots_${EngineName}.meta.json")
    $sw = [System.Diagnostics.Stopwatch]::StartNew()

    $meta = [ordered]@{
        engine = $EngineName
        available = $false
        progid = $null
        engine_version = $null
        pid = $null
        new_private_instance = $false
        formula2_supported = $false
        has_spill_supported = $false
        plan_count = $Plans.Count
        snapshot_count = 0
        duration_ms = 0
        error = $null
    }

    $progIds = if ($EngineName -eq 'excel') { @('Excel.Application') } else { @('KET.Application', 'ket.Application', 'ET.Application') }
    $procNames = if ($EngineName -eq 'excel') { @('EXCEL') } else { @('et', 'wps') }
    $beforePids = New-Object 'System.Collections.Generic.HashSet[int]'
    foreach ($pn in $procNames) { Get-Process -Name $pn -ErrorAction SilentlyContinue | ForEach-Object { [void]$beforePids.Add($_.Id) } }

    $app = $null; $workbooks = $null; $owned = $false; $ownedPid = 0
    $snapshots = New-Object System.Collections.ArrayList

    try {
        foreach ($pidName in $progIds) {
            try { $app = New-Object -ComObject $pidName; $meta.progid = $pidName; break } catch { }
        }
        if ($null -eq $app) {
            $meta.error = "COM ProgID unavailable"
            [System.IO.File]::WriteAllText($jsonlPath, '', [System.Text.UTF8Encoding]::new($false))
            [System.IO.File]::WriteAllText($metaPath, [CellanStatefulUtil]::ToJson($meta) + "`n", [System.Text.UTF8Encoding]::new($false))
            return $meta
        }

        try { $hwnd = [long]$app.Hwnd; if ($hwnd -ne 0) { $ownedPid = [CellanStatefulUtil]::GetPidFromHwnd($hwnd); $meta.pid = $ownedPid } } catch { }
        $wbBefore = 0; try { $wbBefore = [int]$app.Workbooks.Count } catch { }
        if ($ownedPid -gt 0 -and (-not $beforePids.Contains($ownedPid)) -and $wbBefore -eq 0) { $owned = $true }
        $meta.new_private_instance = $owned

        try { $app.Visible = $false } catch { }
        try { $app.DisplayAlerts = $false } catch { }
        try { $app.ScreenUpdating = $false } catch { }
        try { $app.EnableEvents = $false } catch { }
        try { $app.AskToUpdateLinks = $false } catch { }
        try { $app.AutomationSecurity = 3 } catch { }

        $v = ''; $b = ''
        try { $v = [string]$app.Version } catch { }
        try { $b = [string]$app.Build } catch { }
        $meta.engine_version = if ($b) { "$v.$b" } else { $v }
        $meta.available = $true
        $workbooks = $app.Workbooks
        $calcMethod = $null

        foreach ($planObj in $Plans) {
            $wb = $null
            try {
                if ($planObj.PSObject.Properties['workbook'] -and $planObj.workbook -and (Test-Path -LiteralPath ([string]$planObj.workbook))) {
                    $wb = $workbooks.Open([string]$planObj.workbook, 0, $true)
                } else {
                    $wb = $workbooks.Add()
                }
                try { $app.Calculation = -4105 } catch { }
                try { $wb.ForceFullCalculation = $false } catch { }

                # Probe Formula2 & HasSpill once
                if (-not $meta.formula2_supported -and -not $calcMethod) {
                    $s0 = $wb.Worksheets.Item(1); $p0 = $s0.Range('A1')
                    try { $p0.Formula2 = '=1+1'; $meta.formula2_supported = $true } catch { $meta.formula2_supported = $false }
                    try { $null = $p0.HasSpill; $meta.has_spill_supported = $true } catch { $meta.has_spill_supported = $false }
                    $p0.ClearContents()
                    Release-ComObj $p0; Release-ComObj $s0
                }
                $useF2 = [bool]$meta.formula2_supported

                # Build inline sheets
                if ($planObj.PSObject.Properties['sheets'] -and $null -ne $planObj.sheets) {
                    $firstSheetUsed = $false
                    foreach ($shDef in $planObj.sheets) {
                        $ws = $null
                        if (-not $firstSheetUsed) {
                            $ws = $wb.Worksheets.Item(1)
                            $ws.Name = [string]$shDef.name
                            $firstSheetUsed = $true
                        } else {
                            $last = $wb.Worksheets.Item($wb.Worksheets.Count)
                            $ws = $wb.Worksheets.Add([System.Type]::Missing, $last)
                            $ws.Name = [string]$shDef.name
                            Release-ComObj $last
                        }
                        try {
                            try { $ws.Range('A:L').ColumnWidth = 22 } catch { }
                            if ($shDef.PSObject.Properties['cells'] -and $null -ne $shDef.cells) {
                                foreach ($cDef in $shDef.cells) {
                                    $cObj = $ws.Range([string]$cDef.cell)
                                    try { Set-CellTyped -Cell $cObj -Item $cDef -UseFormula2 $useF2 }
                                    finally { Release-ComObj $cObj }
                                }
                            }
                            if ($shDef.PSObject.Properties['hidden_rows'] -and $null -ne $shDef.hidden_rows) {
                                foreach ($hr in $shDef.hidden_rows) {
                                    $rRng = $ws.Range("${hr}:${hr}"); $er = $rRng.EntireRow
                                    try { $er.Hidden = $true } finally { Release-ComObj $er; Release-ComObj $rRng }
                                }
                            }
                        } finally { Release-ComObj $ws }
                    }
                }

                # Initial recalculation + step 0 snapshot
                Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds
                [void]$snapshots.Add((Capture-Snapshot -Workbook $wb -PlanObj $planObj -EngineName $EngineName -StepNum 0 -StepName 'initial' -UseFormula2 $useF2 -HasSpillSupported ([bool]$meta.has_spill_supported)))

                # Execute each step
                foreach ($st in $planObj.steps) {
                    $stNum = [int]$st.step
                    $stName = if ($st.PSObject.Properties['name'] -and $st.name) { [string]$st.name } elseif ($st.PSObject.Properties['label']) { [string]$st.label } else { "step_$stNum" }
                    if ($st.PSObject.Properties['ops'] -and $null -ne $st.ops) {
                        foreach ($op in $st.ops) {
                            Execute-StatefulOp -Workbook $wb -Op $op -UseFormula2 $useF2
                        }
                    } elseif ($st.PSObject.Properties['op'] -and $st.op) {
                        Execute-StatefulOp -Workbook $wb -Op $st -UseFormula2 $useF2
                    }
                    Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds
                    [void]$snapshots.Add((Capture-Snapshot -Workbook $wb -PlanObj $planObj -EngineName $EngineName -StepNum $stNum -StepName $stName -UseFormula2 $useF2 -HasSpillSupported ([bool]$meta.has_spill_supported)))
                }
            } finally {
                if ($null -ne $wb) { try { $wb.Close($false) } catch { }; FinalRelease-ComObj $wb }
            }
        }

        $meta.snapshot_count = $snapshots.Count
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        $writer = New-Object System.IO.StreamWriter($jsonlPath, $false, $utf8NoBom)
        try {
            foreach ($snap in $snapshots) {
                $writer.WriteLine([CellanStatefulUtil]::ToJson($snap))
            }
        } finally { $writer.Dispose() }
    } catch {
        $meta.error = $_.Exception.Message
        throw
    } finally {
        FinalRelease-ComObj $workbooks
        if ($null -ne $app) {
            if ($owned) { try { $app.Quit() } catch { } }
            FinalRelease-ComObj $app
        }
        $workbooks = $null; $app = $null
        [GC]::Collect(); [GC]::WaitForPendingFinalizers(); [GC]::Collect(); [GC]::WaitForPendingFinalizers()
        if ($owned -and $ownedPid -gt 0) {
            Start-Sleep -Milliseconds 300
            if (Get-Process -Id $ownedPid -ErrorAction SilentlyContinue) {
                Start-Sleep -Milliseconds 1000
                try { Stop-Process -Id $ownedPid -Force -ErrorAction SilentlyContinue } catch { }
            }
        }
        $sw.Stop()
        $meta.duration_ms = [int]$sw.ElapsedMilliseconds
        [System.IO.File]::WriteAllText($metaPath, [CellanStatefulUtil]::ToJson($meta) + "`n", [System.Text.UTF8Encoding]::new($false))
    }
    return $meta
}

# Entry point
$planAbs = (Resolve-Path -LiteralPath $Plan).Path
if (-not (Test-Path -LiteralPath $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }
$outAbs = (Resolve-Path -LiteralPath $OutDir).Path

$rawJson = [System.IO.File]::ReadAllText($planAbs, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
$plans = if ($rawJson -is [System.Array]) { $rawJson } else { @($rawJson) }

$engines = if ($Engine -eq 'both') { @('excel', 'wps') } else { @($Engine) }
foreach ($eng in $engines) {
    Write-Output "[stateful_oracle] Running $eng on $($plans.Count) plans..."
    $m = Run-StatefulEngine -EngineName $eng -Plans $plans -OutDirectory $outAbs
    Write-Output "[stateful_oracle] ${eng}: available=$($m.available) version=$($m.engine_version) snapshots=$($m.snapshot_count) private=$($m.new_private_instance) duration_ms=$($m.duration_ms)"
}
