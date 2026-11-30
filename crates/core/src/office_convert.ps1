$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$request = [Console]::In.ReadToEnd() | ConvertFrom-Json
$stage = '启动本机办公软件'
$app = $null
$book = $null
$check = $null
$blank = $null
$owned = $false
try {
    $provider = [string]$request.provider
    if ($request.fallbackProvider -and
        $null -eq [Type]::GetTypeFromProgID($provider) -and
        $null -ne [Type]::GetTypeFromProgID([string]$request.fallbackProvider)) {
        $provider = [string]$request.fallbackProvider
    }
    $app = New-PrivateOfficeInstance $provider
    $owned = $true
    $app.Visible = $false
    $app.DisplayAlerts = $false
    $app.EnableEvents = $false
    $app.AskToUpdateLinks = $false
    $app.AutomationSecurity = 3
    if ($app.AutomationSecurity -ne 3 -or $app.EnableEvents) { throw '无法禁用宏或事件' }
    # The first workbook sets the application's calculation mode.
    $blank = $app.Workbooks.Add()
    $app.Calculation = -4135
    $app.CalculateBeforeSave = $false
    $missing = [Type]::Missing
    $stage = '只读打开暂存副本'
    $book = $app.Workbooks.Open($request.source, 0, $true)
    if (([bool]$book.HasVBProject -ne [bool]$request.project) -or $book.Sheets.Count -ne $book.Worksheets.Count) {
        throw '需要纯工作表工作簿'
    }
    if ($book.Connections.Count -gt 0) { throw '工作簿含数据连接' }
    function ColToNum([string]$s) {
        $n = 0
        foreach ($ch in $s.ToCharArray()) { $n = $n * 26 + ([int]$ch - [int][char]'A' + 1) }
        $n
    }
    function Inventory($w) {
        $items = foreach ($sh in $w.Worksheets) {
            $codeName = if ($request.project) { [string]$sh.CodeName } else { "" }
            $comments = foreach ($item in $sh.Comments) {
                @([string]$item.Parent.Address(), [string]$item.Text()) -join '|'
            }
            $links = foreach ($item in $sh.Hyperlinks) {
                @([string]$item.Range.Address(), [string]$item.Address, [string]$item.SubAddress) -join '|'
            }
            $charts = foreach ($chart in $sh.ChartObjects()) {
                $series = foreach ($line in $chart.Chart.SeriesCollection()) { [string]$line.Formula }
                [pscustomobject]@{ kind=[int]$chart.Chart.ChartType; series=@($series) }
            }
            $rules = foreach ($rule in $sh.Cells.FormatConditions) {
                [pscustomobject]@{
                    type=[int]$rule.Type; range=[string]$rule.AppliesTo.Address()
                    formula=[string]$rule.Formula1; second=[string]$rule.Formula2
                }
            }
            $validation = try { $sh.Cells.SpecialCells(-4174) } catch { $null }
            $validationRanges = foreach ($area in $validation.Areas) {
                [pscustomobject]@{
                    range=[string]$area.Address(); type=[string]$area.Validation.Type
                    first=[string]$area.Validation.Formula1; second=[string]$area.Validation.Formula2
                }
            }
            $filters = if ($sh.AutoFilterMode) {
                foreach ($item in $sh.AutoFilter.Filters) {
                    if ($item.On) {
                        $second = try { $item.Criteria2 } catch { $null }
                        [pscustomobject]@{ on=$true; first=$item.Criteria1; second=$second; op=$item.Operator }
                    } else { $false }
                }
            }
            $pane = $null
            if ([int]$sh.Visible -eq -1) {
                $sh.Activate()
                $window = $w.Windows.Item(1)
                if ($window.FreezePanes) {
                    $sr = [int]$window.SplitRow
                    $sc = [int]$window.SplitColumn
                    try {
                        $pc = [int]$window.Panes.Count
                        if ($pc -ge 2) {
                            $vr = $window.Panes.Item(1).VisibleRange
                            $addr = if ($null -ne $vr) { [string]$vr.Address() } else { '' }
                            if ($addr -match '^\$([A-Z]+)\$(\d+)(?::\$([A-Z]+)\$(\d+))?$') {
                                $c1 = ColToNum $Matches[1]; $r1 = [int]$Matches[2]
                                $c2 = if ($Matches[3]) { ColToNum $Matches[3] } else { $c1 }
                                $r2 = if ($Matches[4]) { [int]$Matches[4] } else { $r1 }
                                $p1r = [int]$window.Panes.Item(1).ScrollRow
                                $p1c = [int]$window.Panes.Item(1).ScrollColumn
                                if ($pc -eq 4 -and $r2 -ge $p1r -and $c2 -ge $p1c) {
                                    $sr = $r2 - $p1r + 1
                                    $sc = $c2 - $p1c + 1
                                } elseif ($pc -eq 2) {
                                    $p2r = [int]$window.Panes.Item(2).ScrollRow
                                    $p2c = [int]$window.Panes.Item(2).ScrollColumn
                                    if ($p2r -gt $p1r -and $r2 -ge $p1r) {
                                        $sr = $r2 - $p1r + 1
                                        $sc = 0
                                    } elseif ($p2c -gt $p1c -and $c2 -ge $p1c) {
                                        $sr = 0
                                        $sc = $c2 - $p1c + 1
                                    }
                                }
                            }
                        }
                    } catch {}
                    $pane = @($sr, $sc)
                }
            }
            [pscustomobject]@{
                codeName=$codeName; sheet=[string]$sh.Name; hidden=[int]$sh.Visible
                charts=@($charts); shapes=[int]$sh.Shapes.Count; notes=@($comments); rules=@($rules)
                validations=@($validationRanges); hyperlinks=@($links); filter=[bool]$sh.AutoFilterMode
                filterCriteria=@($filters); freeze=$pane; tables=[int]$sh.ListObjects.Count
                pivots=[int]$sh.PivotTables().Count; protect=[bool]$sh.ProtectContents
            }
        }
        ConvertTo-Json -Depth 8 -Compress -InputObject @($items)
    }
    $stage = '读取工作表对象'
    $bookCodeName = if ($request.project) { [string]$book.CodeName } else { "" }
    $active = $book.ActiveSheet.Name
    foreach ($entry in $request.inheritedWidths) {
        $sheet = $book.Worksheets.Item([string]$entry[0])
        $cols = $sheet.Range([string]$entry[1]).EntireColumn
        if ($cols.Hidden -ne $false -or $cols.ColumnWidth -eq 0) {
            $cols.Hidden = $false
            $defaultWidth = [double]$sheet.StandardWidth
            if ($cols.ColumnWidth -ne $defaultWidth) {
                $cols.ColumnWidth = $defaultWidth
            }
        }
    }
    $before = Inventory $book
    $book.Worksheets.Item($active).Activate()
    $stage = '生成原生格式暂存件'
    $format = [int]$request.format
    if (-not $request.manual) { $app.Calculation = -4105 }
    $pw = [string]$request.password
    $book.SaveAs($request.target,$format,$pw)
    $book.Close($false)
    $book = $null
    $stage = '复开验证工作表与对象'
    if ($pw) {
        $check = $app.Workbooks.Open($request.target,0,$true,$missing,$pw)
    } else {
        $check = $app.Workbooks.Open($request.target,0,$true)
    }
    if (([bool]$check.HasVBProject -ne [bool]$request.project) -or ($request.project -and $bookCodeName -cne [string]$check.CodeName)) { throw "VBA project identity changed" }
    $after = Inventory $check
    if ($after -ne $before) { throw '工作表或对象属性改变' }
    $actual = [int]$check.FileFormat
    if ($actual -ne $format -and -not ($provider -eq 'Ket.Application' -and
          $format -in @(65521,65522) -and $actual -in @(56,17))) {
        throw '文件格式不匹配'
    }
    if ($request.echo) {
        $check.Worksheets.Item($active).Activate()
        $echoFormat = if ($request.project) {52} else {51}
        $check.SaveAs($request.echo,$echoFormat,'')
    }
    [Console]::Out.WriteLine('OK')
} catch {
    [Console]::Error.WriteLine("$stage 失败（$($_.Exception.HResult)）")
    exit 2
} finally {
    if ($owned) {
        if ($null -ne $check) { try {$check.Close($false)} catch {} }
        if ($null -ne $book) { try {$book.Close($false)} catch {} }
        if ($null -ne $blank) { try {$blank.Close($false)} catch {} }
        try {$app.Quit()} catch {}
    }
}
