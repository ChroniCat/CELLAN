param(
    [string]$OutDir = ""
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path (Split-Path -Parent $PSScriptRoot) 'fixtures\xls-m0'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

# Isolated WPS COM launcher (never binds or kills an existing interactive WPS process)
Add-Type -TypeDefinition @"
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;

public static class M0OfficeJob
{
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObject(IntPtr attributes, string name);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern bool SetInformationJobObject(IntPtr job, int infoClass,
        ref ExtendedLimits limits, int size);

    [DllImport("kernel32.dll")]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

    [DllImport("kernel32.dll")]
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

function Start-IsolatedWps {
    $prior = @(Get-Process -ErrorAction SilentlyContinue | ForEach-Object Id)
    $started = [DateTime]::UtcNow
    $app = New-Object -ComObject 'KET.Application'
    $pidVal = [M0OfficeJob]::Pid([long]$app.Hwnd)
    if ($pidVal -le 0 -or $prior -contains $pidVal) {
        throw "Refusing to attach to pre-existing WPS process (PID=$pidVal)"
    }
    $proc = Get-Process -Id $pidVal
    if ($proc.StartTime.ToUniversalTime() -lt $started.AddSeconds(-3)) {
        throw "WPS process timestamp mismatch (PID=$pidVal)"
    }
    $job = [M0OfficeJob]::Bind($proc)
    $app.Visible = $false
    $app.DisplayAlerts = $false
    try { $app.ScreenUpdating = $false } catch {}
    return @{ App = $app; Job = $job; Pid = $pidVal }
}

function Stop-IsolatedWps($ctx) {
    try { if ($null -ne $ctx.App) { $ctx.App.Quit() } } catch {}
    try { if ($null -ne $ctx.App) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($ctx.App) } } catch {}
    try { if ($ctx.Job -ne [IntPtr]::Zero) { [M0OfficeJob]::Close($ctx.Job) } } catch {}
}

function New-TempSealPng {
    Add-Type -AssemblyName System.Drawing
    $bmp = New-Object System.Drawing.Bitmap(96, 48)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.Clear([System.Drawing.Color]::FromArgb(255, 252, 245, 245))
    $pen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 192, 32, 32), 3)
    $g.DrawRectangle($pen, 3, 3, 90, 42)
    $brush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 192, 32, 32))
    $font = New-Object System.Drawing.Font('Arial', 11, [System.Drawing.FontStyle]::Bold)
    $g.DrawString('SEAL', $font, $brush, 22, 14)
    $g.Dispose(); $pen.Dispose(); $brush.Dispose(); $font.Dispose()
    $p = Join-Path $env:TEMP ("cellan_m0_seal_" + $PID + ".png")
    $bmp.Save($p, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return $p
}

function Set-Val($cell, $val) {
    $v = if ($val -is [int] -or $val -is [long] -or $val -is [decimal]) { [double]$val } else { $val }
    [void][System.__ComObject].InvokeMember(
        'Value2',
        [Reflection.BindingFlags]::SetProperty,
        $null,
        $cell,
        @($v)
    )
}

function Set-RangeBorders($rng, [int]$colorRgb) {
    foreach ($edge in @(7, 8, 9, 10, 11, 12)) {
        try {
            $b = $rng.Borders.Item($edge)
            $b.LineStyle = 1 # xlContinuous
            $b.Weight = 2    # xlThin
            $b.Color = $colorRgb
        } catch {}
    }
}

$sealPng = New-TempSealPng
$ctx = Start-IsolatedWps
$wps = $ctx.App
Write-Host "[M0] Started isolated WPS $($wps.Version) (PID=$($ctx.Pid))"

try {
    # =========================================================================
    # Template 1: wps_invoice_ledger.xls
    # Multi-sheet finance invoice ledger with:
    # - 4 sheets (1 hidden), multi-row-blocks (>32 rows) on Sheet1 & Sheet2
    # - RK & NUMBER amounts, shared/unique/ASCII/blank remarks, rich text
    # - Shared formulas, cross-sheet SUMIF, 3D SUM, VLOOKUP, Chinese defined names
    # - Embedded Picture (PNG BLIP), Textbox shape, Embedded Chart, PivotTable
    # - Cell comments, hyperlinks, freeze panes, hidden row/col, PageSetup + HPageBreak
    # =========================================================================
    $wb1 = $wps.Workbooks.Add()
    while ($wb1.Worksheets.Count -lt 4) {
        [void]$wb1.Worksheets.Add([Type]::Missing, $wb1.Worksheets.Item($wb1.Worksheets.Count))
    }
    $s1 = $wb1.Worksheets.Item(1); $s1.Name = '发票明细'
    $s2 = $wb1.Worksheets.Item(2); $s2.Name = '汇总分析'
    $s3 = $wb1.Worksheets.Item(3); $s3.Name = '辅助参数'
    $s4 = $wb1.Worksheets.Item(4); $s4.Name = '内部留档'

    # Sheet 3: 辅助参数 (lookup + 3D reference anchor)
    $s3.Range('A1').Value2 = '区域'
    $s3.Range('B1').Value2 = '预留基数'
    $s3.Range('C1').Value2 = '默认税率'
    $regions = @('华东', '华北', '华南', '西南')
    $bases = @(1000, 800, 600, 500)
    $rates = @(0.13, 0.09, 0.06, 0.13)
    for ($i = 0; $i -lt 4; $i++) {
        $r = $i + 2
        Set-Val $s3.Cells.Item($r, 1) $regions[$i]
        Set-Val $s3.Cells.Item($r, 2) $bases[$i]
        Set-Val $s3.Cells.Item($r, 3) $rates[$i]
        $s3.Cells.Item($r, 3).NumberFormat = '0.00%'
    }
    $s3.Range('A1:C1').Font.Bold = $true
    $s3.Range('A1:C5').Font.Name = '宋体'

    # Sheet 4: 内部留档 (will be hidden)
    $s4.Range('A1').Value2 = '归档版本号'
    $s4.Range('B1').Value2 = 'V2026-M0'
    $s4.Range('A2').Value2 = '留档校验和'
    $s4.Range('B2').Formula = '=汇总分析!B9'

    # Workbook & Sheet defined names (including Chinese name)
    [void]$wb1.Names.Add('基准税率', '=辅助参数!$C$2')
    [void]$wb1.Names.Add('发票金额区', '=发票明细!$F$5:$F$42')
    [void]$wb1.Names.Add('InvoiceTotal', '=发票明细!$H$43')

    # Sheet 1: 发票明细
    $s1.Range('A1:I1').Merge()
    $s1.Range('A1').Value2 = '2026年第四季度财务发票明细台账（WPS基准复杂模板）'
    $s1.Range('A1').Font.Name = '微软雅黑'
    $s1.Range('A1').Font.Size = 15
    $s1.Range('A1').Font.Bold = $true
    $s1.Range('A1').Font.Color = 0xFFFFFF
    $s1.Range('A1:I1').Interior.Color = 0x6B3F1F # RGB(31,63,107) deep navy in BGR
    $s1.Range('A1').HorizontalAlignment = -4108 # xlCenter
    $s1.Range('A1').VerticalAlignment = -4108
    $s1.Rows.Item(1).RowHeight = 30

    # Row 2: Rich text note + 3D anchor B2
    $s1.Range('A2').Value2 = '重点提示：红字需复核，蓝字已归档'
    $s1.Range('A2').Font.Name = '宋体'
    $s1.Range('A2').Font.Size = 10
    $s1.Range('A2').Characters(1, 5).Font.Bold = $true
    $s1.Range('A2').Characters(6, 5).Font.Color = 0x0000FF # Red in BGR
    $s1.Range('A2').Characters(6, 5).Font.Bold = $true
    $s1.Range('A2').Characters(12, 5).Font.Color = 0xC05000 # Blue in BGR
    $s1.Range('A2').Characters(12, 5).Font.Italic = $true
    $s1.Range('A2').Characters(12, 5).Font.Underline = 2 # Single underline
    Set-Val $s1.Range('B2') 500
    $s1.Range('C2').Value2 = '制表日期'
    Set-Val $s1.Range('D2') 46364 # 2026-12-08
    $s1.Range('D2').NumberFormat = 'yyyy-mm-dd'
    $s1.Range('E2').Value2 = '启用加急校验'
    Set-Val $s1.Range('F2') $true

    # Row 4: Table headers
    $headers1 = @('序号', '开票日期', '区域', '数量', '单价', '不含税金额', '税率', '含税总额', '备注')
    for ($c = 0; $c -lt $headers1.Count; $c++) {
        $cell = $s1.Cells.Item(4, $c + 1)
        $cell.Value2 = $headers1[$c]
        $cell.Font.Name = '微软雅黑'
        $cell.Font.Size = 10
        $cell.Font.Bold = $true
        $cell.Font.Color = 0x5C3317
        $cell.Interior.Color = 0xF4E6D8
        $cell.HorizontalAlignment = -4108
        $cell.VerticalAlignment = -4108
        $cell.WrapText = $true
    }
    $s1.Rows.Item(4).RowHeight = 24

    # Rows 5..42 (38 rows -> crosses BIFF8 32-row DBCELL block boundary!)
    for ($i = 0; $i -lt 38; $i++) {
        $r = 5 + $i
        $reg = $regions[$i % 4]
        Set-Val $s1.Cells.Item($r, 1) ($i + 1)                     # RK integer
        Set-Val $s1.Cells.Item($r, 2) (46320 + $i)                 # Date serial
        $s1.Cells.Item($r, 2).NumberFormat = 'yyyy-mm-dd'
        Set-Val $s1.Cells.Item($r, 3) $reg
        $qty = if ($i -eq 0) { 10 } elseif ($i % 3 -eq 0) { 25 } else { 5 + ($i % 7) }
        $price = if ($i -eq 0) { 100 } elseif ($i -eq 1) { 1234.5678 } else { 100 + $i * 15.25 }
        Set-Val $s1.Cells.Item($r, 4) $qty
        # Leave E12 (i=7, row=12) intentionally BLANK with style for M1b empty-amount fill test
        if ($r -ne 12) {
            Set-Val $s1.Cells.Item($r, 5) $price
        }
        $s1.Cells.Item($r, 5).NumberFormat = '¥#,##0.00'

        # Remark scenarios for M1a & M1b:
        # Row 5: Unique short Chinese remark ("急件")
        # Row 6,7,8: Shared short Chinese remark ("常规")
        # Row 9: Compressed 8-bit ASCII remark ("OK")
        # Row 10,11: Intentionally BLANK styled cells (M1b fill blank remark)
        # Row 35: In 2nd DBCELL row block, short remark ("跨块")
        if ($r -eq 5) {
            $s1.Cells.Item($r, 9).Value2 = '急件'
        } elseif ($r -in @(6, 7, 8)) {
            $s1.Cells.Item($r, 9).Value2 = '常规'
        } elseif ($r -eq 9) {
            $s1.Cells.Item($r, 9).Value2 = 'OK'
        } elseif ($r -in @(10, 11)) {
            # leave empty intentionally, keep cell style/border
        } elseif ($r -eq 35) {
            $s1.Cells.Item($r, 9).Value2 = '跨块'
        } else {
            $s1.Cells.Item($r, 9).Value2 = "单据-$($i + 1)"
        }
        $s1.Cells.Item($r, 9).WrapText = $true
        $s1.Cells.Item($r, 9).IndentLevel = 1

        # Helper hidden column J
        $s1.Cells.Item($r, 10).Value2 = "AUX-$r"
    }

    # Fill row formulas as range formulas so WPS emits genuine BIFF8 SHRFMLA (0x04BC) shared formulas
    $s1.Range('F5:F42').Formula = '=D5*E5'
    $s1.Range('F5:F42').NumberFormat = '¥#,##0.00'
    $s1.Range('G5:G42').Formula = '=VLOOKUP(C5,辅助参数!$A$2:$C$5,3,FALSE)'
    $s1.Range('G5:G42').NumberFormat = '0.00%'
    $s1.Range('H5:H42').Formula = '=ROUND(F5*(1+G5),2)'
    $s1.Range('H5:H42').NumberFormat = '¥#,##0.00'

    # Row 43: Total row with double underline & double bottom border
    $s1.Range('A43:C43').Merge()
    $s1.Range('A43').Value2 = '合计'
    $s1.Range('A43').HorizontalAlignment = -4108
    $s1.Range('D43').Formula = '=SUM(D5:D42)'
    $s1.Range('F43').Formula = '=SUM(发票金额区)'
    $s1.Range('F43').NumberFormat = '¥#,##0.00'
    $s1.Range('G43').Formula = '=基准税率'
    $s1.Range('G43').NumberFormat = '0.00%'
    $s1.Range('H43').Formula = '=SUM(H5:H42)'
    $s1.Range('H43').NumberFormat = '¥#,##0.00'
    $s1.Range('I43').Formula = '=IF(H43>10000,"超标预警","预算内")'
    $s1.Range('A43:I43').Font.Bold = $true
    $s1.Range('H43').Font.Underline = -4119 # xlUnderlineStyleDouble
    $s1.Range('A43:I43').Interior.Color = 0xDCEEFB
    $s1.Range('A43:I43').Borders.Item(9).LineStyle = -4119 # xlDouble bottom border

    # Row 44: Hyperlinks
    [void]$s1.Hyperlinks.Add($s1.Range('A44'), 'https://example.com/finance/ledger', '', '查看在线台账说明', '在线规范')
    [void]$s1.Hyperlinks.Add($s1.Range('B44'), '', '汇总分析!A1', '跳转到汇总分析表', '前往汇总')

    # Styled blank row 45 (for M1b adding into trailing blank cells)
    $s1.Range('A45:I45').Interior.Color = 0xF8F8F8

    # Borders & fonts & column widths
    $s1.Range('A5:I42').Font.Name = '宋体'
    $s1.Range('A5:I42').Font.Size = 10
    Set-RangeBorders $s1.Range('A4:I43') 0xB89B7A
    $s1.Columns.Item(1).ColumnWidth = 8
    $s1.Columns.Item(2).ColumnWidth = 13
    $s1.Columns.Item(3).ColumnWidth = 10
    $s1.Columns.Item(4).ColumnWidth = 9
    $s1.Columns.Item(5).ColumnWidth = 14
    $s1.Columns.Item(6).ColumnWidth = 15
    $s1.Columns.Item(7).ColumnWidth = 10
    $s1.Columns.Item(8).ColumnWidth = 15
    $s1.Columns.Item(9).ColumnWidth = 22
    $s1.Columns.Item(10).Hidden = $true
    $s1.Rows.Item(40).Hidden = $true

    # Cell comments on E5 & I5
    $c1 = $s1.Range('E5').AddComment("审核人:`n首笔测试金额，M1基准修改格（100->120）")
    $c1.Visible = $false
    $c2 = $s1.Range('I5').AddComment("财务部:`n短备注改长备注验证格")
    $c2.Visible = $false

    # Embedded Shape (Textbox) + Embedded Picture (PNG BLIP) on Sheet 1
    $tb = $s1.Shapes.AddTextbox(1, 760, 20, 150, 56) # msoTextOrientationHorizontal
    $tb.Name = 'AuditStampBox'
    $tb.TextFrame.Characters().Text = '财务复核章区域（保留形状验证）'
    $tb.Fill.ForeColor.RGB = 0xE8F4FF
    $pic = $s1.Shapes.AddPicture($sealPng, 0, -1, 760, 90, 96, 48)
    $pic.Name = 'FinanceSealPic'

    # Freeze panes at B5 (SplitRow=4, SplitColumn=1) so WPS emits a real PANE (0x0041) record
    $s1.Activate()
    try {
        try { $wps.ActiveWindow.Width = 1000; $wps.ActiveWindow.Height = 700 } catch {}
        $wps.ActiveWindow.SplitRow = 4
        $wps.ActiveWindow.SplitColumn = 1
        $wps.ActiveWindow.FreezePanes = $true
    } catch { Write-Warning "FreezePanes on s1: $_" }

    # PageSetup + HPageBreak on Sheet 1
    $s1.PageSetup.Orientation = 2 # xlLandscape
    $s1.PageSetup.PaperSize = 9   # xlPaperA4
    $s1.PageSetup.Zoom = $false
    $s1.PageSetup.FitToPagesWide = 1
    $s1.PageSetup.FitToPagesTall = $false
    $s1.PageSetup.PrintArea = '$A$1:$I$45'
    $s1.PageSetup.PrintTitleRows = '$1:$4'
    $s1.PageSetup.CenterHeader = '财务发票明细表'
    $s1.PageSetup.RightFooter = '第 &P 页 / 共 &N 页'
    try { [void]$s1.HPageBreaks.Add($s1.Rows.Item(25)) } catch { Write-Warning "HPageBreak skipped: $_" }

    # Sheet 2: 汇总分析 (Multi-row-block + Cross-sheet formulas + 3D SUM + Chart + PivotTable)
    $s2.Range('A1:E1').Merge()
    $s2.Range('A1').Value2 = '区域汇总与透视分析'
    $s2.Range('A1').Font.Name = '微软雅黑'
    $s2.Range('A1').Font.Size = 14
    $s2.Range('A1').Font.Bold = $true
    $s2.Range('A4').Value2 = '区域'
    $s2.Range('B4').Value2 = '不含税合计'
    $s2.Range('C4').Value2 = '含税合计'
    $s2.Range('D4').Value2 = '单据笔数'
    $s2.Range('E4').Value2 = '占比'
    $s2.Range('A4:E4').Font.Bold = $true
    $s2.Range('A4:E4').Interior.Color = 0xE6EFE6
    for ($i = 0; $i -lt 4; $i++) {
        $r = 5 + $i
        $s2.Cells.Item($r, 1).Value2 = $regions[$i]
        $s2.Cells.Item($r, 2).Formula = "=SUMIF(发票明细!`$C`$5:`$C`$42,A$r,发票明细!`$F`$5:`$F`$42)"
        $s2.Cells.Item($r, 3).Formula = "=SUMIF(发票明细!`$C`$5:`$C`$42,A$r,发票明细!`$H`$5:`$H`$42)"
        $s2.Cells.Item($r, 4).Formula = "=COUNTIF(发票明细!`$C`$5:`$C`$42,A$r)"
        $s2.Cells.Item($r, 5).Formula = "=B$r/`$B`$9"
        $s2.Cells.Item($r, 2).NumberFormat = '¥#,##0.00'
        $s2.Cells.Item($r, 3).NumberFormat = '¥#,##0.00'
        $s2.Cells.Item($r, 5).NumberFormat = '0.00%'
    }
    $s2.Range('A9').Value2 = '总计'
    $s2.Range('B9').Formula = '=SUM(B5:B8)'
    $s2.Range('C9').Formula = '=SUM(C5:C8)'
    $s2.Range('D9').Formula = '=SUM(D5:D8)'
    $s2.Range('E9').Formula = '=SUM(E5:E8)'
    $s2.Range('A9:E9').Font.Bold = $true
    $s2.Range('B9:C9').NumberFormat = '¥#,##0.00'
    $s2.Range('E9').NumberFormat = '0.00%'
    $s2.Range('A11').Value2 = '跨表直引含税总计'
    $s2.Range('B11').Formula = '=InvoiceTotal'
    $s2.Range('B11').NumberFormat = '¥#,##0.00'
    $s2.Range('A12').Value2 = '三维表预留汇总'
    $s2.Range('B12').Formula = '=SUM(发票明细:辅助参数!B2)'
    Set-RangeBorders $s2.Range('A4:E9') 0x7A9B7A
    $s2.Columns.Item(1).ColumnWidth = 18
    $s2.Columns.Item(2).ColumnWidth = 16
    $s2.Columns.Item(3).ColumnWidth = 16
    $s2.Columns.Item(4).ColumnWidth = 12
    $s2.Columns.Item(5).ColumnWidth = 12

    # Push Sheet 2 past row 35 so Sheet 2 ALSO has multiple DBCELL blocks in its INDEX record!
    $s2.Range('A36').Value2 = '二块校验行'
    $s2.Range('B36').Formula = '=B9+1'
    $s2.Range('C36').Value2 = '第二行块指针校验'
    $s2.Rows.Item(34).Hidden = $true

    # Embedded Clustered Column Chart on Sheet 2
    $co = $s2.ChartObjects().Add(380, 20, 360, 210)
    $co.Name = 'RegionAmountChart'
    $co.Chart.ChartType = 51 # xlColumnClustered
    $co.Chart.SetSourceData($s2.Range('A4:C8'))
    $co.Chart.HasTitle = $true
    $co.Chart.ChartTitle.Text = '各区域发票金额汇总'

    $s2.PageSetup.Orientation = 1 # xlPortrait
    $s2.PageSetup.PrintArea = '$A$1:$E$36'

    # Hide Sheet 4
    $s4.Visible = 0 # xlSheetHidden

    $s1.Activate()
    $wb1.Application.CalculateFull()
    $out1 = Join-Path $OutDir 'wps_invoice_ledger.xls'
    $tmp1a = Join-Path $env:TEMP ("cellan_m0_t1_a_" + $PID + ".xls")
    $tmp1b = Join-Path $env:TEMP ("cellan_m0_t1_b_" + $PID + ".xls")
    foreach ($p in @($out1, $tmp1a, $tmp1b)) { if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force } }
    $wb1.SaveAs($tmp1a, 56) # xlExcel8
    $wb1.Close($false)

    # Seed standard BIFF8 PivotTable via isolated Excel so BOTH WPS 12.0 and Excel 16.0
    # open & refresh it with zero repair mode, then re-open and final-save in WPS 12.0
    # so the checked-in fixture has genuine WPS BIFF8 + /ETExtData binary layout.
    $xlPrior = @(Get-Process -ErrorAction SilentlyContinue | ForEach-Object Id)
    $xlApp = New-Object -ComObject 'Excel.Application'
    $xlPid = [M0OfficeJob]::Pid([long]$xlApp.Hwnd)
    $xlJob = [IntPtr]::Zero
    try {
        if ($xlPid -le 0 -or $xlPrior -contains $xlPid) { throw "Refusing pre-existing Excel PID=$xlPid" }
        $xlJob = [M0OfficeJob]::Bind((Get-Process -Id $xlPid))
        $xlApp.Visible = $false; $xlApp.DisplayAlerts = $false
        $xwb = $xlApp.Workbooks.Open($tmp1a)
        $xs1 = $xwb.Worksheets.Item('发票明细')
        $xs2 = $xwb.Worksheets.Item('汇总分析')
        $xpc = $xwb.PivotCaches().Create(1, $xs1.Range('A4:H42'), 1) # xlDatabase=1, xlPivotTableVersion10=1
        $xpt = $xpc.CreatePivotTable($xs2.Range('A15'), 'RegionPivot')
        $xpt.PivotFields('区域').Orientation = 1 # xlRowField
        $xpf = $xpt.AddDataField($xpt.PivotFields('不含税金额'), '汇总金额', -4157) # xlSum
        $xpf.NumberFormat = '#,##0.00'
        $xwb.Application.CalculateFull()
        $xwb.SaveAs($tmp1b, 56)
        $xwb.Close($false)
        Write-Host "[M0] Template 1 BIFF8 PivotTable seeded cleanly"
    } finally {
        try { $xlApp.Quit() } catch {}
        try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($xlApp) } catch {}
        try { if ($xlJob -ne [IntPtr]::Zero) { [M0OfficeJob]::Close($xlJob) } } catch {}
    }

    # Final save via WPS 12.0 so Template 1 is natively WPS-authored (ETExtData + WPS INDEX)
    $wb1Final = $wps.Workbooks.Open($tmp1b)
    $wb1Final.Application.CalculateFull()
    $wb1Final.SaveAs($out1, 56)
    $wb1Final.Close($false)
    foreach ($p in @($tmp1a, $tmp1b)) { if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue } }
    Write-Host "[M0] Saved $out1"

    # =========================================================================
    # Template 2: wps_recon_attendance.xls
    # Rule-heavy reconciliation & protected attendance workbook with:
    # - Sheet 1 (对账单): Table (ListObject), active AutoFilter (hiding rows),
    #   3 Conditional Formatting rules (value >5000, <0, formula row highlight),
    #   4 Data Validation rules (inline list, cross-sheet range list, decimal range, custom formula),
    #   comments, hyperlinks, freeze panes, print titles & print area, short/shared/blank remarks
    # - Sheet 2 (考勤表): Protected sheet (legacy password "1234") with unlocked editable cells,
    #   merged multi-row headers, dropdown DV, CF, COUNTIF summary formulas
    # - Sheet 3 (字典): ~180 distinct Chinese strings to force SST > 8224 bytes (SST + CONTINUE + EXTSST!)
    # =========================================================================
    $wb2 = $wps.Workbooks.Add()
    while ($wb2.Worksheets.Count -lt 4) {
        [void]$wb2.Worksheets.Add([Type]::Missing, $wb2.Worksheets.Item($wb2.Worksheets.Count))
    }
    $t1 = $wb2.Worksheets.Item(1); $t1.Name = '对账单'
    $t2 = $wb2.Worksheets.Item(2); $t2.Name = '考勤表'
    $t3 = $wb2.Worksheets.Item(3); $t3.Name = '字典'
    $t4 = $wb2.Worksheets.Item(4); $t4.Name = '合同超级表'

    # Sheet 3: 字典 (dropdown source + large SST > 8224 bytes -> SST + CONTINUE + EXTSST)
    $t3.Range('A1').Value2 = '部门列表'
    $t3.Range('B1').Value2 = '科目编码'
    $t3.Range('C1').Value2 = '供应商档案说明'
    $depts = @('财务部', '采购部', '研发部', '销售部', '行政部')
    for ($i = 0; $i -lt $depts.Count; $i++) {
        $t3.Cells.Item($i + 2, 1).Value2 = $depts[$i]
    }
    # Write 180 unique ~35-char Chinese strings (~12.6 KB UTF-16 -> guarantees SST + CONTINUE!)
    for ($i = 1; $i -le 180; $i++) {
        $t3.Cells.Item($i + 1, 2).Value2 = ('ACC-{0:D4}' -f $i)
        $t3.Cells.Item($i + 1, 3).Value2 = ("第{0:D3}号合作供应商华东区域月结往来科目对账说明档案文本项" -f $i)
    }
    $t3.Range('A1:C1').Font.Bold = $true
    $t3.Columns.Item(1).ColumnWidth = 14
    $t3.Columns.Item(2).ColumnWidth = 14
    $t3.Columns.Item(3).ColumnWidth = 42

    # Sheet 1: 对账单
    $t1.Range('A1:H1').Merge()
    $t1.Range('A1').Value2 = '往来对账明细与异常核查表（规则复杂模板）'
    $t1.Range('A1').Font.Name = '微软雅黑'
    $t1.Range('A1').Font.Size = 14
    $t1.Range('A1').Font.Bold = $true
    $t1.Range('A1').Interior.Color = 0xEBF1DE
    $t1.Range('A1').HorizontalAlignment = -4108
    $t1.Rows.Item(1).RowHeight = 28

    $h2 = @('流水号', '记账日期', '部门', '往来单位', '对账金额', '差额', '状态', '核查备注')
    for ($c = 0; $c -lt $h2.Count; $c++) {
        $cell = $t1.Cells.Item(4, $c + 1)
        $cell.Value2 = $h2[$c]
        $cell.Font.Name = '微软雅黑'
        $cell.Font.Bold = $true
        $cell.Interior.Color = 0xD9E1F2
        $cell.HorizontalAlignment = -4108
    }

    $statuses = @('未对账', '已对账', '异常', '挂账')
    for ($i = 0; $i -lt 18; $i++) {
        $r = 5 + $i
        $st = $statuses[$i % 4]
        Set-Val $t1.Cells.Item($r, 1) ('DZ-{0:D3}' -f ($i + 1))
        Set-Val $t1.Cells.Item($r, 2) (46330 + $i)
        $t1.Cells.Item($r, 2).NumberFormat = 'yyyy-mm-dd'
        Set-Val $t1.Cells.Item($r, 3) $depts[$i % $depts.Count]
        Set-Val $t1.Cells.Item($r, 4) "客户单位-$($i + 1)"
        $amt = if ($i -eq 0) { 100 } elseif ($i -eq 1) { 6800.5 } elseif ($i -eq 2) { -320.25 } else { 1200 + $i * 450 }
        Set-Val $t1.Cells.Item($r, 5) $amt
        $t1.Cells.Item($r, 5).NumberFormat = '#,##0.00;[Red](#,##0.00)'
        $diff = if ($st -eq '异常') { -150 * ($i + 1) } elseif ($st -eq '未对账') { 50 } else { 0 }
        Set-Val $t1.Cells.Item($r, 6) $diff
        $t1.Cells.Item($r, 6).NumberFormat = '#,##0.00;[Red]-#,##0.00'
        $t1.Cells.Item($r, 7).Value2 = $st
        # Remarks: Row 5 unique short ("待查"), Row 6/7 shared ("无"), Row 8/9 blank!
        if ($r -eq 5) {
            $t1.Cells.Item($r, 8).Value2 = '待查'
        } elseif ($r -in @(6, 7)) {
            $t1.Cells.Item($r, 8).Value2 = '无'
        } elseif ($r -in @(8, 9)) {
            # blank remark for M1b
        } else {
            $t1.Cells.Item($r, 8).Value2 = "批次$($i + 1)"
        }
    }
    $t1.Range('A23').Value2 = '可见汇总'
    $t1.Range('E23').Formula = '=SUBTOTAL(9,E5:E22)'
    $t1.Range('F23').Formula = '=SUBTOTAL(9,F5:F22)'
    $t1.Range('E23:F23').NumberFormat = '#,##0.00'
    $t1.Range('A23:H23').Font.Bold = $true
    $t1.Range('A23:H23').Interior.Color = 0xFFF2CC
    Set-RangeBorders $t1.Range('A4:H23') 0x808080

    # Standalone Worksheet AutoFilter on Sheet 1 (emits AUTOFILTERINFO 0x009D + AUTOFILTER 0x009E!)
    try {
        $t1.Range('A4:H22').AutoFilter(7, '未对账', 2, '异常') # xlOr = 2
        Write-Host "[M0] Template 2 standalone AutoFilter applied"
    } catch {
        Write-Warning "[M0] Template 2 AutoFilter failed: $_"
    }

    # Sheet 4: 合同超级表 (Dedicated ListObject -> Feature11 0x0872 + List12 0x0877!)
    $th4 = @('合同号', '供应商', '签订金额', '已付金额', '待付余额')
    for ($c = 0; $c -lt $th4.Count; $c++) {
        Set-Val $t4.Cells.Item(1, $c + 1) $th4[$c]
    }
    for ($i = 0; $i -lt 8; $i++) {
        $r = 2 + $i
        Set-Val $t4.Cells.Item($r, 1) ('HT-2026-{0:D3}' -f ($i + 1))
        Set-Val $t4.Cells.Item($r, 2) "核心供应商-$($i + 1)"
        Set-Val $t4.Cells.Item($r, 3) (50000 + $i * 12500)
        Set-Val $t4.Cells.Item($r, 4) (20000 + $i * 5000)
        $t4.Cells.Item($r, 5).Formula = "=C$r-D$r"
    }
    $t4.Range('C2:E9').NumberFormat = '¥#,##0.00'
    try {
        $lo = $t4.ListObjects.Add(1, $t4.Range('A1:E9'), $null, 1) # xlSrcRange=1, xlYes=1
        $lo.Name = '合同台账表'
        Write-Host "[M0] Template 2 ListObject created on Sheet 4: $($lo.Name)"
    } catch {
        Write-Warning "[M0] Template 2 ListObject creation failed: $_"
    }

    # Conditional Formatting rules (3 rules)
    $cf1 = $t1.Range('E5:E22').FormatConditions.Add(1, 5, '5000') # xlCellValue=1, xlGreater=5
    $cf1.Font.Bold = $true
    $cf1.Font.Color = 0x0000C0
    $cf1.Interior.Color = 0xD8D8FF

    $cf2 = $t1.Range('F5:F22').FormatConditions.Add(1, 6, '0') # xlLess=6
    $cf2.Font.Color = 0x0050C0
    $cf2.Interior.Color = 0xCCFFFF

    $cf3 = $t1.Range('A5:H22').FormatConditions.Add(2, $null, '=$G5="异常"') # xlExpression=2
    $cf3.Interior.Color = 0xE0E0FF

    # Data Validation rules (4 rules)
    $dv1 = $t1.Range('G5:G22').Validation
    $dv1.Delete()
    $dv1.Add(3, 1, 1, '已对账,未对账,异常,挂账') # xlValidateList=3
    $dv1.InputTitle = '对账状态'
    $dv1.InputMessage = '请从列表选择当前对账状态'
    $dv1.ErrorTitle = '无效状态'
    $dv1.ErrorMessage = '仅允许：已对账、未对账、异常、挂账'

    $dv2 = $t1.Range('C5:C22').Validation
    $dv2.Delete()
    $dv2.Add(3, 1, 1, '=字典!$A$2:$A$6')

    $dv3 = $t1.Range('E5:E22').Validation
    $dv3.Delete()
    $dv3.Add(2, 1, 1, '-1000000', '1000000') # xlValidateDecimal=2, xlBetween=1

    $dv4 = $t1.Range('H5:H22').Validation
    $dv4.Delete()
    $dv4.Add(7, 2, 1, '=LEN(H5)<=100') # xlValidateCustom=7, xlValidAlertWarning=2

    # Comment & Hyperlink on Sheet 1
    $t1c = $t1.Range('E5').AddComment("对账专员:`n主金额测试格")
    $t1c.Visible = $false
    [void]$t1.Hyperlinks.Add($t1.Range('A24'), '', '考勤表!A1', '切换到考勤表', '查看考勤表')

    $t1.Columns.Item(1).ColumnWidth = 12
    $t1.Columns.Item(2).ColumnWidth = 13
    $t1.Columns.Item(3).ColumnWidth = 11
    $t1.Columns.Item(4).ColumnWidth = 15
    $t1.Columns.Item(5).ColumnWidth = 14
    $t1.Columns.Item(6).ColumnWidth = 12
    $t1.Columns.Item(7).ColumnWidth = 11
    $t1.Columns.Item(8).ColumnWidth = 24
    $t1.Activate()
    try {
        try { $wps.ActiveWindow.Width = 1000; $wps.ActiveWindow.Height = 700 } catch {}
        $wps.ActiveWindow.SplitRow = 4
        $wps.ActiveWindow.SplitColumn = 0
        $wps.ActiveWindow.FreezePanes = $true
    } catch { Write-Warning "FreezePanes on t1: $_" }
    $t1.PageSetup.Orientation = 2
    $t1.PageSetup.PrintArea = '$A$1:$H$24'
    $t1.PageSetup.PrintTitleRows = '$1:$4'

    # Sheet 2: 考勤表 (Protected sheet with unlocked cells + dropdown + CF + merged headers)
    $t2.Range('A1:J1').Merge()
    $t2.Range('A1').Value2 = '2026年12月部门考勤汇总（保护表验证）'
    $t2.Range('A1').Font.Name = '微软雅黑'; $t2.Range('A1').Font.Size = 13; $t2.Range('A1').Font.Bold = $true
    $t2.Range('A1').HorizontalAlignment = -4108
    $t2.Range('D2:H2').Merge()
    $t2.Range('D2').Value2 = '工作日打卡状态'
    $t2.Range('D2').HorizontalAlignment = -4108
    $t2.Range('D2:H2').Interior.Color = 0xE2EFDA
    $ah = @('工号', '姓名', '部门', '周一', '周二', '周三', '周四', '周五', '出勤天数', '说明')
    for ($c = 0; $c -lt $ah.Count; $c++) {
        $t2.Cells.Item(3, $c + 1).Value2 = $ah[$c]
        $t2.Cells.Item(3, $c + 1).Font.Bold = $true
        $t2.Cells.Item(3, $c + 1).HorizontalAlignment = -4108
    }
    $emps = @('张三', '李四', '王五', '赵六', '钱七', '孙八', '周九', '吴十')
    $marks = @('出勤', '出勤', '出差', '加班', '缺勤', '请假')
    for ($i = 0; $i -lt $emps.Count; $i++) {
        $r = 4 + $i
        $t2.Cells.Item($r, 1).Value2 = ('E{0:D3}' -f ($i + 1))
        $t2.Cells.Item($r, 2).Value2 = $emps[$i]
        $t2.Cells.Item($r, 3).Value2 = $depts[$i % $depts.Count]
        for ($d = 0; $d -lt 5; $d++) {
            $t2.Cells.Item($r, 4 + $d).Value2 = $marks[($i + $d) % $marks.Count]
        }
        $t2.Cells.Item($r, 9).Formula = "=COUNTIF(D$r`:H$r,`"出勤`")+COUNTIF(D$r`:H$r,`"出差`")+COUNTIF(D$r`:H$r,`"加班`")"
        if ($i -eq 0) { $t2.Cells.Item($r, 10).Value2 = '全勤' }
    }
    $t2.Range('A12').Value2 = '合计出勤人天'
    $t2.Range('I12').Formula = '=SUM(I4:I11)'
    $t2.Range('I12').Font.Bold = $true
    Set-RangeBorders $t2.Range('A3:J12') 0x999999

    $dvAtt = $t2.Range('D4:H11').Validation
    $dvAtt.Delete()
    $dvAtt.Add(3, 1, 1, '出勤,请假,出差,加班,缺勤')

    $cfAtt = $t2.Range('D4:H11').FormatConditions.Add(1, 3, '"缺勤"') # xlEqual=3
    $cfAtt.Font.Color = 0x0000FF
    $cfAtt.Font.Bold = $true
    $cfAtt.Interior.Color = 0xCCCCFF

    # Unlock editable range D4:H11 and J4:J11, protect Sheet 2 with legacy password "1234"
    $t2.Range('D4:H11').Locked = $false
    $t2.Range('J4:J11').Locked = $false
    $t2.Protect('1234', $true, $true, $true)

    $t1.Activate()
    $wb2.Application.CalculateFull()
    $out2 = Join-Path $OutDir 'wps_recon_attendance.xls'
    if (Test-Path -LiteralPath $out2) { Remove-Item -LiteralPath $out2 -Force }
    $wb2.SaveAs($out2, 56) # xlExcel8
    $wb2.Close($false)
    Write-Host "[M0] Saved $out2"
} finally {
    Stop-IsolatedWps $ctx
    if (Test-Path -LiteralPath $sealPng) { Remove-Item -LiteralPath $sealPng -Force -ErrorAction SilentlyContinue }
}
