param([string]$WorkbookPath, [string]$Scenario)
$ErrorActionPreference = 'Stop'
function Check($condition, $detail) {
    if (-not $condition) { throw "$Scenario - $detail" }
}
$kanji = [string][char]0x65e5 + [char]0x672c
$ni = [string][char]0x306b
$hon = [string][char]0x307b + [char]0x3093
function CheckCell($cell, $kind) {
    Check ($cell.Value2 -ceq $kanji) "wrong text at $($cell.Address())"
    $first = $cell.Characters(1, 1).Font
    $second = $cell.Characters(2, 1).Font
    Check ($first.Underline -eq -4142) "unexpected underline on first character"
    $underline = switch ($kind) { 'DoubleUnderline' { -4119 } 'EditedDouble' { -4119 } 'InlineRich' { 2 } default { -4142 } }
    Check ($second.Underline -eq $underline) "second character underline at $($cell.Address())"
    Check ([bool]$second.Bold -eq ($kind -in @('StyledPhonetic','EditedDouble'))) "bold range"
    if ($kind -eq 'EditedDouble') {
        Check ($first.Bold -and -not $first.Italic -and -not $first.Strikethrough) 'neighboring font'
        Check ($second.Italic -and $second.Strikethrough) 'edited italic and strikethrough flags'
    }
    if ($kind -in @('Phonetic', 'StyledPhonetic')) {
        Check ($cell.Phonetics.Count -eq 2) 'expected two pronunciation guides'
        $a = $cell.Phonetics.Item(1)
        $b = $cell.Phonetics.Item(2)
        Check ($a.Start -eq 1 -and $a.Length -eq 1 -and $a.Text -ceq $ni) 'guide on first character'
        Check ($b.Start -eq 2 -and $b.Length -eq 1 -and $b.Text -ceq $hon) 'guide on second character'
    } else {
        Check ($cell.Phonetics.Count -eq 0) 'unexpected pronunciation guide'
    }
}
Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public static class RichExcelWindow { [DllImport("user32")] public static extern uint GetWindowThreadProcessId(System.IntPtr hwnd, out uint id); }'
$existing = @(Get-Process EXCEL -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
$excel = $null
$book = $null
$owns = $false
try {
    $excel = New-Object -ComObject Excel.Application
    [uint32]$excelProcess = 0
    [void][RichExcelWindow]::GetWindowThreadProcessId([IntPtr]::new($excel.Hwnd), [ref]$excelProcess)
    Check ($excelProcess -gt 0 -and $existing -notcontains $excelProcess) 'expected a private Excel process'
    $owns = $true
    $excel.Visible = $false
    $excel.DisplayAlerts = $false
    $excel.AutomationSecurity = 3
    $excel.EnableEvents = $false
    $book = $excel.Workbooks.Open((Get-Item -LiteralPath $WorkbookPath).FullName, 0, $true)
    Check ($book.ReadOnly -and $book.FileFormat -eq 56 -and -not $book.RepairMode) 'expected ordinary read-only .xls open'
    $sheet = $book.Worksheets.Item(1)
    if ($Scenario -eq 'Combined') {
        $kinds = @('DoubleUnderline', 'InlineRich', 'Phonetic', 'Plain')
        foreach ($row in @(1, 2, 3, 4, 33, 34, 35, 36, 77, 78, 79, 80)) {
            CheckCell $sheet.Cells.Item($row, 1) $kinds[($row-1) % 4]
        }
        CheckCell $book.Worksheets.Item('Import0').Range('A1') 'Plain'
        CheckCell $book.Worksheets.Item('Import1').Range('A1') 'DoubleUnderline'
        CheckCell $book.Worksheets.Item('Import2').Range('A1') 'Phonetic'
        CheckCell $book.Worksheets.Item('Import2').Range('B1') 'DoubleUnderline'
    } elseif ($Scenario -in @('StyledPhonetic','EditedDouble')) {
        CheckCell $sheet.Range('A1') $Scenario
    } else {
        CheckCell $sheet.Range('C5') $Scenario
        Check ([Math]::Abs($sheet.Range('D5').Value2 - [Math]::PI) -lt 1e-13) 'moved numeric value'
    }
    Write-Output "Desktop Excel $($excel.Version) verified $Scenario character formatting and ranges."
} finally {
    if ($null -ne $book) { $book.Close($false) }
    if ($owns) { $excel.Quit() }
}
