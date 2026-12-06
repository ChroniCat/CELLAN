<#
.SYNOPSIS
  Live Excel & WPS COM verification for flagged diff cells in real acceptance workbooks.

.DESCRIPTION
  Copies a read-only source workbook (.xlsx or .xls) to a temporary location, opens it in
  a private Excel and/or WPS COM instance (ForceFullCalculation = $false to avoid Excel 2021
  xlPending lockups, links disabled, macros disabled), forces recalculation, and reads the
  exact Value2 (+ rich-error Text cross-check) of every requested (sheet, cell) target.

  NEVER modifies the source workbook and NEVER kills pre-existing EXCEL.EXE / et.exe processes.
#>
[CmdletBinding()]
param(
    [ValidateSet('excel', 'wps', 'both')]
    [string]$Engine = 'both',

    [Parameter(Mandatory = $true)]
    [string]$Workbook,

    [Parameter(Mandatory = $true)]
    [string]$Targets,

    [Parameter(Mandatory = $true)]
    [string]$OutDir,

    [ValidateRange(10, 3600)]
    [int]$TimeoutSeconds = 180
)

$ErrorActionPreference = 'Stop'

if (-not ('CellanCorpusUtil' -as [type])) {
    Add-Type -ReferencedAssemblies ([System.Management.Automation.PSObject].Assembly.Location) -TypeDefinition @'
using System;
using System.Collections;
using System.Globalization;
using System.Management.Automation;
using System.Runtime.InteropServices;
using System.Text;

public static class CellanCorpusUtil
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
                    if (c < 0x20) { sb.Append("\\u"); sb.Append(((int)c).ToString("x4", CultureInfo.InvariantCulture)); }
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
    -2146826288 = '#NULL!'; -2146826281 = '#DIV/0!'; -2146826273 = '#VALUE!'; -2146826265 = '#REF!'
    -2146826259 = '#NAME?'; -2146826252 = '#NUM!'; -2146826246 = '#N/A'; -2146826245 = '#GETTING_DATA'
    -2146826243 = '#SPILL!'; -2146826242 = '#CONNECT!'; -2146826241 = '#BLOCKED!'; -2146826240 = '#UNKNOWN!'
    -2146826239 = '#FIELD!'; -2146826238 = '#CALC!'; -2146826237 = '#BUSY!'; -2146826236 = '#TIMEOUT!'
}
$script:LocalizedErrorMap = @{
    '#溢出!' = '#SPILL!'; '#计算!' = '#CALC!'; '#字段!' = '#FIELD!'; '#阻止!' = '#BLOCKED!'
    '#连接!' = '#CONNECT!'; '#未知!' = '#UNKNOWN!'; '#繁忙!' = '#BUSY!'; '#超时!' = '#TIMEOUT!'
}
$script:KnownErrorTexts = @(
    '#NULL!', '#DIV/0!', '#VALUE!', '#REF!', '#NAME?', '#NUM!', '#N/A',
    '#GETTING_DATA', '#SPILL!', '#CALC!', '#FIELD!', '#BLOCKED!', '#CONNECT!', '#UNKNOWN!', '#BUSY!', '#TIMEOUT!'
)

function Release-ComObj { param([object]$Obj); if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) { try { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($Obj) } catch { } } }
function FinalRelease-ComObj { param([object]$Obj); if ($null -ne $Obj -and [System.Runtime.InteropServices.Marshal]::IsComObject($Obj)) { try { [void][System.Runtime.InteropServices.Marshal]::FinalReleaseComObject($Obj) } catch { } } }

function Decode-CellValue {
    param([object]$Cell)
    $raw = $Cell.Value2
    if ($null -eq $raw -or $raw -is [System.DBNull]) { return [ordered]@{ type = 'blank'; value = $null } }
    if ($raw -is [bool]) { return [ordered]@{ type = 'boolean'; value = [bool]$raw } }
    if ($raw -is [string]) { return [ordered]@{ type = 'string'; value = [string]$raw } }
    $code = $null
    if ($raw -is [System.Runtime.InteropServices.ErrorWrapper]) { $code = [int]$raw.ErrorCode }
    elseif (($raw -is [int] -or $raw -is [int32]) -and ([int]$raw -le -2146826200 -and [int]$raw -ge -2146826300)) { $code = [int]$raw }
    if ($null -ne $code) {
        $mapped = if ($script:CvErrMap.ContainsKey($code)) { $script:CvErrMap[$code] } else { $null }
        if ($null -eq $mapped -or $code -eq -2146826273) {
            try {
                $t = $Cell.Text
                if ($t -is [string]) {
                    $tr = $t.Trim()
                    if ($script:LocalizedErrorMap.ContainsKey($tr)) { $mapped = $script:LocalizedErrorMap[$tr] }
                    elseif ($script:KnownErrorTexts -contains $tr.ToUpperInvariant()) { $mapped = $tr.ToUpperInvariant() }
                }
            } catch { }
        }
        if ($null -eq $mapped) { $mapped = '#VALUE!' }
        return [ordered]@{ type = 'error'; value = $mapped }
    }
    $d = [double]$raw
    if ([double]::IsNaN($d)) { return [ordered]@{ type = 'nonfinite'; value = 'NaN' } }
    if ([double]::IsInfinity($d)) { return [ordered]@{ type = 'nonfinite'; value = $(if ($d -gt 0) { 'Inf' } else { '-Inf' }) } }
    if ($d -eq 0.0) { $d = [double]0.0 }
    return [ordered]@{ type = 'number'; value = $d }
}

function Run-CorpusVerifyEngine {
    param([string]$EngineName, [string]$WorkbookPath, [array]$TargetList, [string]$OutDirectory)
    $jsonlPath = Join-Path $OutDirectory ("corpus_${EngineName}.jsonl")
    $metaPath  = Join-Path $OutDirectory ("corpus_${EngineName}.meta.json")
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $meta = [ordered]@{
        engine = $EngineName; available = $false; engine_version = $null; workbook = [System.IO.Path]::GetFileName($WorkbookPath)
        target_count = $TargetList.Count; pid = $null; new_private_instance = $false; duration_ms = 0; error = $null
    }

    $progIds = if ($EngineName -eq 'excel') { @('Excel.Application') } else { @('KET.Application', 'ket.Application', 'ET.Application') }
    $procNames = if ($EngineName -eq 'excel') { @('EXCEL') } else { @('et', 'wps') }
    $beforePids = New-Object 'System.Collections.Generic.HashSet[int]'
    foreach ($pn in $procNames) { Get-Process -Name $pn -ErrorAction SilentlyContinue | ForEach-Object { [void]$beforePids.Add($_.Id) } }

    $app = $null; $workbooks = $null; $wb = $null; $owned = $false; $ownedPid = 0; $tmpCopy = $null
    try {
        foreach ($pidName in $progIds) {
            try { $app = New-Object -ComObject $pidName; break } catch { }
        }
        if ($null -eq $app) {
            $meta.error = 'COM unavailable'
            [System.IO.File]::WriteAllText($jsonlPath, '', [System.Text.UTF8Encoding]::new($false))
            [System.IO.File]::WriteAllText($metaPath, [CellanCorpusUtil]::ToJson($meta) + "`n", [System.Text.UTF8Encoding]::new($false))
            return $meta
        }
        try { $hwnd = [long]$app.Hwnd; if ($hwnd -ne 0) { $ownedPid = [CellanCorpusUtil]::GetPidFromHwnd($hwnd); $meta.pid = $ownedPid } } catch { }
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

        $ext = [System.IO.Path]::GetExtension($WorkbookPath)
        $tmpCopy = Join-Path $OutDirectory ("_tmp_corpus_${EngineName}_$([Guid]::NewGuid().ToString('N').Substring(0,8))${ext}")
        Copy-Item -LiteralPath $WorkbookPath -Destination $tmpCopy -Force
        # Remove Mark-of-the-Web (Zone.Identifier) on temporary copy ONLY so Excel Protected View does not block COM Open
        try { Unblock-File -LiteralPath $tmpCopy -ErrorAction SilentlyContinue } catch { }

        $workbooks = $app.Workbooks
        $wb = $workbooks.Open($tmpCopy, 0, $true)  # UpdateLinks=0, ReadOnly=$true
        try { $wb.ForceFullCalculation = $false } catch { }
        try { $app.Calculation = -4105 } catch { }

        # Trigger full rebuild with sticky xlPending protection
        try { $app.CalculateFullRebuild() } catch { try { $app.CalculateFull() } catch { try { $app.Calculate() } catch { } } }
        $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
        $pendingSince = $null
        try {
            while ([int]$app.CalculationState -ne 0) {
                $st = [int]$app.CalculationState
                if ([DateTime]::UtcNow -gt $deadline) { break }
                if ($st -eq 2) {
                    if ($null -eq $pendingSince) { $pendingSince = [DateTime]::UtcNow }
                    elseif (([DateTime]::UtcNow - $pendingSince).TotalMilliseconds -ge 500) { break }
                } else { $pendingSince = $null }
                Start-Sleep -Milliseconds 80
            }
        } catch { }

        # Group targets by sheet to minimize sheet lookups
        $bySheet = @{}
        foreach ($t in $TargetList) {
            $sn = [string]$t.sheet
            if (-not $bySheet.ContainsKey($sn)) { $bySheet[$sn] = New-Object System.Collections.ArrayList }
            [void]$bySheet[$sn].Add($t)
        }

        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        $writer = New-Object System.IO.StreamWriter($jsonlPath, $false, $utf8NoBom)
        try {
            foreach ($sn in $bySheet.Keys) {
                $ws = $null
                try {
                    $ws = $wb.Worksheets.Item($sn)
                    foreach ($t in $bySheet[$sn]) {
                        $cellObj = $null
                        try {
                            $cellObj = $ws.Range([string]$t.cell)
                            $val = Decode-CellValue -Cell $cellObj
                            $rec = [ordered]@{
                                id = $t.id; engine = $EngineName; engine_version = $meta.engine_version
                                sheet = $sn; cell = [string]$t.cell; formula = $t.formula
                                function = $t.function; volatile = [bool]$t.volatile
                                status = 'ok'; result = $val; error_msg = $null
                            }
                            $writer.WriteLine([CellanCorpusUtil]::ToJson($rec))
                        } catch {
                            $rec = [ordered]@{
                                id = $t.id; engine = $EngineName; engine_version = $meta.engine_version
                                sheet = $sn; cell = [string]$t.cell; formula = $t.formula
                                function = $t.function; volatile = [bool]$t.volatile
                                status = 'eval_error'; result = $null; error_msg = $_.Exception.Message
                            }
                            $writer.WriteLine([CellanCorpusUtil]::ToJson($rec))
                        } finally { Release-ComObj $cellObj }
                    }
                } finally { Release-ComObj $ws }
            }
        } finally { $writer.Dispose() }
    } catch {
        $meta.error = $_.Exception.Message
    } finally {
        if ($null -ne $wb) { try { $wb.Close($false) } catch { }; FinalRelease-ComObj $wb }
        FinalRelease-ComObj $workbooks
        if ($null -ne $app) { if ($owned) { try { $app.Quit() } catch { } }; FinalRelease-ComObj $app }
        $wb = $null; $workbooks = $null; $app = $null
        [GC]::Collect(); [GC]::WaitForPendingFinalizers(); [GC]::Collect(); [GC]::WaitForPendingFinalizers()
        if ($owned -and $ownedPid -gt 0) {
            Start-Sleep -Milliseconds 250
            $proc = Get-Process -Id $ownedPid -ErrorAction SilentlyContinue
            if ($null -ne $proc) {
                try { [void]$proc.WaitForExit(1500) } catch { }
                $proc = Get-Process -Id $ownedPid -ErrorAction SilentlyContinue
                if ($null -ne $proc) {
                    try { Stop-Process -Id $ownedPid -Force -ErrorAction SilentlyContinue } catch { }
                    try { [void]$proc.WaitForExit(3000) } catch { }
                }
            }
        }
        if ($tmpCopy -and (Test-Path -LiteralPath $tmpCopy)) {
            for ($tryDel = 0; $tryDel -lt 8; $tryDel++) {
                try {
                    Remove-Item -LiteralPath $tmpCopy -Force -ErrorAction Stop
                    break
                } catch {
                    Start-Sleep -Milliseconds 250
                }
            }
        }
        $sw.Stop()
        $meta.duration_ms = [int]$sw.ElapsedMilliseconds
        [System.IO.File]::WriteAllText($metaPath, [CellanCorpusUtil]::ToJson($meta) + "`n", [System.Text.UTF8Encoding]::new($false))
    }
    return $meta
}

$wbAbs = (Resolve-Path -LiteralPath $Workbook).Path
$tAbs  = (Resolve-Path -LiteralPath $Targets).Path
if (-not (Test-Path -LiteralPath $OutDir)) { New-Item -ItemType Directory -Path $OutDir -Force | Out-Null }
$outAbs = (Resolve-Path -LiteralPath $OutDir).Path

$targetList = New-Object System.Collections.ArrayList
Get-Content -LiteralPath $tAbs -Encoding UTF8 | ForEach-Object {
    $l = $_.Trim()
    if ($l.Length -gt 0) { [void]$targetList.Add(($l | ConvertFrom-Json)) }
}

$engines = if ($Engine -eq 'both') { @('excel', 'wps') } else { @($Engine) }
foreach ($eng in $engines) {
    $m = Run-CorpusVerifyEngine -EngineName $eng -WorkbookPath $wbAbs -TargetList $targetList -OutDirectory $outAbs
    Write-Output "[verify_corpus_com] ${eng} on $($m.workbook): avail=$($m.available) targets=$($m.target_count) ms=$($m.duration_ms) err=$($m.error)"
}
