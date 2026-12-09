param(
    [Parameter(Mandatory = $true)][string]$WorkbookPath,
    [ValidateSet('KET.Application', 'Excel.Application')][string]$Provider = 'KET.Application',
    [ValidateSet('Snapshot', 'ReeditResave')][string]$Mode = 'Snapshot',
    [switch]$ForceRecalc,
    [switch]$RefreshPivots,
    [string]$ProbeCellsJson = "",
    [string]$ExternalEditSheet = "",
    [string]$ExternalEditCell = "",
    [string]$ExternalEditValue = "",
    [string]$ExternalEditsJson = "",
    [string]$Password = "",
    [int]$SaveFormat = 56,
    [string]$OutPath = "",
    [string]$OpenPhasePath = "",
    [string]$JsonOut = ""
)

$ErrorActionPreference = 'Stop'
try { [Console]::OutputEncoding = New-Object Text.UTF8Encoding($false) } catch {}
$WorkbookPath = (Resolve-Path -LiteralPath $WorkbookPath).Path

Add-Type -TypeDefinition @"
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;

public static class VerifyOfficeJob
{
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObject(IntPtr attributes, string name);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern bool SetInformationJobObject(IntPtr job, int infoClass,
        ref ExtendedLimits limits, int size);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern bool CloseHandle(IntPtr handle);

    [StructLayout(LayoutKind.Sequential)]
    struct BasicLimits
    {
        public long processTime, jobTime;
        public uint flags;
        public UIntPtr minimumWorkingSet, maximumWorkingSet;
        public uint activeProcessLimit;
        public UIntPtr affinity;
        public uint priorityClass, schedulingClass;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct IoCounters
    {
        public ulong readOps, writeOps, otherOps;
        public ulong readBytes, writeBytes, otherBytes;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct ExtendedLimits
    {
        public BasicLimits basic;
        public IoCounters io;
        public UIntPtr processMemory, jobMemory, peakProcessMemory, peakJobMemory;
    }

    public static int Pid(long window)
    {
        uint id;
        GetWindowThreadProcessId(new IntPtr(window), out id);
        return (int)id;
    }

    public static IntPtr Bind(Process process)
    {
        var job = CreateJobObject(IntPtr.Zero, null);
        var limits = new ExtendedLimits();
        limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if (job == IntPtr.Zero)
            throw new InvalidOperationException("JobObject unavailable");
        if (!SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(typeof(ExtendedLimits))) ||
            !AssignProcessToJobObject(job, process.Handle))
        {
            CloseHandle(job);
            throw new InvalidOperationException("AssignProcessToJobObject failed");
        }
        return job;
    }

    public static void Close(IntPtr job)
    {
        if (job != IntPtr.Zero) CloseHandle(job);
    }
}
"@

function Get-FileSha256([string]$p) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return ([BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($p))) -replace '-', '').ToLowerInvariant() }
    finally { $sha.Dispose() }
}

function Set-ComVal($cell, $val) {
    $s = [string]$val
    if ($s.StartsWith('=')) {
        [void][System.__ComObject].InvokeMember(
            'Formula',
            [Reflection.BindingFlags]::SetProperty,
            $null,
            $cell,
            @($s)
        )
        return
    }
    $v = $val
    $num = 0.0
    if ($val -is [string] -and [double]::TryParse($val, [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture, [ref]$num)) {
        $v = [double]$num
    }
    [void][System.__ComObject].InvokeMember(
        'Value2',
        [Reflection.BindingFlags]::SetProperty,
        $null,
        $cell,
        @($v)
    )
}

function Format-ComValue($v) {
    if ($null -eq $v) { return "" }
    if ($v -is [Array]) {
        $parts = @()
        foreach ($item in $v) { $parts += [string]$item }
        return ($parts -join ",")
    }
    return [string]$v
}

$mutex = [Threading.Mutex]::new($false, 'Local\CELLAN.VerifyHost.' + $Provider)
$acquired = $false
try { $acquired = $mutex.WaitOne([TimeSpan]::FromSeconds(90)) } catch [Threading.AbandonedMutexException] { $acquired = $true }
if (-not $acquired) { throw "Timed out acquiring host verification mutex for $Provider" }

$beforeHash = Get-FileSha256 $WorkbookPath
$prior = @(Get-Process -ErrorAction SilentlyContinue | ForEach-Object Id)
$started = [DateTime]::UtcNow
$app = $null
$wb = $null
$job = [IntPtr]::Zero
$ownsProcess = $false

try {
    $app = New-Object -ComObject $Provider
    $pidVal = [VerifyOfficeJob]::Pid([long]$app.Hwnd)
    if ($pidVal -le 0 -or $prior -contains $pidVal) {
        throw "Refusing to attach to pre-existing $Provider process (PID=$pidVal)"
    }
    $proc = Get-Process -Id $pidVal
    if ($proc.StartTime.ToUniversalTime() -lt $started.AddSeconds(-3)) {
        throw "$Provider process timestamp mismatch (PID=$pidVal)"
    }
    $job = [VerifyOfficeJob]::Bind($proc)
    $ownsProcess = $true
    $app.Visible = $false
    $app.DisplayAlerts = $false
    try { $app.AutomationSecurity = 3 } catch {}
    try { $app.EnableEvents = $false } catch {}
    try { $app.AskToUpdateLinks = $false } catch {}

    $openReadOnly = ($Mode -eq 'Snapshot')
    $excelCorruptLoad = $null
    if ($Provider -eq 'Excel.Application') {
        # Workbooks.Open argument 15 is CorruptLoad. xlNormalLoad (0) disables
        # recovery via the object model. Some Excel builds expose no RepairMode.
        # Windows PowerShell's late-bound 15-argument call does not reliably
        # marshal Missing.Value. Format and Origin apply only to text files.
        $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, 5, $Password,
            '', $true, 2, '', $false, $false, 0, $false, $false, 0)
        $excelCorruptLoad = 0
    } elseif ([string]::IsNullOrEmpty($Password)) {
        $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly)
    } else {
        # A per-run sidecar lets the parent distinguish a password prompt
        # from time spent awaiting the mutex or starting the COM process.
        if ($OpenPhasePath) { [IO.File]::WriteAllText($OpenPhasePath, 'opening') }
        $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly, [Type]::Missing, $Password)
        if ($OpenPhasePath) { [IO.File]::WriteAllText($OpenPhasePath, 'opened') }
    }

    $repairMode = $null
    $repairModeKnown = $false
    try {
        $modeValue = $wb.RepairMode
        if ($null -ne $modeValue) {
            $repairMode = [bool]$modeValue
            $repairModeKnown = $true
        }
    } catch {}
    $fileFormat = 0
    try { $fileFormat = [int]$wb.FileFormat } catch {}
    $hasVBProject = $false
    try { $hasVBProject = [bool]$wb.HasVBProject } catch {}

    if ($Mode -eq 'ReeditResave') {
        if ([string]::IsNullOrWhiteSpace($OutPath)) { throw "-OutPath is required in ReeditResave mode" }
        if (-not [string]::IsNullOrWhiteSpace($ExternalEditSheet) -and -not [string]::IsNullOrWhiteSpace($ExternalEditCell)) {
            $es = $wb.Worksheets.Item($ExternalEditSheet)
            Set-ComVal $es.Range($ExternalEditCell) $ExternalEditValue
        }
        if (-not [string]::IsNullOrWhiteSpace($ExternalEditsJson)) {
            $edits = @($ExternalEditsJson | ConvertFrom-Json)
            foreach ($ed in $edits) {
                $es = $wb.Worksheets.Item([string]$ed.sheet)
                Set-ComVal $es.Range([string]$ed.cell) $ed.value
            }
        }
        $ForceRecalc = $true
        $RefreshPivots = $true
    }

    if ($ForceRecalc) {
        try { $app.CalculateFull() } catch {}
    }

    $probeMap = @{}
    if (-not [string]::IsNullOrWhiteSpace($ProbeCellsJson)) {
        $parsed = $ProbeCellsJson | ConvertFrom-Json
        foreach ($prop in $parsed.PSObject.Properties) {
            $probeMap[$prop.Name] = @($prop.Value)
        }
    }

    $namesList = @()
    try {
        foreach ($nm in $wb.Names) {
            $namesList += [ordered]@{
                name = [string]$nm.Name
                refersTo = [string]$nm.RefersTo
                visible = [bool]$nm.Visible
            }
        }
    } catch {}

    $sheetsOut = @()
    foreach ($sh in $wb.Worksheets) {
        $shName = [string]$sh.Name
        $vis = [int]$sh.Visible
        $prot = $false
        try { $prot = [bool]$sh.ProtectContents } catch {}

        $freezePanes = $false; $splitRow = 0; $splitCol = 0
        if ($vis -eq -1) {
            try {
                $sh.Activate()
                $win = $app.ActiveWindow
                $freezePanes = [bool]$win.FreezePanes
                $splitRow = [int]$win.SplitRow
                $splitCol = [int]$win.SplitColumn
            } catch {}
        }

        $usedAddr = ""
        $hiddenRows = 0
        $mergedAreas = @()
        try {
            $ur = $sh.UsedRange
            $usedAddr = [string]$ur.Address($false, $false)
            $rStart = [int]$ur.Row
            $rEnd = $rStart + [int]$ur.Rows.Count - 1
            for ($rr = $rStart; $rr -le $rEnd; $rr++) {
                try { if ([bool]$sh.Rows.Item($rr).Hidden) { $hiddenRows++ } } catch {}
            }
            $hasAnyMerge = $false
            try {
                $mc = $ur.MergeCells
                if ($null -eq $mc -or $mc -is [System.DBNull] -or $mc -eq $true) { $hasAnyMerge = $true }
            } catch {}
            if ($hasAnyMerge) {
                $seenMerges = New-Object 'System.Collections.Generic.HashSet[string]'
                $cStart = [int]$ur.Column
                $cEnd = $cStart + [int]$ur.Columns.Count - 1
                $maxCells = 5000
                $visited = 0
                for ($rr = $rStart; $rr -le $rEnd -and $visited -lt $maxCells; $rr++) {
                    for ($cc = $cStart; $cc -le $cEnd -and $visited -lt $maxCells; $cc++) {
                        $visited++
                        try {
                            $cellObj = $sh.Cells.Item($rr, $cc)
                            if ([bool]$cellObj.MergeCells) {
                                $ma = [string]$cellObj.MergeArea.Address($false, $false)
                                if ($seenMerges.Add($ma)) { $mergedAreas += $ma }
                            }
                        } catch {}
                    }
                }
            }
        } catch {}

        $afMode = $false; $fltMode = $false; $afRange = ""; $afFilters = @()
        try { $afMode = [bool]$sh.AutoFilterMode } catch {}
        try { $fltMode = [bool]$sh.FilterMode } catch {}
        if ($afMode) {
            try {
                $af = $sh.AutoFilter
                if ($null -ne $af) {
                    try { $afRange = [string]$af.Range.Address($false, $false) } catch {}
                    try {
                        $fi = 0
                        foreach ($f in $af.Filters) {
                            $fi++
                            $isOn = $false
                            try { $isOn = [bool]$f.On } catch {}
                            $c1 = ""; $op = 0; $c2 = ""
                            if ($isOn) {
                                try { $c1 = Format-ComValue $f.Criteria1 } catch {}
                                try { $op = [int]$f.Operator } catch {}
                                try { $c2 = Format-ComValue $f.Criteria2 } catch {}
                            }
                            $afFilters += [ordered]@{
                                index = $fi
                                on = $isOn
                                criteria1 = $c1
                                operator = $op
                                criteria2 = $c2
                            }
                        }
                    } catch {}
                }
            } catch {}
        }

        $comments = @()
        try {
            foreach ($cm in $sh.Comments) {
                $sTL = ""; $sBR = ""
                try { $sTL = [string]$cm.Shape.TopLeftCell.Address($false, $false) } catch {}
                try { $sBR = [string]$cm.Shape.BottomRightCell.Address($false, $false) } catch {}
                $comments += [ordered]@{
                    addr = [string]$cm.Parent.Address($false, $false)
                    author = [string]$cm.Author
                    text = ([string]$cm.Text()).Replace("`r`n", "`n").Replace("`r", "`n")
                    shapeTopLeft = $sTL
                    shapeBottomRight = $sBR
                }
            }
        } catch {}

        $links = @()
        try {
            foreach ($hl in $sh.Hyperlinks) {
                $links += [ordered]@{
                    addr = [string]$hl.Range.Address($false, $false)
                    address = [string]$hl.Address
                    subAddress = [string]$hl.SubAddress
                    text = [string]$hl.TextToDisplay
                }
            }
        } catch {}

        $charts = @()
        try {
            foreach ($co in $sh.ChartObjects()) {
                $title = ""
                try { if ($co.Chart.HasTitle) { $title = [string]$co.Chart.ChartTitle.Text } } catch {}
                $sc = 0
                try { $sc = [int]$co.Chart.SeriesCollection().Count } catch {}
                $cTL = ""; $cBR = ""
                try { $cTL = [string]$co.TopLeftCell.Address($false, $false) } catch {}
                try { $cBR = [string]$co.BottomRightCell.Address($false, $false) } catch {}
                $sFormulas = @()
                try {
                    foreach ($sr in $co.Chart.SeriesCollection()) {
                        try { $sFormulas += [string]$sr.Formula } catch {}
                    }
                } catch {}
                $charts += [ordered]@{
                    name = [string]$co.Name
                    title = $title
                    seriesCount = $sc
                    topLeft = $cTL
                    bottomRight = $cBR
                    seriesFormulas = @($sFormulas)
                }
            }
        } catch {}

        $shapes = @()
        try {
            foreach ($sp in $sh.Shapes) {
                $stxt = ""
                try { $stxt = [string]$sp.TextFrame.Characters().Text } catch {}
                $sTL = ""; $sBR = ""
                try { $sTL = [string]$sp.TopLeftCell.Address($false, $false) } catch {}
                try { $sBR = [string]$sp.BottomRightCell.Address($false, $false) } catch {}
                $shapes += [ordered]@{
                    name = [string]$sp.Name
                    type = [int]$sp.Type
                    text = $stxt
                    topLeft = $sTL
                    bottomRight = $sBR
                }
            }
        } catch {}

        $pivots = @()
        try {
            foreach ($pt in $sh.PivotTables()) {
                $beforeVal = $null
                $afterVal = $null
                $refreshed = $false
                try { $beforeVal = $pt.DataBodyRange.Value2 } catch {}
                $srcData = ""
                try { $srcData = [string]$pt.PivotCache().SourceData } catch {}
                if ([string]::IsNullOrEmpty($srcData)) {
                    try { $srcData = [string]$pt.SourceData } catch {}
                }
                if ([string]::IsNullOrEmpty($srcData)) {
                    try { $srcData = [string]$wb.PivotCaches().Item([int]$pt.CacheIndex).SourceData } catch {}
                }
                if ($RefreshPivots) {
                    try {
                        [void]$pt.RefreshTable()
                        $refreshed = $true
                        $afterVal = $pt.DataBodyRange.Value2
                    } catch {
                        $afterVal = "REFRESH_ERR: $_"
                    }
                }
                $rngAddr = ""
                try { $rngAddr = [string]$pt.TableRange2.Address($false, $false) } catch {}
                $pivots += [ordered]@{
                    name = [string]$pt.Name
                    tableRange = $rngAddr
                    sourceData = $srcData
                    refreshed = $refreshed
                    dataBefore = if ($null -ne $beforeVal) { @($beforeVal) } else { @() }
                    dataAfter = if ($null -ne $afterVal) { @($afterVal) } else { @() }
                }
            }
        } catch {}

        $tables = @()
        try {
            foreach ($lo in $sh.ListObjects) {
                $showTotals = $false; $totalsRange = ""; $tblStyle = ""
                try { $showTotals = [bool]$lo.ShowTotals } catch {}
                try { if ($null -ne $lo.TotalsRowRange) { $totalsRange = [string]$lo.TotalsRowRange.Address($false, $false) } } catch {}
                try { $tblStyle = [string]$lo.TableStyle.Name } catch {}
                $tables += [ordered]@{
                    name = [string]$lo.Name
                    range = [string]$lo.Range.Address($false, $false)
                    showTotals = $showTotals
                    totalsRowRange = $totalsRange
                    tableStyle = $tblStyle
                }
            }
        } catch {}

        $cfCount = 0
        $cfRules = @()
        $cfColl = $null
        try {
            $cfColl = $sh.Cells.FormatConditions
            $cfCount = [int]$cfColl.Count
        } catch {}
        if ($cfCount -eq 0) {
            try {
                $cfColl = $sh.UsedRange.FormatConditions
                $cfCount = [int]$cfColl.Count
            } catch {}
        }
        if ($cfCount -gt 0 -and $null -ne $cfColl) {
            try {
                for ($ci = 1; $ci -le $cfCount; $ci++) {
                    $fc = $cfColl.Item($ci)
                    $fType = 0; $fOp = 0; $f1 = ""; $f2 = ""; $applies = ""
                    try { $fType = [int]$fc.Type } catch {}
                    try { $fOp = [int]$fc.Operator } catch {}
                    try { $f1 = [string]$fc.Formula1 } catch {}
                    try { $f2 = [string]$fc.Formula2 } catch {}
                    try { $applies = [string]$fc.AppliesTo.Address($false, $false) } catch {}
                    $cfRules += [ordered]@{
                        type = $fType
                        operator = $fOp
                        formula1 = $f1
                        formula2 = $f2
                        appliesTo = $applies
                    }
                }
            } catch {}
        }

        $pageInfo = [ordered]@{
            orientation = 0
            printArea = ""
            printTitleRows = ""
            printTitleCols = ""
            centerHeader = ""
            rightFooter = ""
            hPageBreaks = 0
            hPageBreakRows = @()
            vPageBreakCols = @()
        }
        try {
            $ps = $sh.PageSetup
            try { $pageInfo.orientation = [int]$ps.Orientation } catch {}
            try { $pageInfo.printArea = [string]$ps.PrintArea } catch {}
            try { $pageInfo.printTitleRows = [string]$ps.PrintTitleRows } catch {}
            try { $pageInfo.printTitleCols = [string]$ps.PrintTitleColumns } catch {}
            try { $pageInfo.centerHeader = [string]$ps.CenterHeader } catch {}
            try { $pageInfo.rightFooter = [string]$ps.RightFooter } catch {}
            try {
                $pageInfo.hPageBreaks = [int]$sh.HPageBreaks.Count
                $hRows = @()
                for ($bi = 1; $bi -le $pageInfo.hPageBreaks; $bi++) {
                    try { $hRows += [int]$sh.HPageBreaks.Item($bi).Location.Row } catch {}
                }
                $pageInfo.hPageBreakRows = @($hRows)
            } catch {}
            try {
                $vCnt = [int]$sh.VPageBreaks.Count
                $vCols = @()
                for ($bi = 1; $bi -le $vCnt; $bi++) {
                    try { $vCols += [int]$sh.VPageBreaks.Item($bi).Location.Column } catch {}
                }
                $pageInfo.vPageBreakCols = @($vCols)
            } catch {}
        } catch {}

        $probes = [ordered]@{}
        if ($probeMap.ContainsKey($shName)) {
            foreach ($addr in $probeMap[$shName]) {
                try {
                    $rg = $sh.Range([string]$addr)
                    $dvType = $null; $dvF1 = $null; $dvF2 = $null; $dvOp = $null
                    try { $dvType = [int]$rg.Validation.Type } catch {}
                    try { if ($null -ne $dvType) { $dvF1 = [string]$rg.Validation.Formula1 } } catch {}
                    try { if ($null -ne $dvType) { $dvF2 = [string]$rg.Validation.Formula2 } } catch {}
                    try { if ($null -ne $dvType) { $dvOp = [int]$rg.Validation.Operator } } catch {}
                    $dispText = ""
                    try { $dispText = [string]$rg.Text } catch {}
                    $fontBold = $null; $fontUnderline = $null; $fontUnderlineActive = $null
                    try {
                        $fb = $rg.Font.Bold
                        if ($null -ne $fb -and -not ($fb -is [System.DBNull])) {
                            $fontBold = [bool]$fb
                        }
                    } catch {}
                    try {
                        $fu = $rg.Font.Underline
                        if ($null -ne $fu -and -not ($fu -is [System.DBNull])) {
                            $u = [int]$fu
                            $fontUnderline = $u
                            $fontUnderlineActive = ($u -ne -4142 -and $u -ne 0)
                        }
                    } catch {}
                    $probes[[string]$addr] = [ordered]@{
                        value = $rg.Value2
                        text = $dispText
                        formula = [string]$rg.Formula
                        numberFormat = [string]$rg.NumberFormat
                        locked = [bool]$rg.Locked
                        fontBold = $fontBold
                        fontUnderline = $fontUnderline
                        fontUnderlineActive = $fontUnderlineActive
                        dvType = $dvType
                        dvFormula1 = $dvF1
                        dvFormula2 = $dvF2
                        dvOperator = $dvOp
                    }
                } catch {
                    $probes[[string]$addr] = [ordered]@{ error = [string]$_ }
                }
            }
        }

        $sheetsOut += [ordered]@{
            name = $shName
            visible = $vis
            protectContents = $prot
            usedRange = $usedAddr
            hiddenRows = $hiddenRows
            mergedAreas = @($mergedAreas)
            freezePanes = $freezePanes
            splitRow = $splitRow
            splitColumn = $splitCol
            autoFilterMode = $afMode
            filterMode = $fltMode
            autoFilterRange = $afRange
            autoFilterFilters = @($afFilters)
            commentsCount = $comments.Count
            comments = @($comments)
            hyperlinksCount = $links.Count
            hyperlinks = @($links)
            chartsCount = $charts.Count
            charts = @($charts)
            shapesCount = $shapes.Count
            shapes = @($shapes)
            pivotTablesCount = $pivots.Count
            pivots = @($pivots)
            listObjectsCount = $tables.Count
            listObjects = @($tables)
            cfCount = $cfCount
            cfRules = @($cfRules)
            pageSetup = $pageInfo
            probes = $probes
        }
    }

    if ($Mode -eq 'ReeditResave') {
        $OutPath = [IO.Path]::GetFullPath($OutPath)
        $outDir = Split-Path -Parent $OutPath
        if (-not [string]::IsNullOrWhiteSpace($outDir)) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
        if (Test-Path -LiteralPath $OutPath) { Remove-Item -LiteralPath $OutPath -Force }
        if ([string]::IsNullOrEmpty($Password)) {
            $wb.SaveAs($OutPath, $SaveFormat)
        } else {
            $wb.SaveAs($OutPath, $SaveFormat, $Password)
        }
    }

    $report = [ordered]@{
        provider = $Provider
        version = [string]$app.Version
        mode = $Mode
        workbook = $WorkbookPath
        fileFormat = $fileFormat
        excelCorruptLoad = $excelCorruptLoad
        repairMode = $repairMode
        repairModeKnown = $repairModeKnown
        hasVBProject = $hasVBProject
        sheetCount = $sheetsOut.Count
        namesCount = $namesList.Count
        names = $namesList
        sheets = $sheetsOut
    }

    $wb.Close($false)
    $wb = $null

    if ($Mode -eq 'Snapshot') {
        $afterHash = Get-FileSha256 $WorkbookPath
        if ($afterHash -ne $beforeHash) {
            throw "Read-only host verification unexpectedly modified $WorkbookPath"
        }
    }

    $json = $report | ConvertTo-Json -Depth 10
    if (-not [string]::IsNullOrWhiteSpace($JsonOut)) {
        [IO.File]::WriteAllText($JsonOut, $json, (New-Object Text.UTF8Encoding($false)))
    }
    Write-Output $json
} finally {
    if ($ownsProcess) {
        try { if ($null -ne $wb) { $wb.Close($false) } } catch {}
        try { if ($null -ne $app) { $app.Quit() } } catch {}
    }
    try { if ($null -ne $wb) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($wb) } } catch {}
    try { if ($null -ne $app) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app) } } catch {}
    try { if ($job -ne [IntPtr]::Zero) { [VerifyOfficeJob]::Close($job) } } catch {}
    try { $mutex.ReleaseMutex() } catch {}
    try { $mutex.Dispose() } catch {}
}
