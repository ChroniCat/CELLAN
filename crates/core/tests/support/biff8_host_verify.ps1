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
    [string]$OutPath = "",
    [string]$JsonOut = ""
)

$ErrorActionPreference = 'Stop'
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
    $v = $val
    $num = 0.0
    if ([double]::TryParse($val, [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture, [ref]$num)) {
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
    $app.Visible = $false
    $app.DisplayAlerts = $false
    try { $app.AutomationSecurity = 3 } catch {}
    try { $app.EnableEvents = $false } catch {}
    try { $app.AskToUpdateLinks = $false } catch {}

    $openReadOnly = ($Mode -eq 'Snapshot')
    $wb = $app.Workbooks.Open($WorkbookPath, 0, $openReadOnly)

    $repairMode = $false
    try { $repairMode = [bool]$wb.RepairMode } catch {}
    $fileFormat = 0
    try { $fileFormat = [int]$wb.FileFormat } catch {}

    if ($Mode -eq 'ReeditResave') {
        if ([string]::IsNullOrWhiteSpace($OutPath)) { throw "-OutPath is required in ReeditResave mode" }
        if (-not [string]::IsNullOrWhiteSpace($ExternalEditSheet) -and -not [string]::IsNullOrWhiteSpace($ExternalEditCell)) {
            $es = $wb.Worksheets.Item($ExternalEditSheet)
            Set-ComVal $es.Range($ExternalEditCell) $ExternalEditValue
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
        try {
            $ur = $sh.UsedRange
            $usedAddr = [string]$ur.Address($false, $false)
            $rStart = [int]$ur.Row
            $rEnd = $rStart + [int]$ur.Rows.Count - 1
            for ($rr = $rStart; $rr -le $rEnd; $rr++) {
                try { if ([bool]$sh.Rows.Item($rr).Hidden) { $hiddenRows++ } } catch {}
            }
        } catch {}

        $afMode = $false; $fltMode = $false
        try { $afMode = [bool]$sh.AutoFilterMode } catch {}
        try { $fltMode = [bool]$sh.FilterMode } catch {}

        $comments = @()
        try {
            foreach ($cm in $sh.Comments) {
                $comments += [ordered]@{
                    addr = [string]$cm.Parent.Address($false, $false)
                    author = [string]$cm.Author
                    text = ([string]$cm.Text()).Replace("`r`n", "`n").Replace("`r", "`n")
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
                $charts += [ordered]@{
                    name = [string]$co.Name
                    title = $title
                    seriesCount = $sc
                }
            }
        } catch {}

        $shapes = @()
        try {
            foreach ($sp in $sh.Shapes) {
                $stxt = ""
                try { $stxt = [string]$sp.TextFrame.Characters().Text } catch {}
                $shapes += [ordered]@{
                    name = [string]$sp.Name
                    type = [int]$sp.Type
                    text = $stxt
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
                    refreshed = $refreshed
                    dataBefore = if ($null -ne $beforeVal) { @($beforeVal) } else { @() }
                    dataAfter = if ($null -ne $afterVal) { @($afterVal) } else { @() }
                }
            }
        } catch {}

        $tables = @()
        try {
            foreach ($lo in $sh.ListObjects) {
                $tables += [ordered]@{
                    name = [string]$lo.Name
                    range = [string]$lo.Range.Address($false, $false)
                }
            }
        } catch {}

        $cfCount = 0
        try { $cfCount = [int]$sh.Cells.FormatConditions.Count } catch {}
        if ($cfCount -eq 0) {
            try { $cfCount = [int]$sh.UsedRange.FormatConditions.Count } catch {}
        }

        $pageInfo = [ordered]@{
            orientation = 0
            printArea = ""
            printTitleRows = ""
            centerHeader = ""
            rightFooter = ""
            hPageBreaks = 0
        }
        try {
            $ps = $sh.PageSetup
            try { $pageInfo.orientation = [int]$ps.Orientation } catch {}
            try { $pageInfo.printArea = [string]$ps.PrintArea } catch {}
            try { $pageInfo.printTitleRows = [string]$ps.PrintTitleRows } catch {}
            try { $pageInfo.centerHeader = [string]$ps.CenterHeader } catch {}
            try { $pageInfo.rightFooter = [string]$ps.RightFooter } catch {}
            try { $pageInfo.hPageBreaks = [int]$sh.HPageBreaks.Count } catch {}
        } catch {}

        $probes = [ordered]@{}
        if ($probeMap.ContainsKey($shName)) {
            foreach ($addr in $probeMap[$shName]) {
                try {
                    $rg = $sh.Range([string]$addr)
                    $dvType = $null; $dvF1 = $null
                    try { $dvType = [int]$rg.Validation.Type; $dvF1 = [string]$rg.Validation.Formula1 } catch {}
                    $probes[[string]$addr] = [ordered]@{
                        value = $rg.Value2
                        formula = [string]$rg.Formula
                        numberFormat = [string]$rg.NumberFormat
                        locked = [bool]$rg.Locked
                        dvType = $dvType
                        dvFormula1 = $dvF1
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
            freezePanes = $freezePanes
            splitRow = $splitRow
            splitColumn = $splitCol
            autoFilterMode = $afMode
            filterMode = $fltMode
            commentsCount = $comments.Count
            comments = $comments
            hyperlinksCount = $links.Count
            hyperlinks = $links
            chartsCount = $charts.Count
            charts = $charts
            shapesCount = $shapes.Count
            shapes = $shapes
            pivotTablesCount = $pivots.Count
            pivots = $pivots
            listObjectsCount = $tables.Count
            listObjects = $tables
            cfCount = $cfCount
            pageSetup = $pageInfo
            probes = $probes
        }
    }

    if ($Mode -eq 'ReeditResave') {
        $OutPath = [IO.Path]::GetFullPath($OutPath)
        $outDir = Split-Path -Parent $OutPath
        if (-not [string]::IsNullOrWhiteSpace($outDir)) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
        if (Test-Path -LiteralPath $OutPath) { Remove-Item -LiteralPath $OutPath -Force }
        $wb.SaveAs($OutPath, 56) # xlExcel8
    }

    $report = [ordered]@{
        provider = $Provider
        version = [string]$app.Version
        mode = $Mode
        workbook = $WorkbookPath
        fileFormat = $fileFormat
        repairMode = $repairMode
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
    try { if ($null -ne $wb) { $wb.Close($false) } } catch {}
    try { if ($null -ne $app) { $app.Quit() } } catch {}
    try { if ($null -ne $app) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app) } } catch {}
    try { if ($job -ne [IntPtr]::Zero) { [VerifyOfficeJob]::Close($job) } } catch {}
    try { $mutex.ReleaseMutex() } catch {}
    try { $mutex.Dispose() } catch {}
}
