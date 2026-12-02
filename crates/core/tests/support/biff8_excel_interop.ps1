param([Parameter(Mandatory)][string]$WorkbookPath, [Parameter(Mandatory)][string]$ExpectedPath)
$ErrorActionPreference = 'Stop'
$expected = [IO.File]::ReadAllText($ExpectedPath) | ConvertFrom-Json
function Check($condition, [string]$message) {
    if (-not $condition) { throw $message }
}
function Check-Font($cell, $offset, $bold) {
    $font = $cell.Characters($offset,1).Font
    $addr = $cell.Address()
    Check ($font.Name -eq 'Arial') "$addr character $offset font $($font.Name)"
    if ($bold) {
        Check ($font.Bold -and -not $font.Italic -and $font.Size -eq 12 -and
            $font.Color -eq 255 -and $font.Underline -eq -4142) "$addr character $offset red bold font"
    } else {
        Check ($font.Italic -and -not $font.Bold -and $font.Size -eq 14 -and
            $font.Color -eq 16711680 -and $font.Underline -eq 2) "$addr character $offset blue italic font"
    }
}
Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public static class ExcelWindow { [DllImport("user32")] public static extern uint GetWindowThreadProcessId(System.IntPtr hwnd,out uint id); }'
$existing = @(Get-Process EXCEL -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
function WorkbookHash {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return [Convert]::ToBase64String($sha.ComputeHash([IO.File]::ReadAllBytes($WorkbookPath))) }
    finally { $sha.Dispose() }
}
$before = WorkbookHash
$excel = $null
$book = $null
$owns = $false
try {
    $excel = New-Object -ComObject Excel.Application
    [uint32]$excelProcess = 0
    [void][ExcelWindow]::GetWindowThreadProcessId([IntPtr]::new($excel.Hwnd),[ref]$excelProcess)
    Check ($excelProcess -gt 0 -and $existing -notcontains $excelProcess) 'Refusing to use an existing Excel process'
    $owns = $true
    $excel.Visible = $false
    $excel.DisplayAlerts = $false
    $excel.AutomationSecurity = 3
    $excel.EnableEvents = $false
    $excel.AskToUpdateLinks = $false
    Check ($excel.Workbooks.Count -eq 0) 'Private Excel instance must start empty'
    $WorkbookPath = (Get-Item -LiteralPath $WorkbookPath).FullName
    # Workbooks.Open defaults to xlNormalLoad. The object model does not try recovery.
    $book = $excel.Workbooks.Open($WorkbookPath,0,$true)
    Check ($book.ReadOnly -and $book.FileFormat -eq 56 -and $book.Worksheets.Count -eq 2) 'Expected a read-only BIFF8 workbook'
    $count = 0
    foreach ($sheet in $book.Worksheets) { $count += $sheet.Comments.Count }
    Check ($count -eq $expected.notes.Count) "Expected $($expected.notes.Count) notes, found $count"
    foreach ($note in $expected.notes) {
        $cell = $book.Worksheets.Item([string]$note.sheet).Range([string]$note.addr)
        $comment = $cell.Comment
        Check ($null -ne $comment -and $comment.Author -ceq $note.author) "Missing note or wrong author at $($note.addr)"
        Check (([string]$comment.Text()).Replace("`r`n","`n").Replace("`r","`n") -ceq $note.text) "Note text at $($note.addr)"
        $shape = $comment.Shape
        Check ($shape.Type -eq 4 -and $shape.Width -gt 0 -and $shape.Height -gt 0) "Note shape at $($note.addr)"
        if ($note.addr -eq 'IV65536') {
            Check ($null -eq $cell.Value2 -and $shape.TopLeftCell.Row -ge 65528 -and
                $shape.TopLeftCell.Column -ge 250) 'Last-cell note is misplaced or changed the cell value'
        }
    }
    $sheet = $book.Worksheets.Item('Ledger')
    for ($i=0; $i -lt 4; $i++) {
        Check ($sheet.Cells.Item(1, $i+1).Value2 -ceq $expected.values[$i]) "Ledger row 1 column $($i+1) text"
    }
    Check-Font $sheet.Range('A1') 1 $true
    Check-Font $sheet.Range('A1') 6 $false
    Check-Font $sheet.Range('B1') 1 $false
    Check-Font $sheet.Range('B1') 6 $true
    $plain = $sheet.Range('C1')
    Check (-not $plain.Font.Bold -and -not $plain.Font.Italic) 'Plain duplicate inherited rich formatting'
    Check-Font $sheet.Range('D1') 1 $true
    Check-Font $sheet.Range('D1') 4302 $false
    # Excel uses the cell XF before the first formatting run and the workbook's
    # Normal font for the plain suffix. A styled run with no color uses Automatic.
    foreach ($addr in @("A2","B2")) {
        $cell = $sheet.Range($addr)
        $prefix = $cell.Characters(1,1).Font
        Check ($prefix.Name -eq 'Arial' -and $prefix.Size -eq 14 -and $prefix.Bold -and
            $prefix.Italic -and $prefix.Color -eq 32768) "$addr lost cell font on prefix"
        $run = $cell.Characters(2,1).Font
        Check ($run.Name -eq $plain.Font.Name -and $run.Size -eq $plain.Font.Size -and
            -not $run.Bold) "$addr local run inherited the cell font"
        if ($addr -eq "A2") {
            Check (-not $run.Italic -and $run.Color -eq 255) "$addr red-only run"
        } else {
            Check ($run.Italic -and $run.ColorIndex -eq -4105) "$addr italic-only run with automatic color"
        }
        $tail = $cell.Characters(3,1).Font
        Check ($tail.Name -eq $plain.Font.Name -and $tail.Size -eq $plain.Font.Size -and
            $tail.Color -eq $plain.Font.Color -and $tail.ColorIndex -eq $plain.Font.ColorIndex -and
            -not $tail.Bold -and -not $tail.Italic) "$addr plain suffix"
    }
    Write-Output "Excel $($excel.Version) build $($excel.Build) opened BIFF8 read-only and verified $count cell notes and the character fonts."
} finally {
    try { if ($null -ne $book) { $book.Close($false) } }
    finally { if ($owns) { $excel.Quit() } }
}
Check ((WorkbookHash) -eq $before) 'Read-only inspection changed the file'
