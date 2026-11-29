# Runs in a private Excel instance after the user confirms data access.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$excel = $null
$book = $null
[Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
$inputJson = [Console]::In.ReadToEnd()
$config = if ($inputJson) { ConvertFrom-Json -InputObject $inputJson }
$password = [string]$config.password
try {
    $excel = New-PrivateOfficeInstance 'Excel.Application'
    $excel.Visible = $false
    $excel.AutomationSecurity = 3
    $excel.EnableEvents = $false
    $excel.DisplayAlerts = $false
    $excel.AskToUpdateLinks = $false
    if ($excel.AutomationSecurity -ne 3 -or $excel.EnableEvents) { throw 'Macro policy' }
    $miss = [Type]::Missing
    $book = $excel.Workbooks.Open($env:CELLAN_PIVOT_SOURCE, 0, $true, $miss, $password, '', $true,
        $miss, $miss, $false, $false, $miss, $false)
    $sheet = $book.Worksheets.Item($env:CELLAN_PIVOT_SHEET)
    $pt = $sheet.PivotTables($env:CELLAN_PIVOT_TABLE)
    $cache = $pt.PivotCache()
    $field = $env:CELLAN_PIVOT_FIELD
    switch ($env:CELLAN_PIVOT_OPERATION) {
        'Refresh' {
            if ($cache.OLAP -and $cache.WorkbookConnection.Type -eq 7) { $book.Model.Refresh() }
            if (-not $pt.RefreshTable()) { throw 'RefreshTable' }
        }
        'Layout' {
            $orientation = [int]$env:CELLAN_PIVOT_ORIENTATION
            if ($orientation -lt 0 -or $orientation -gt 4) { throw 'Orientation' }
            if ($cache.OLAP) { $item = $pt.CubeFields.Item($field) }
            else { $item = $pt.PivotFields($field) }
            $item.Orientation = $orientation
            if ($item.Orientation -ne $orientation) { throw 'Layout' }
        }
        'Drill' {
            $r = [int]$env:CELLAN_PIVOT_ROW
            $c = [int]$env:CELLAN_PIVOT_COL
            $body = $pt.DataBodyRange
            $cell = $sheet.Cells.Item($r, $c)
            if ($null -eq $body -or $r -lt $body.Row -or $c -lt $body.Column -or
                $r -ge ($body.Row + $body.Rows.Count) -or $c -ge ($body.Column + $body.Columns.Count)) { throw 'DataBodyRange' }
            $count = $book.Worksheets.Count
            if ($cache.OLAP) { $pt.PivotValueCell($r - $body.Row + 1, $c - $body.Column + 1).ShowDetail() }
            else { $cell.ShowDetail = $true }
            if ($book.Worksheets.Count -le $count) { throw 'ShowDetail' }
        }
        { $_ -in 'Slicer', 'Timeline' } {
            $type = if ($_ -eq 'Timeline') { 2 } else { 1 }
            $sc = $book.SlicerCaches.Add2($pt, $field, $miss, $type)
            $level = if ($sc.OLAP -and $type -eq 1) { $sc.SlicerCacheLevels.Item(1).Name } else { $miss }
            $null = $sc.Slicers.Add($sheet, $level)
            if ($sc.Slicers.Count -lt 1) { throw 'Slicer' }
        }
        'Filter' {
            $sc = $book.SlicerCaches.Item([string]$config.control)
            if (-not @($sc.PivotTables | ForEach-Object { $_.Name }).Contains($pt.Name)) { throw 'Slicer target' }
            if ($sc.SlicerCacheType -eq 2) {
                if (-not $config.start -and -not $config.end) { $sc.ClearDateFilter() }
                else {
                    $culture = [System.Globalization.CultureInfo]::InvariantCulture
                    $from = [DateTime]::ParseExact($config.start,'yyyy-MM-dd',$culture)
                    $to = [DateTime]::ParseExact($config.end,'yyyy-MM-dd',$culture)
                    if ($from -gt $to) { throw 'Date range' }
                    $sc.TimelineState.SetFilterDateRange($from,$to)
                }
            } elseif (@($config.members).Count -eq 0) { $sc.ClearManualFilter() }
            elseif ($sc.OLAP) { $sc.VisibleSlicerItemsList = [object[]]@($config.members) }
            else {
                $wanted = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
                $found = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
                foreach ($id in $config.members) { $null = $wanted.Add([string]$id) }
                $selection = @{}
                foreach ($member in $sc.SlicerItems) {
                    $labels = @($member.Name, $member.Caption, $member.SourceNameStandard, $member.SourceName)
                    if ($member.SourceNameStandard -eq '(blank)') { $labels += '' }
                    $date = [DateTime]::MinValue
                    if ([DateTime]::TryParse($member.SourceNameStandard,[cultureinfo]::GetCultureInfo('en-US'),
                        [Globalization.DateTimeStyles]::None,[ref]$date)) {
                        $labels += $date.ToString("yyyy-MM-ddTHH:mm:ss",[cultureinfo]::InvariantCulture)
                    }
                    $selected = $false
                    foreach ($label in $labels) {
                        if ($wanted.Contains([string]$label)) { $selected = $true; $null = $found.Add([string]$label) }
                    }
                    $selection[$member.Name] = $selected
                }
                if ($found.Count -ne $wanted.Count) { throw 'Slicer member is absent from the source' }
                $sc.ClearManualFilter()
                foreach ($member in $sc.SlicerItems) { $member.Selected = $selection[$member.Name] }
            }
        }
        'Chart' {
            $sheet.Activate()
            $pt.TableRange1.Select()
            $shape = $sheet.Shapes.AddChart2(-1, 51)
            $shape.Chart.SetSourceData($pt.TableRange1)
            if ($shape.Chart.PivotLayout.PivotTable.Name -ne $pt.Name) { throw 'PivotChart' }
        }
        default { throw 'Operation' }
    }
    $excel.CalculateUntilAsyncQueriesDone()
    $book.SaveAs($env:CELLAN_PIVOT_RESULT, $book.FileFormat, $password)
    exit 0
} catch {
    [Console]::Out.WriteLine(('Excel HRESULT 0x{0:X8}' -f $_.Exception.HResult))
    exit 1
} finally {
    if ($null -ne $book) { $book.Close($false) }
    if ($null -ne $excel) { $excel.Quit() }
}
