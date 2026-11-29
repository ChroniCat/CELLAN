# Creates a synthetic Excel Data Model for the ignored desktop bridge acceptance test.
param([Parameter(Mandatory)][string]$OutputPath)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '../crates/core/src/office_instance.ps1')
$target = [IO.Path]::GetFullPath($OutputPath)
$flat = Join-Path ([IO.Path]::GetDirectoryName($target)) ([IO.Path]::GetFileNameWithoutExtension($target) + '-ole.xlsx')
if ([IO.File]::Exists($target) -or [IO.File]::Exists($flat)) { throw 'Choose a new fixture filename' }
$excel = $null
$book = $null
try {
    $excel = New-PrivateOfficeInstance 'Excel.Application'
    $excel.DisplayAlerts = $false
    $excel.EnableEvents = $false
    $excel.AutomationSecurity = 3
    $book = $excel.Workbooks.Add()
    $s = $book.Worksheets.Item(1)
    $s.Name = 'Data'
    $s.Range('A1') = 'Group'
    $s.Range('B1') = 'Amount'
    $s.Range('C1') = 'Date'
    $rows = @(@('East',10,'2024-01-01'),@('East',20,'2024-01-20'),@('West',30,'2024-03-01'))
    $s.Range('C2:C4').NumberFormat = 'yyyy-mm-dd'
    for ($i = 0; $i -lt $rows.Length; $i++) {
        $s.Cells.Item($i+2,1) = [string]$rows[$i][0]
        $s.Cells.Item($i+2,2) = [double]$rows[$i][1]
        $s.Cells.Item($i+2,3) = ([datetime]$rows[$i][2]).ToOADate()
    }
    $missing = [Type]::Missing
    $table = $s.ListObjects.Add(1,$s.Range('A1:C4'),$missing,1)
    $table.Name = 'Sales'
    $book.SaveAs($target,51)
    $null = $book.Connections.Add2('WorksheetConnection_Sales','','WORKSHEET;'+$target,'Sales',7,$true,$false)
    $sh = $book.Worksheets.Add()
    $sh.Name = 'Report'
    $pc = $book.PivotCaches().Create(2,$book.Model.DataModelConnection,6)
    $pt = $pc.CreatePivotTable($sh.Range('A3'),'SalesPivot')
    $pt.CubeFields.Item('[Sales].[Group]').Orientation = 1
    $m = $pt.CubeFields.GetMeasure('[Sales].[Amount]',-4157,'Sales Amount')
    $null = $pt.AddDataField($m)
    if (-not $pc.OLAP -or $sh.Range('B6').Value2 -ne 60) { throw 'Unexpected model output' }
    $book.Save()
    $book.Close($false)
    $book = $excel.Workbooks.Add()
    $sh = $book.Worksheets.Item(1)
    $sh.Name = 'Report'
    $connection = $book.Connections.Add2('LocalSales','','OLEDB;Provider=Microsoft.ACE.OLEDB.12.0;Data Source='+$target+';Extended Properties="Excel 12.0 Xml;HDR=YES"','SELECT [Group],[Amount] FROM [Data$]',2,$false,$false)
    $pc = $book.PivotCaches().Create(2,$connection,6)
    $pt = $pc.CreatePivotTable($sh.Range('A3'),'SalesPivot')
    $pt.PivotFields('Group').Orientation = 1
    $null = $pt.AddDataField($pt.PivotFields('Amount'),'Sales total',-4157)
    $sc = $book.SlicerCaches.Add2($pt,'Group')
    $null = $sc.Slicers.Add($sh)
    if ($pc.OLAP -or $sc.SlicerItems.Count -ne 2) { throw 'Unexpected relational slicer' }
    $book.SaveAs($flat,51)
    Write-Output $target
    Write-Output $flat
} finally {
    if ($book) { $book.Close($false) }
    if ($excel) { $excel.Quit() }
}
