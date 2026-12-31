<#
.SYNOPSIS
  High-speed bulk Excel & WPS COM Formula Oracle (Schema v1).

.DESCRIPTION
  Evaluates cases.jsonl against real Microsoft Excel (Excel.Application) and/or
  Kingsoft WPS Spreadsheets (KET.Application) using batched 2D array writes
  (Range.Formula2 with automatic fallback to Range.Formula) and bulk 2D reads
  (Range.Value2 with Range.Text rich-error cross-check).

  Process safety:
  - Never kills pre-existing EXCEL.EXE or et.exe processes by name.
  - Tracks PID via Hwnd -> GetWindowThreadProcessId and pre-launch PID snapshot;
    only calls Quit() on newly spawned private COM instances.
  - All COM references are explicitly released in try/finally blocks.
#>
[CmdletBinding()]
param(
    [ValidateSet('excel', 'wps', 'both')]
    [string]$Engine = 'both',

    [string]$Cases = '',

    [string]$Fixture = '',

    [string]$OutDir = '',

    [ValidateRange(1, 5000)]
    [int]$BatchSize = 1000,

    [ValidateRange(2, 100)]
    [int]$ArraySlotRows = 20,

    [ValidateRange(2, 50)]
    [int]$ArraySlotCols = 12,

    [ValidateRange(1, 200)]
    [int]$ArraySlotsPerBatch = 40,

    [ValidateRange(10, 86400)]
    [int]$TimeoutSeconds = 300
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\office-session.ps1')

# ---------------------------------------------------------------------------
# Inline C# helper: fast exact-G17 JSON serializer + Win32 codepage P/Invoke
# ---------------------------------------------------------------------------
if (-not ('CellanOracleUtil' -as [type])) {
    Add-Type -ReferencedAssemblies ([System.Management.Automation.PSObject].Assembly.Location) -TypeDefinition @'
using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.Management.Automation;
using System.Runtime.InteropServices;
using System.Text;

public static class CellanOracleUtil
{
    [DllImport("kernel32.dll")]
    public static extern uint GetACP();

    [DllImport("kernel32.dll")]
    public static extern uint GetOEMCP();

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
                    else
                    {
                        sb.Append(c);
                    }
                    break;
            }
        }
        sb.Append('"');
    }

    private static void WriteJson(object obj, StringBuilder sb)
    {
        while (obj is PSObject)
        {
            obj = ((PSObject)obj).BaseObject;
        }
        if (obj == null || obj is DBNull)
        {
            sb.Append("null");
            return;
        }
        if (obj is bool)
        {
            sb.Append(((bool)obj) ? "true" : "false");
            return;
        }
        if (obj is string)
        {
            WriteString((string)obj, sb);
            return;
        }
        if (obj is int || obj is long || obj is short || obj is byte || obj is uint || obj is ulong)
        {
            sb.Append(Convert.ToString(obj, CultureInfo.InvariantCulture));
            return;
        }
        if (obj is double || obj is float || obj is decimal)
        {
            double d = Convert.ToDouble(obj, CultureInfo.InvariantCulture);
            if (double.IsNaN(d) || double.IsInfinity(d))
            {
                WriteString(d.ToString(CultureInfo.InvariantCulture), sb);
            }
            else
            {
                if (d == 0.0) d = 0.0;
                sb.Append(d.ToString("G17", CultureInfo.InvariantCulture));
            }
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
        var enumerable = obj as IEnumerable;
        if (enumerable != null)
        {
            sb.Append('[');
            bool first = true;
            foreach (var item in enumerable)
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

# Canonical CVErr map (COM signed Int32 codes returned by Range.Value2)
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

function Release-ComObj {
    param([object]$Obj)
    if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) {
        try { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($Obj) }
        catch { }
    }
}

function FinalRelease-ComObj {
    param([object]$Obj)
    if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) {
        try { [void][System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($Obj) }
        catch { }
    }
}

function Ensure-LeadingEq {
    param([string]$Formula)
    if ($null -eq $Formula) { return '' }
    $t = $Formula.Trim()
    if (-not $t.StartsWith('=')) { return '=' + $t }
    return $t
}

function Test-PositionSensitiveFormula {
    param([string]$Formula)
    if ([string]::IsNullOrWhiteSpace($Formula)) { return $false }
    $stripped = [regex]::Replace($Formula, '"(?:[^"]|"")*"|''(?:[^'']|'''')*''', '""')
    if ($stripped.Contains('@')) { return $true }
    if ($stripped -match '(?i)(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?SINGLE\s*\(') { return $true }
    if ($stripped -match '(?i)(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?(?:ROW|COLUMN|SHEET)\s*\(\s*\)') { return $true }
    if ($stripped -match '(?i)(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?CELL\s*\([^,)]*\)') { return $true }
    if ($stripped -match '(?i)(?<![A-Za-z0-9_.])(?:_XLFN\.|_XLWS\.)?INDIRECT\s*\(') {
        $lits = [regex]::Matches($Formula, '"((?:[^"]|"")*)"')
        if ($lits.Count -eq 0) { return $true }
        foreach ($m in $lits) {
            $lit = $m.Groups[1].Value.Replace('""', '"')
            if ((-not $lit.Contains('!')) -or ($lit -match '(?i)(?:R\[|C\[|\bRC(?![0-9]))')) {
                return $true
            }
        }
    }
    $noQual = [regex]::Replace($stripped, '(?:[A-Za-z_][A-Za-z0-9_.]*|""|'''')!(?:\$?[A-Za-z]{1,3}\$?\d+(?::\$?[A-Za-z]{1,3}\$?\d+)?)', ' ')
    $a1Matches = [regex]::Matches($noQual, '(?<![A-Za-z0-9_!.$])\$?([A-Za-z]{1,3})\$?([1-9][0-9]*)(?![A-Za-z0-9_.(])')
    foreach ($m in $a1Matches) {
        $colS = $m.Groups[1].Value.ToUpperInvariant()
        $rowN = 0
        if ([int]::TryParse($m.Groups[2].Value, [ref]$rowN)) {
            if ($rowN -le 1048576 -and ($colS.Length -lt 3 -or [string]::CompareOrdinal($colS, 'XFD') -le 0)) {
                return $true
            }
        }
    }
    return $false
}

function Resolve-CaseTargetCoordinate {
    param([object]$Case)
    $sheetName = 'Eval'
    if ($null -ne $Case -and $Case.PSObject.Properties['sheet'] -and -not [string]::IsNullOrWhiteSpace([string]$Case.sheet)) {
        $sheetName = ([string]$Case.sheet).Trim()
    }
    $cellAddr = 'A1'
    if ($null -ne $Case -and $Case.PSObject.Properties['cell'] -and -not [string]::IsNullOrWhiteSpace([string]$Case.cell)) {
        $cellAddr = (([string]$Case.cell).Trim().ToUpperInvariant()) -replace '\$', ''
    }
    $isNonDefault = (-not $sheetName.Equals('Eval', [StringComparison]::OrdinalIgnoreCase)) -or ($cellAddr -ne 'A1')
    return [ordered]@{
        sheet = $sheetName
        cell = $cellAddr
        coord = "${sheetName}!${cellAddr}"
        is_non_default = $isNonDefault
    }
}

function Test-CaseRequiresExactCoordinate {
    param([object]$Case)
    if ($null -eq $Case) { return $false }
    $hasSetup = (($Case.PSObject.Properties['setup'] -and $null -ne $Case.setup -and @($Case.setup).Count -gt 0) -or
                 ($Case.PSObject.Properties['inputs'] -and $null -ne $Case.inputs -and @($Case.inputs).Count -gt 0))
    $hasHidden = ($Case.PSObject.Properties['hidden_rows'] -and $null -ne $Case.hidden_rows -and @($Case.hidden_rows).Count -gt 0)
    $hasNames = ($Case.PSObject.Properties['names'] -and $null -ne $Case.names -and @($Case.names).Count -gt 0)
    $hasDateSys = ($Case.PSObject.Properties['date_system'] -and $null -ne $Case.date_system -and [string]$Case.date_system -ne '')
    $hasCse = ($Case.PSObject.Properties['cse_range'] -and $null -ne $Case.cse_range -and [string]$Case.cse_range -ne '')
    $isIsoFlag = ($Case.PSObject.Properties['isolated'] -and [bool]$Case.isolated)
    $isPosFlag = ($Case.PSObject.Properties['position_sensitive'] -and [bool]$Case.position_sensitive)
    $target = Resolve-CaseTargetCoordinate -Case $Case
    $isPosFormula = Test-PositionSensitiveFormula -Formula ([string]$Case.formula)
    return ($isIsoFlag -or $isPosFlag -or $hasSetup -or $hasHidden -or $hasNames -or $hasDateSys -or $hasCse -or $target.is_non_default -or $isPosFormula)
}

function Get-OracleCaseRouting {
    param(
        [System.Collections.IList]$AllCases,
        [int]$BatchSize = 1000,
        [int]$ArraySlotRows = 20,
        [int]$ArraySlotsPerBatch = 40
    )
    $scalarQueue   = New-Object System.Collections.ArrayList
    $arrayQueue    = New-Object System.Collections.ArrayList
    $isolatedQueue = New-Object System.Collections.ArrayList
    $coordsById    = [ordered]@{}
    $phaseById     = [ordered]@{}

    foreach ($c in $AllCases) {
        $requiresExact = Test-CaseRequiresExactCoordinate -Case $c
        $maxR = if ($c.PSObject.Properties['max_rows'] -and $null -ne $c.max_rows) { [int]$c.max_rows } else { 1 }
        $maxC = if ($c.PSObject.Properties['max_cols'] -and $null -ne $c.max_cols) { [int]$c.max_cols } else { 1 }
        $isArr = (($c.PSObject.Properties['is_array'] -and [bool]$c.is_array) -or ($maxR -gt 1) -or ($maxC -gt 1))

        if ($requiresExact) {
            [void]$isolatedQueue.Add($c)
            $t = Resolve-CaseTargetCoordinate -Case $c
            $coordsById[$c.id] = $t.coord
            $phaseById[$c.id] = 'isolated'
        } elseif ($isArr) {
            $slotIdx = $arrayQueue.Count % $ArraySlotsPerBatch
            $slotHeight = $ArraySlotRows + 2
            $anchorRow = $slotIdx * $slotHeight + 1
            [void]$arrayQueue.Add($c)
            $coordsById[$c.id] = "_OracleArray!A${anchorRow}"
            $phaseById[$c.id] = 'array'
        } else {
            $rowIdx = ($scalarQueue.Count % $BatchSize) + 1
            [void]$scalarQueue.Add($c)
            $coordsById[$c.id] = "_OracleScalar!A${rowIdx}"
            $phaseById[$c.id] = 'scalar'
        }
    }

    return [ordered]@{
        scalar = $scalarQueue
        array = $arrayQueue
        isolated = $isolatedQueue
        coords_by_id = $coordsById
        phase_by_id = $phaseById
    }
}

function Convert-ColIndexToLetters {
    param([int]$Col)
    $s = ''
    $n = $Col
    while ($n -gt 0) {
        $rem = [int](($n - 1) % 26)
        $s = [char][int](65 + $rem) + $s
        $n = [int][math]::Floor(($n - 1) / 26)
    }
    return $s
}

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

function Normalize-ErrorText {
    param([string]$Text)
    if ($null -eq $Text) { return $null }
    $t = $Text.Trim()
    if ($script:LocalizedErrorMap.ContainsKey($t)) {
        return $script:LocalizedErrorMap[$t]
    }
    $up = $t.ToUpperInvariant()
    if ($script:KnownErrorTexts -contains $up) {
        return $up
    }
    return $null
}

function Get-CellByRC {
    param([object]$Sheet, [int]$Row, [int]$Col)
    $colL = Convert-ColIndexToLetters $Col
    return $Sheet.Range("${colL}${Row}")
}

function Decode-ComErrorCode {
    param([int]$Code, [object]$Sheet, [int]$Row, [int]$Col)
    $mapped = $null
    if ($script:CvErrMap.ContainsKey($Code)) {
        $mapped = $script:CvErrMap[$Code]
    }
    $text = $null
    # Only cross-check Range.Text when code is #VALUE! (2015, which rich errors can collapse into)
    # or when code is not in our known CVErr table.
    if ($null -ne $Sheet -and ($null -eq $mapped -or $Code -eq -2146826273)) {
        $cell = $null
        try {
            $cell = Get-CellByRC -Sheet $Sheet -Row $Row -Col $Col
            $t = $cell.Text
            if ($t -is [string]) {
                $text = $t.Trim()
                $norm = Normalize-ErrorText $text
                if ($null -ne $norm) {
                    $mapped = $norm
                }
            }
        } catch {
        } finally {
            Release-ComObj $cell
        }
    }
    if ($null -eq $mapped) {
        $mapped = '#VALUE!'
    }
    return @{
        val = [ordered]@{ type = 'error'; value = $mapped }
        display = $text
    }
}

function Convert-ComScalarValue {
    param([object]$Raw, [object]$Sheet = $null, [int]$Row = 0, [int]$Col = 0)
    if ($null -eq $Raw -or $Raw -is [System.DBNull]) {
        return @{ val = [ordered]@{ type = 'blank'; value = $null }; display = $null }
    }
    if ($Raw -is [bool]) {
        return @{ val = [ordered]@{ type = 'boolean'; value = [bool]$Raw }; display = $null }
    }
    if ($Raw -is [string]) {
        return @{ val = [ordered]@{ type = 'string'; value = [string]$Raw }; display = [string]$Raw }
    }
    if ($Raw -is [System.Runtime.InteropServices.ErrorWrapper]) {
        return Decode-ComErrorCode -Code ([int]$Raw.ErrorCode) -Sheet $Sheet -Row $Row -Col $Col
    }
    if ($Raw -is [int] -or $Raw -is [int32]) {
        $iv = [int]$Raw
        if ($iv -le -2146826200 -and $iv -ge -2146826300) {
            return Decode-ComErrorCode -Code $iv -Sheet $Sheet -Row $Row -Col $Col
        }
        $d = [double]$iv
        if ($d -eq 0.0) { $d = [double]0.0 }
        return @{ val = [ordered]@{ type = 'number'; value = $d }; display = $null }
    }
    if ($Raw -is [double] -or $Raw -is [float] -or $Raw -is [decimal] -or $Raw -is [long]) {
        $d = [double]$Raw
        if ([double]::IsNaN($d)) {
            return @{ val = [ordered]@{ type = 'nonfinite'; value = 'NaN' }; display = 'NaN' }
        }
        if ([double]::IsPositiveInfinity($d)) {
            return @{ val = [ordered]@{ type = 'nonfinite'; value = 'Inf' }; display = 'Inf' }
        }
        if ([double]::IsNegativeInfinity($d)) {
            return @{ val = [ordered]@{ type = 'nonfinite'; value = '-Inf' }; display = '-Inf' }
        }
        if ($d -eq 0.0) { $d = [double]0.0 }
        return @{ val = [ordered]@{ type = 'number'; value = $d }; display = $null }
    }
    return @{ val = [ordered]@{ type = 'string'; value = [string]$Raw }; display = [string]$Raw }
}

function Wait-CalcDone {
    param(
        [object]$App,
        [int]$TimeoutSec,
        [object]$WitnessSheet = $null,
        [ref]$WitnessTick = $null,
        [System.Collections.IDictionary]$Meta = $null
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSec)
    $pendingSince = $null
    $retriedCalc = $false
    try {
        while ($true) {
            $state = [int]$App.CalculationState
            if ($state -eq 0) { return }  # xlDone
            if ([DateTime]::UtcNow -gt $deadline) {
                throw "Calculation timed out after ${TimeoutSec}s (CalculationState=$state)"
            }
            if ($state -eq 1) {
                # xlCalculating: actively computing, keep waiting
                $pendingSince = $null
                Start-Sleep -Milliseconds 50
                continue
            }
            # state == 2 (xlPending): retry Calculate() once; if still sticky xlPending,
            # verify live calculation via witness cell (known Excel 2021 Build 20326 quirk
            # with unsupported 365 LAMBDA/MAKEARRAY formulas).
            if (-not $retriedCalc) {
                $retriedCalc = $true
                try { $App.Calculate() } catch { }
                $pendingSince = [DateTime]::UtcNow
                Start-Sleep -Milliseconds 50
                continue
            }
            if ($null -ne $pendingSince -and ([DateTime]::UtcNow - $pendingSince).TotalMilliseconds -ge 250) {
                if ($null -ne $WitnessSheet -and $null -ne $WitnessTick) {
                    $WitnessTick.Value = [int]$WitnessTick.Value + 1
                    $tk = [int]$WitnessTick.Value
                    $wIn = $WitnessSheet.Range('Z1')
                    $wOut = $WitnessSheet.Range('Z2')
                    try {
                        $wIn.Value2 = [double]$tk
                        $wOut.Formula = '=Z1*3+1'
                        try { $WitnessSheet.Calculate() } catch { $App.Calculate() }
                        $got = $wOut.Value2
                        if ($got -eq [double]($tk * 3 + 1)) {
                            if ($null -ne $Meta) { $Meta.sticky_xlpending_count = [int]$Meta.sticky_xlpending_count + 1 }
                            return
                        }
                    } finally {
                        Release-ComObj $wIn; Release-ComObj $wOut
                    }
                } else {
                    if ($null -ne $Meta) { $Meta.sticky_xlpending_count = [int]$Meta.sticky_xlpending_count + 1 }
                    return
                }
            }
            Start-Sleep -Milliseconds 50
        }
    } catch {
        if ($_.Exception.Message -like 'Calculation timed out*') { throw }
    }
}

function Invoke-AppRecalc {
    param(
        [object]$App,
        [ref]$CalcMethod,
        [int]$TimeoutSec,
        [object]$WitnessSheet = $null,
        [ref]$WitnessTick = $null,
        [System.Collections.IDictionary]$Meta = $null
    )
    $methods = if ($CalcMethod.Value) { @($CalcMethod.Value) } else { @('CalculateFullRebuild', 'CalculateFull', 'Calculate') }
    foreach ($m in $methods) {
        try {
            $App.$m()
            $CalcMethod.Value = $m
            Wait-CalcDone -App $App -TimeoutSec $TimeoutSec -WitnessSheet $WitnessSheet -WitnessTick $WitnessTick -Meta $Meta
            return
        } catch {
            if ($_.Exception.Message -like 'Calculation timed out*') { throw }
        }
    }
    throw 'No working calculation method on COM Application.'
}

function Set-CellFormulaSafe {
    param([object]$Cell, [string]$Formula, [bool]$UseFormula2)
    $f = Ensure-LeadingEq $Formula
    if ($UseFormula2) {
        $Cell.Formula2 = [string]$f
    } else {
        $Cell.Formula = [string]$f
    }
}

function Set-BatchFormulasRecursive {
    param(
        [object]$Sheet,
        [int]$StartRow,
        [string[]]$Formulas,
        [int]$Offset,
        [int]$Count,
        [bool]$UseFormula2,
        [hashtable]$WriteErrors
    )
    if ($Count -le 0) { return }
    $r1 = $StartRow + $Offset
    $r2 = $r1 + $Count - 1
    $rng = $null
    try {
        if ($Count -eq 1) {
            $rng = $Sheet.Range("A${r1}")
            $f = $Formulas[$Offset]
            if ($UseFormula2) { $rng.Formula2 = [string]$f } else { $rng.Formula = [string]$f }
        } else {
            $arr = New-Object 'object[,]' $Count, 1
            for ($i = 0; $i -lt $Count; $i++) {
                $arr[$i, 0] = [string]$Formulas[$Offset + $i]
            }
            $rng = $Sheet.Range("A${r1}:A${r2}")
            if ($UseFormula2) { $rng.Formula2 = $arr } else { $rng.Formula = $arr }
        }
    } catch {
        if ($Count -eq 1) {
            $WriteErrors[$Offset] = $_.Exception.Message
        } else {
            $half = [math]::Floor($Count / 2)
            Set-BatchFormulasRecursive -Sheet $Sheet -StartRow $StartRow -Formulas $Formulas -Offset $Offset -Count $half -UseFormula2 $UseFormula2 -WriteErrors $WriteErrors
            Set-BatchFormulasRecursive -Sheet $Sheet -StartRow $StartRow -Formulas $Formulas -Offset ($Offset + $half) -Count ($Count - $half) -UseFormula2 $UseFormula2 -WriteErrors $WriteErrors
        }
    } finally {
        Release-ComObj $rng
    }
}

function Get-OrCreateWorksheet {
    param([object]$Workbook, [string]$Name)
    $sheets = $Workbook.Worksheets
    try {
        try {
            return $sheets.Item($Name)
        } catch {
            $last = $sheets.Item($sheets.Count)
            try {
                $added = $sheets.Add([System.Type]::Missing, $last)
                $added.Name = $Name
                return $added
            } finally {
                Release-ComObj $last
            }
        }
    } finally {
        Release-ComObj $sheets
    }
}

function Apply-TypedValueToCell {
    param([object]$Cell, [object]$ValObj)
    if ($null -eq $ValObj) {
        $Cell.ClearContents()
        return
    }
    $t = $ValObj.type
    if ($t -eq 'blank') {
        $Cell.ClearContents()
    } elseif ($t -eq 'number') {
        $Cell.Value2 = [double]$ValObj.value
    } elseif ($t -eq 'boolean') {
        $Cell.Value2 = [bool]$ValObj.value
    } elseif ($t -eq 'string') {
        $Cell.NumberFormat = '@'
        $Cell.Value2 = [string]$ValObj.value
    } elseif ($t -eq 'error') {
        $Cell.Formula = '=' + [string]$ValObj.value
    } else {
        $Cell.Value2 = $ValObj.value
    }
}

function Invoke-EngineRun {
    param(
        [string]$EngineName,
        [System.Collections.ArrayList]$AllCases,
        [string]$FixturePath,
        [string]$OutDirectory
    )

    $jsonlPath = Join-Path $OutDirectory ("oracle_${EngineName}.jsonl")
    $metaPath  = Join-Path $OutDirectory ("oracle_${EngineName}.meta.json")
    $swTotal   = [System.Diagnostics.Stopwatch]::StartNew()

    $meta = [ordered]@{
        inputs = $inputHashes
        engine = $EngineName
        available = $false
        progid = $null
        engine_version = $null
        build = $null
        pid = $null
        new_private_instance = $false
        formula2_supported = $false
        has_spill_supported = $false
        calc_method = $null
        date1904 = $false
        acp = [int][CellanOracleUtil]::GetACP()
        oemcp = [int][CellanOracleUtil]::GetOEMCP()
        powershell_version = [string]$PSVersionTable.PSVersion
        case_count = $AllCases.Count
        scalar_batch_count = 0
        array_slot_count = 0
        spill_retry_count = 0
        isolated_count = 0
        write_error_count = 0
        sticky_xlpending_count = 0
        duration_ms = 0
        error = $null
    }

    $progIds = if ($EngineName -eq 'excel') {
        @('Excel.Application')
    } else {
        @('KET.Application', 'ket.Application', 'ET.Application')
    }

    $session = $null
    $app = $null
    $workbooks = $null
    $wb = $null
    $wsScalar = $null
    $wsArray = $null
    $tempFixture = $null
    $resultsById = @{}

    try {
        try {
            $session = New-CellanOfficeSession $progIds
        } catch {
            $meta.error = $_.Exception.Message
            [System.IO.File]::WriteAllText($jsonlPath, '', [System.Text.UTF8Encoding]::new($false))
            return $meta
        }
        $app = $session.App
        $meta.progid = $session.ProgId
        $meta.pid = $session.Process.Id
        $meta.new_private_instance = $true

        # Configure COM app safely
        try { $app.Visible = $false } catch { }
        try { $app.DisplayAlerts = $false } catch { }
        try { $app.ScreenUpdating = $false } catch { }
        try { $app.EnableEvents = $false } catch { }
        try { $app.AskToUpdateLinks = $false } catch { }
        try { $app.AutomationSecurity = 3 } catch { }

        $verStr = ''
        $buildStr = ''
        try { $verStr = [string]$app.Version } catch { }
        try { $buildStr = [string]$app.Build } catch { }
        $meta.engine_version = if ($buildStr) { "$verStr.$buildStr" } else { $verStr }
        $meta.build = $buildStr
        $meta.available = $true

        $workbooks = $app.Workbooks
        if ($FixturePath -and (Test-Path -LiteralPath $FixturePath)) {
            # Copy fixture to a temp path in OutDir so original fixture is never locked/modified
            $tempFixture = Join-Path $OutDirectory ("_tmp_fixture_${EngineName}_$([Guid]::NewGuid().ToString('N').Substring(0,8)).xlsx")
            Copy-Item -LiteralPath $FixturePath -Destination $tempFixture -Force
            $wb = $workbooks.Open($tempFixture, 0, $true, [Type]::Missing, 'placeholder', 'placeholder', $true)
        } else {
            $wb = $workbooks.Add()
            $s1 = $wb.Worksheets.Item(1)
            try { $s1.Name = 'Eval' } catch { } finally { Release-ComObj $s1 }
        }

        # Use manual calculation mode during bulk writes; explicit Invoke-AppRecalc triggers full rebuild
        try { $app.Calculation = -4135 } catch { }  # xlCalculationManual
        try { $wb.ForceFullCalculation = $false } catch { }
        try { $meta.date1904 = [bool]$wb.Date1904 } catch { }

        $calcMethod = $null
        $witnessTick = 100
        $wsScalar = Get-OrCreateWorksheet -Workbook $wb -Name '_OracleScalar'
        $wsArray  = Get-OrCreateWorksheet -Workbook $wb -Name '_OracleArray'

        # Set column widths wide so Range.Text never collapses errors into ###
        try {
            $cRng = $wsScalar.Range('A:C')
            $cRng.ColumnWidth = 28
            Release-ComObj $cRng
            $endColL = Convert-ColIndexToLetters ($ArraySlotCols + 2)
            $aRng = $wsArray.Range("A:${endColL}")
            $aRng.ColumnWidth = 24
            Release-ComObj $aRng
        } catch { }

        # Probe Formula2 and HasSpill capability
        $probeCell = $wsScalar.Range('A1')
        try {
            try {
                $probeCell.Formula2 = '=1+1'
                $meta.formula2_supported = $true
            } catch {
                $meta.formula2_supported = $false
                $probeCell.Formula = '=1+1'
            }
            Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds -WitnessSheet $wsScalar -WitnessTick ([ref]$witnessTick) -Meta $meta
            try {
                $null = $probeCell.HasSpill
                $meta.has_spill_supported = $true
            } catch {
                $meta.has_spill_supported = $false
            }
            $probeCell.ClearContents()
        } finally {
            Release-ComObj $probeCell
        }
        $meta.calc_method = $calcMethod

        # Partition cases into scalar_batch, array_batch, isolated (routing all position-sensitive
        # and explicit-target-coordinate cases to exact-coordinate Phase 3 independently of batch size/order)
        $routing = Get-OracleCaseRouting -AllCases $AllCases -BatchSize $BatchSize -ArraySlotRows $ArraySlotRows -ArraySlotsPerBatch $ArraySlotsPerBatch
        $scalarQueue   = $routing.scalar
        $arrayQueue    = $routing.array
        $isolatedQueue = $routing.isolated

        $meta.scalar_batch_count = $scalarQueue.Count
        $meta.isolated_count = $isolatedQueue.Count

        # -------------------------------------------------------------------
        # Phase 1: High-speed bulk scalar batches
        # -------------------------------------------------------------------
        $useF2 = [bool]$meta.formula2_supported
        for ($start = 0; $start -lt $scalarQueue.Count; $start += $BatchSize) {
            $end = [math]::Min($start + $BatchSize, $scalarQueue.Count)
            $n = $end - $start
            $batchSw = [System.Diagnostics.Stopwatch]::StartNew()

            $clearRng = $wsScalar.Range("A1:C$($n + 2)")
            try { $clearRng.ClearContents(); $clearRng.NumberFormat = 'General' } finally { Release-ComObj $clearRng }

            $formulas = New-Object 'string[]' $n
            for ($i = 0; $i -lt $n; $i++) {
                $formulas[$i] = Ensure-LeadingEq ([string]$scalarQueue[$start + $i].formula)
            }

            $writeErrors = @{}
            Set-BatchFormulasRecursive -Sheet $wsScalar -StartRow 1 -Formulas $formulas -Offset 0 -Count $n -UseFormula2 $useF2 -WriteErrors $writeErrors

            Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds -WitnessSheet $wsScalar -WitnessTick ([ref]$witnessTick) -Meta $meta

            # Bulk read A1:B(n+1) — Col B detects horizontal spill, row n+1 detects last-row downward spill
            $readRng = $wsScalar.Range("A1:B$($n + 1)")
            $vals2d = $null
            try { $vals2d = $readRng.Value2 } finally { Release-ComObj $readRng }

            $batchSw.Stop()
            $perCaseUs = [int][math]::Max(1, [math]::Floor(($batchSw.Elapsed.TotalMilliseconds * 1000.0) / $n))

            $lbR = $vals2d.GetLowerBound(0)
            $lbC = $vals2d.GetLowerBound(1)

            for ($i = 0; $i -lt $n; $i++) {
                $c = $scalarQueue[$start + $i]
                $rowIdx = $i + 1
                $arrR = $lbR + $i
                if ($writeErrors.ContainsKey($i)) {
                    $meta.write_error_count++
                    $resultsById[$c.id] = [ordered]@{
                        id = $c.id
                        engine = $EngineName
                        engine_version = $meta.engine_version
                        formula = $formulas[$i]
                        function = $c.function
                        volatile = [bool]$c.volatile
                        status = 'write_error'
                        result = $null
                        display = $null
                        formula_written = $null
                        eval_coord = "_OracleScalar!A${rowIdx}"
                        spill_shape = @(1, 1)
                        spill_truncated = $false
                        guard_clean = $true
                        circular = $false
                        elapsed_us = $perCaseUs
                        error_msg = $writeErrors[$i]
                    }
                    continue
                }

                $rawA = $vals2d.GetValue($arrR, $lbC)
                $rawB = $vals2d.GetValue($arrR, $lbC + 1)
                $horizSpill = ($null -ne $rawB -and -not ($rawB -is [System.DBNull]))
                $lastRowDownSpill = ($i -eq ($n - 1)) -and ($null -ne $vals2d.GetValue($lbR + $n, $lbC) -and -not ($vals2d.GetValue($lbR + $n, $lbC) -is [System.DBNull]))

                $dec = Convert-ComScalarValue -Raw $rawA -Sheet $wsScalar -Row $rowIdx -Col 1
                $isSpillErr = ($dec.val.type -eq 'error' -and $dec.val.value -eq '#SPILL!')

                if ($horizSpill -or $lastRowDownSpill -or $isSpillErr) {
                    # Unexpected spill or spill collision: re-run in isolated array slot!
                    [void]$arrayQueue.Add($c)
                    $meta.spill_retry_count++
                    continue
                }

                $resultsById[$c.id] = [ordered]@{
                    id = $c.id
                    engine = $EngineName
                    engine_version = $meta.engine_version
                    formula = $formulas[$i]
                    function = $c.function
                    volatile = [bool]$c.volatile
                    status = 'ok'
                    result = $dec.val
                    display = $dec.display
                    formula_written = $formulas[$i]
                    eval_coord = "_OracleScalar!A${rowIdx}"
                    spill_shape = @(1, 1)
                    spill_truncated = $false
                    guard_clean = $true
                    circular = $false
                    elapsed_us = $perCaseUs
                    error_msg = $null
                }
            }
        }

        # -------------------------------------------------------------------
        # Phase 2: Dynamic array & spill-retry isolated slots (batched!)
        # -------------------------------------------------------------------
        $meta.array_slot_count = $arrayQueue.Count
        $slotHeight = $ArraySlotRows + 2   # data rows + 1 guard row + 1 empty separator
        $slotWidth  = $ArraySlotCols + 1   # data cols + 1 guard col
        $slotEndColL = Convert-ColIndexToLetters $slotWidth

        for ($start = 0; $start -lt $arrayQueue.Count; $start += $ArraySlotsPerBatch) {
            $end = [math]::Min($start + $ArraySlotsPerBatch, $arrayQueue.Count)
            $count = $end - $start
            $totalRows = $count * $slotHeight
            $batchSw = [System.Diagnostics.Stopwatch]::StartNew()

            $clearRng = $wsArray.Range("A1:${slotEndColL}$($totalRows + 2)")
            try { $clearRng.ClearContents(); $clearRng.NumberFormat = 'General' } finally { Release-ComObj $clearRng }

            $slotErrors = @{}
            $slotFormulas = New-Object 'string[]' $count
            for ($s = 0; $s -lt $count; $s++) {
                $c = $arrayQueue[$start + $s]
                $anchorRow = $s * $slotHeight + 1
                $f = Ensure-LeadingEq ([string]$c.formula)
                $slotFormulas[$s] = $f
                $anchorCell = $wsArray.Range("A${anchorRow}")
                try {
                    Set-CellFormulaSafe -Cell $anchorCell -Formula $f -UseFormula2 $useF2
                } catch {
                    $slotErrors[$s] = $_.Exception.Message
                } finally {
                    Release-ComObj $anchorCell
                }
            }

            Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds -WitnessSheet $wsScalar -WitnessTick ([ref]$witnessTick) -Meta $meta

            $readRng = $wsArray.Range("A1:${slotEndColL}${totalRows}")
            $block2d = $null
            try { $block2d = $readRng.Value2 } finally { Release-ComObj $readRng }

            $batchSw.Stop()
            $perCaseUs = [int][math]::Max(1, [math]::Floor(($batchSw.Elapsed.TotalMilliseconds * 1000.0) / $count))

            $blkLbR = $block2d.GetLowerBound(0)
            $blkLbC = $block2d.GetLowerBound(1)

            for ($s = 0; $s -lt $count; $s++) {
                $c = $arrayQueue[$start + $s]
                $anchorRow = $s * $slotHeight + 1
                $anchorIdx = $blkLbR + ($anchorRow - 1)

                if ($slotErrors.ContainsKey($s)) {
                    $meta.write_error_count++
                    $resultsById[$c.id] = [ordered]@{
                        id = $c.id
                        engine = $EngineName
                        engine_version = $meta.engine_version
                        formula = $slotFormulas[$s]
                        function = $c.function
                        volatile = [bool]$c.volatile
                        status = 'write_error'
                        result = $null
                        display = $null
                        formula_written = $null
                        eval_coord = "_OracleArray!A${anchorRow}"
                        spill_shape = @(1, 1)
                        spill_truncated = $false
                        guard_clean = $true
                        circular = $false
                        elapsed_us = $perCaseUs
                        error_msg = $slotErrors[$s]
                    }
                    continue
                }

                $spillR = 1
                $spillC = 1
                $spillTruncated = $false
                $guardClean = $true
                $usedHasSpill = $false

                if ($meta.has_spill_supported) {
                    $aCell = $wsArray.Range("A${anchorRow}")
                    try {
                        if ([bool]$aCell.HasSpill) {
                            $spRng = $aCell.SpillingToRange
                            try {
                                $spillR = [int]$spRng.Rows.Count
                                $spillC = [int]$spRng.Columns.Count
                                $usedHasSpill = $true
                            } finally {
                                Release-ComObj $spRng
                            }
                        }
                    } catch { } finally {
                        Release-ComObj $aCell
                    }
                }

                if (-not $usedHasSpill) {
                    # Detect bounding box from block2d (non-blank includes "")
                    $maxRFound = 1
                    $maxCFound = 1
                    for ($r = 0; $r -lt ($ArraySlotRows + 1); $r++) {
                        for ($colOff = 0; $colOff -lt $slotWidth; $colOff++) {
                            $v = $block2d.GetValue($anchorIdx + $r, $blkLbC + $colOff)
                            if ($null -ne $v -and -not ($v -is [System.DBNull])) {
                                if (($r + 1) -gt $maxRFound) { $maxRFound = $r + 1 }
                                if (($colOff + 1) -gt $maxCFound) { $maxCFound = $colOff + 1 }
                            }
                        }
                    }
                    $spillR = $maxRFound
                    $spillC = $maxCFound
                }

                if ($spillR -gt $ArraySlotRows) {
                    $spillTruncated = $true
                    $guardClean = $false
                    $spillR = $ArraySlotRows
                }
                if ($spillC -gt $ArraySlotCols) {
                    $spillTruncated = $true
                    $guardClean = $false
                    $spillC = $ArraySlotCols
                }

                # Check +1 guard row & guard col inside block2d when not truncated
                if (-not $spillTruncated) {
                    if ($spillR -le $ArraySlotRows) {
                        for ($colOff = 0; $colOff -lt $spillC; $colOff++) {
                            $gv = $block2d.GetValue($anchorIdx + $spillR, $blkLbC + $colOff)
                            if ($null -ne $gv -and -not ($gv -is [System.DBNull])) { $guardClean = $false }
                        }
                    }
                    if ($spillC -le $ArraySlotCols) {
                        for ($r = 0; $r -lt $spillR; $r++) {
                            $gv = $block2d.GetValue($anchorIdx + $r, $blkLbC + $spillC)
                            if ($null -ne $gv -and -not ($gv -is [System.DBNull])) { $guardClean = $false }
                        }
                    }
                }

                if ($spillR -eq 1 -and $spillC -eq 1) {
                    $dec = Convert-ComScalarValue -Raw ($block2d.GetValue($anchorIdx, $blkLbC)) -Sheet $wsArray -Row $anchorRow -Col 1
                    $resVal = $dec.val
                    $disp = $dec.display
                } else {
                    $rowsList = New-Object System.Collections.ArrayList
                    for ($r = 0; $r -lt $spillR; $r++) {
                        $rowArr = New-Object System.Collections.ArrayList
                        for ($colOff = 0; $colOff -lt $spillC; $colOff++) {
                            $dec = Convert-ComScalarValue -Raw ($block2d.GetValue($anchorIdx + $r, $blkLbC + $colOff)) -Sheet $wsArray -Row ($anchorRow + $r) -Col ($colOff + 1)
                            [void]$rowArr.Add($dec.val)
                        }
                        [void]$rowsList.Add($rowArr)
                    }
                    $resVal = [ordered]@{
                        type = 'array'
                        rows = $spillR
                        cols = $spillC
                        value = $rowsList
                    }
                    $disp = $null
                }

                $resultsById[$c.id] = [ordered]@{
                    id = $c.id
                    engine = $EngineName
                    engine_version = $meta.engine_version
                    formula = $slotFormulas[$s]
                    function = $c.function
                    volatile = [bool]$c.volatile
                    status = 'ok'
                    result = $resVal
                    display = $disp
                    formula_written = $slotFormulas[$s]
                    eval_coord = "_OracleArray!A${anchorRow}"
                    spill_shape = @($spillR, $spillC)
                    spill_truncated = $spillTruncated
                    guard_clean = $guardClean
                    circular = $false
                    elapsed_us = $perCaseUs
                    error_msg = $null
                }
            }
        }

        # -------------------------------------------------------------------
        # Phase 3: Isolated / exact-coordinate / setup cases
        # -------------------------------------------------------------------
        $origDate1904 = [bool]$meta.date1904
        foreach ($c in $isolatedQueue) {
            # The scratch batches and every prior isolated case may have
            # overwritten original cells, names, array formulas or formats.
            # Discard the entire working copy without saving. Reopen from
            # the unchanged private fixture before applying this case.
            FinalRelease-ComObj $wsScalar
            FinalRelease-ComObj $wsArray
            $wsScalar = $null
            $wsArray = $null
            $wb.Close($false)
            FinalRelease-ComObj $wb
            $wb = $null
            if ($tempFixture) {
                $wb = $workbooks.Open($tempFixture, 0, $true, [Type]::Missing, 'placeholder', 'placeholder', $true)
            } else {
                $wb = $workbooks.Add()
                $s1 = $wb.Worksheets.Item(1)
                try { $s1.Name = 'Eval' } finally { Release-ComObj $s1 }
            }
            try { $app.Calculation = -4135 } catch { }
            try { $wb.ForceFullCalculation = $false } catch { }
            $wsScalar = Get-OrCreateWorksheet -Workbook $wb -Name '_OracleScalar'
            $caseSw = [System.Diagnostics.Stopwatch]::StartNew()
            $targetCoord = Resolve-CaseTargetCoordinate -Case $c
            $targetSheetName = $targetCoord.sheet
            $targetCellAddr  = $targetCoord.cell
            $f = Ensure-LeadingEq ([string]$c.formula)
            $maxR = if ($null -ne $c.max_rows -and [int]$c.max_rows -gt 1) { [int]$c.max_rows } elseif ([bool]$c.is_array) { $ArraySlotRows } else { 1 }
            $maxC = if ($null -ne $c.max_cols -and [int]$c.max_cols -gt 1) { [int]$c.max_cols } elseif ([bool]$c.is_array) { $ArraySlotCols } else { 1 }

            $wsTarget = Get-OrCreateWorksheet -Workbook $wb -Name $targetSheetName
            $touchedSheets = New-Object System.Collections.ArrayList

            try {
                if ($c.date_system -eq '1904' -and (-not $origDate1904)) {
                    $wb.Date1904 = $true
                } elseif ($c.date_system -eq '1900' -and $origDate1904) {
                    $wb.Date1904 = $false
                }

                # Apply setup / inputs (supports both Schema v1 `setup` and alias `inputs`)
                $setupItems = if ($null -ne $c.setup) { $c.setup } elseif ($null -ne $c.inputs) { $c.inputs } else { $null }
                if ($null -ne $setupItems) {
                    foreach ($item in $setupItems) {
                        $sName = if ($item.sheet) { [string]$item.sheet } else { $targetSheetName }
                        $sWs = Get-OrCreateWorksheet -Workbook $wb -Name $sName
                        [void]$touchedSheets.Add($sWs)
                        $sCell = $sWs.Range([string]$item.cell)
                        try {
                            if ($item.formula) {
                                Set-CellFormulaSafe -Cell $sCell -Formula ([string]$item.formula) -UseFormula2 $useF2
                            } elseif ($item.value -is [PSCustomObject] -and $null -ne $item.value.type) {
                                Apply-TypedValueToCell -Cell $sCell -ValObj $item.value
                            } elseif ($null -ne $item.type) {
                                Apply-TypedValueToCell -Cell $sCell -ValObj $item
                            } else {
                                $sCell.Value2 = $item.value
                            }
                            if ($item.format) { $sCell.NumberFormat = [string]$item.format }
                        } finally {
                            Release-ComObj $sCell
                        }
                    }
                }

                # Apply hidden rows
                if ($null -ne $c.hidden_rows) {
                    foreach ($hr in $c.hidden_rows) {
                        $hName = if ($hr.sheet) { [string]$hr.sheet } else { $targetSheetName }
                        $hWs = Get-OrCreateWorksheet -Workbook $wb -Name $hName
                        [void]$touchedSheets.Add($hWs)
                        foreach ($rNum in $hr.rows) {
                            $rObj = $hWs.Rows.Item([int]$rNum)
                            try {
                                $rObj.Hidden = $true
                            } finally {
                                Release-ComObj $rObj
                            }
                        }
                    }
                }

                # Apply defined names
                if ($null -ne $c.names) {
                    foreach ($nm in $c.names) {
                        $nf = Ensure-LeadingEq ([string]$nm.formula)
                        [void]$wb.Names.Add([string]$nm.name, $nf)
                    }
                }

                # Write target formula
                $tCell = $wsTarget.Range($targetCellAddr)
                $tRow = [int]$tCell.Row
                $tCol = [int]$tCell.Column
                $writeErr = $null
                try {
                    try { $tCell.EntireColumn.ColumnWidth = 28 } catch { }
                    if ($c.cse_range) {
                        $cseRng = $wsTarget.Range([string]$c.cse_range)
                        try { $cseRng.FormulaArray = $f } finally { Release-ComObj $cseRng }
                    } else {
                        Set-CellFormulaSafe -Cell $tCell -Formula $f -UseFormula2 $useF2
                    }
                } catch {
                    $writeErr = $_.Exception.Message
                } finally {
                    Release-ComObj $tCell
                }

                if ($null -ne $writeErr) {
                    $meta.write_error_count++
                    $caseSw.Stop()
                    $resultsById[$c.id] = [ordered]@{
                        id = $c.id
                        engine = $EngineName
                        engine_version = $meta.engine_version
                        formula = $f
                        function = $c.function
                        volatile = [bool]$c.volatile
                        status = 'write_error'
                        result = $null
                        display = $null
                        formula_written = $null
                        eval_coord = $targetCoord.coord
                        spill_shape = @(1, 1)
                        spill_truncated = $false
                        guard_clean = $true
                        circular = $false
                        elapsed_us = [int]($caseSw.Elapsed.TotalMilliseconds * 1000.0)
                        error_msg = $writeErr
                    }
                } else {
                    Invoke-AppRecalc -App $app -CalcMethod ([ref]$calcMethod) -TimeoutSec $TimeoutSeconds -WitnessSheet $wsScalar -WitnessTick ([ref]$witnessTick) -Meta $meta

                    $spillR = 1
                    $spillC = 1
                    $spillTruncated = $false
                    $guardClean = $true

                    if ($c.cse_range) {
                        $cseRng = $wsTarget.Range([string]$c.cse_range)
                        try {
                            $spillR = [int]$cseRng.Rows.Count
                            $spillC = [int]$cseRng.Columns.Count
                        } finally { Release-ComObj $cseRng }
                    } elseif ($meta.has_spill_supported) {
                        $aCell = Get-CellByRC -Sheet $wsTarget -Row $tRow -Col $tCol
                        try {
                            if ([bool]$aCell.HasSpill) {
                                $spRng = $aCell.SpillingToRange
                                try {
                                    $spillR = [int]$spRng.Rows.Count
                                    $spillC = [int]$spRng.Columns.Count
                                } finally { Release-ComObj $spRng }
                            }
                        } catch { } finally { Release-ComObj $aCell }
                    } elseif ($maxR -gt 1 -or $maxC -gt 1) {
                        $startA1 = "$(Convert-ColIndexToLetters $tCol)$tRow"
                        $endA1 = "$(Convert-ColIndexToLetters ($tCol + $maxC))$($tRow + $maxR)"
                        $pRng = $wsTarget.Range("${startA1}:${endA1}")
                        try {
                            $pv = $pRng.Value2
                            $pLbR = $pv.GetLowerBound(0)
                            $pLbC = $pv.GetLowerBound(1)
                            for ($rr = 0; $rr -le $maxR; $rr++) {
                                for ($cc = 0; $cc -le $maxC; $cc++) {
                                    $vv = $pv.GetValue($pLbR + $rr, $pLbC + $cc)
                                    if ($null -ne $vv -and -not ($vv -is [System.DBNull])) {
                                        if (($rr + 1) -gt $spillR) { $spillR = $rr + 1 }
                                        if (($cc + 1) -gt $spillC) { $spillC = $cc + 1 }
                                    }
                                }
                            }
                        } finally {
                            Release-ComObj $pRng
                        }
                    }

                    if ($spillR -gt $maxR -and $maxR -gt 1) { $spillTruncated = $true; $guardClean = $false; $spillR = $maxR }
                    if ($spillC -gt $maxC -and $maxC -gt 1) { $spillTruncated = $true; $guardClean = $false; $spillC = $maxC }

                    if ($spillR -eq 1 -and $spillC -eq 1) {
                        $aCell = Get-CellByRC -Sheet $wsTarget -Row $tRow -Col $tCol
                        try {
                            $dec = Convert-ComScalarValue -Raw $aCell.Value2 -Sheet $wsTarget -Row $tRow -Col $tCol
                            $resVal = $dec.val
                            $disp = $dec.display
                        } finally { Release-ComObj $aCell }
                    } else {
                        $startA1 = "$(Convert-ColIndexToLetters $tCol)$tRow"
                        $endA1 = "$(Convert-ColIndexToLetters ($tCol + $spillC - 1))$($tRow + $spillR - 1)"
                        $arrRng = $wsTarget.Range("${startA1}:${endA1}")
                        try {
                            $av = $arrRng.Value2
                            $aLbR = $av.GetLowerBound(0)
                            $aLbC = $av.GetLowerBound(1)
                            $rowsList = New-Object System.Collections.ArrayList
                            for ($rr = 0; $rr -lt $spillR; $rr++) {
                                $rowArr = New-Object System.Collections.ArrayList
                                for ($cc = 0; $cc -lt $spillC; $cc++) {
                                    $dec = Convert-ComScalarValue -Raw ($av.GetValue($aLbR + $rr, $aLbC + $cc)) -Sheet $wsTarget -Row ($tRow + $rr) -Col ($tCol + $cc)
                                    [void]$rowArr.Add($dec.val)
                                }
                                [void]$rowsList.Add($rowArr)
                            }
                            $resVal = [ordered]@{ type = 'array'; rows = $spillR; cols = $spillC; value = $rowsList }
                            $disp = $null
                        } finally {
                            Release-ComObj $arrRng
                        }
                    }

                    $caseSw.Stop()
                    $resultsById[$c.id] = [ordered]@{
                        id = $c.id
                        engine = $EngineName
                        engine_version = $meta.engine_version
                        formula = $f
                        function = $c.function
                        volatile = [bool]$c.volatile
                        status = 'ok'
                        result = $resVal
                        display = $disp
                        formula_written = $f
                        eval_coord = $targetCoord.coord
                        spill_shape = @($spillR, $spillC)
                        spill_truncated = $spillTruncated
                        guard_clean = $guardClean
                        circular = $false
                        elapsed_us = [int]($caseSw.Elapsed.TotalMilliseconds * 1000.0)
                        error_msg = $null
                    }
                }
            } finally {
                foreach ($sheetRef in $touchedSheets) { Release-ComObj $sheetRef }
                Release-ComObj $wsTarget
            }
        }

        # Write ordered JSONL output (UTF-8 without BOM)
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        $writer = New-Object System.IO.StreamWriter($jsonlPath, $false, $utf8NoBom)
        try {
            foreach ($c in $AllCases) {
                $rec = $resultsById[$c.id]
                if ($null -eq $rec) {
                    $rec = [ordered]@{
                        id = $c.id
                        engine = $EngineName
                        engine_version = $meta.engine_version
                        formula = Ensure-LeadingEq ([string]$c.formula)
                        function = $c.function
                        volatile = [bool]$c.volatile
                        status = 'eval_error'
                        result = $null
                        display = $null
                        formula_written = $null
                        spill_shape = @(1, 1)
                        spill_truncated = $false
                        guard_clean = $true
                        circular = $false
                        elapsed_us = 0
                        error_msg = 'Missing result record'
                    }
                }
                $writer.WriteLine([CellanOracleUtil]::ToJson($rec))
            }
        } finally {
            $writer.Dispose()
        }
    } catch {
        $meta.error = $_.Exception.Message
        throw
    } finally {
        FinalRelease-ComObj $wsScalar
        FinalRelease-ComObj $wsArray
        if ($null -ne $wb) {
            try { $wb.Close($false) } catch { }
            FinalRelease-ComObj $wb
        }
        FinalRelease-ComObj $workbooks
        Close-CellanOfficeSession $session
        $wsScalar = $null; $wsArray = $null; $wb = $null; $workbooks = $null; $app = $null
        [GC]::Collect()
        [GC]::WaitForPendingFinalizers()
        [GC]::Collect()
        [GC]::WaitForPendingFinalizers()

        if ($tempFixture -and (Test-Path -LiteralPath $tempFixture)) {
            for ($tryDel = 0; $tryDel -lt 8; $tryDel++) {
                try {
                    Remove-Item -LiteralPath $tempFixture -Force -ErrorAction Stop
                    break
                } catch {
                    Start-Sleep -Milliseconds 250
                }
            }
        }

        $swTotal.Stop()
        $meta.duration_ms = [int]$swTotal.ElapsedMilliseconds
        [System.IO.File]::WriteAllText($metaPath, [CellanOracleUtil]::ToJson($meta) + "`n", [System.Text.UTF8Encoding]::new($false))
    }

    return $meta
}

# ---------------------------------------------------------------------------
# Entry point (skipped when dot-sourced for unit testing helper functions)
# ---------------------------------------------------------------------------
if ($MyInvocation.InvocationName -ne '.') {
    if ([string]::IsNullOrWhiteSpace($Cases)) {
        throw 'Missing required parameter: -Cases'
    }
    if ([string]::IsNullOrWhiteSpace($OutDir)) {
        throw 'Missing required parameter: -OutDir'
    }
    $casesPath = (Resolve-Path -LiteralPath $Cases).Path
    $fixtureAbs = if ($Fixture) { (Resolve-Path -LiteralPath $Fixture).Path } else { '' }
    if (-not (Test-Path -LiteralPath $OutDir)) {
        New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    }
    $outAbs = (Resolve-Path -LiteralPath $OutDir).Path

    $inputHashes = [ordered]@{
        cases = if ($casesPath) { Get-CellanOfficeInputHash $casesPath } else { $null }
        fixture = if ($fixtureAbs) { Get-CellanOfficeInputHash $fixtureAbs } else { $null }
    }
    $allCases = New-Object System.Collections.ArrayList
    $reader = New-Object System.IO.StreamReader($casesPath, [System.Text.Encoding]::UTF8)
    try {
        while ($null -ne ($line = $reader.ReadLine())) {
            $trimmed = $line.Trim()
            if ($trimmed.Length -eq 0) { continue }
            [void]$allCases.Add(($trimmed | ConvertFrom-Json))
        }
    } finally {
        $reader.Dispose()
    }

    $enginesToRun = if ($Engine -eq 'both') { @('excel', 'wps') } else { @($Engine) }
    $summary = @()
    foreach ($eng in $enginesToRun) {
        Write-Output "[oracle_com] Running $eng on $($allCases.Count) cases..."
        $m = Invoke-EngineRun -EngineName $eng -AllCases $allCases -FixturePath $fixtureAbs -OutDirectory $outAbs
        Write-Output ("[oracle_com] ${eng}: available=$($m.available) version=$($m.engine_version) formula2=$($m.formula2_supported) spill=$($m.has_spill_supported) private=$($m.new_private_instance) duration_ms=$($m.duration_ms) write_errors=$($m.write_error_count) spill_retries=$($m.spill_retry_count)")
        $summary += $m
    }
}
