param([Parameter(Mandatory=$true)][string]$Path, [ValidateSet('Excel.Application','Ket.Application')][string]$Provider='Excel.Application')
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot '../../src/office_instance.ps1')
$x=$null
$book=$null
function Assert-Equal($expected,$actual,$at) {
    if ([string]$expected -cne [string]$actual) { throw "$at expected [$expected], got [$actual]" }
}
function Choices($cell) {
    $name=$cell.Validation.Formula1.TrimStart('=')
    $range=$book.Names.Item($name).RefersToRange
    foreach ($value in $range.Value2) { [string]$value }
}
function Select-Choice($cell,$option) {
    if (@(Choices $cell) -cnotcontains $option) { throw "Option [$option] missing for $($cell.Address()): $(@(Choices $cell) -join ', ')" }
    $cell.Value2=$option
    $x.Calculate()
    Assert-Equal 'True' $cell.Validation.Value "$($cell.Address()) validity"
}
try {
    $x=New-PrivateOfficeInstance $Provider
    $x.DisplayAlerts=$false
    $x.Visible=$false
    $x.EnableEvents=$false
    $x.AutomationSecurity=3
    $book=$x.Workbooks.Open($Path,0,$false)
    $x.CalculateFull()
    $s=$book.Worksheets.Item("Input's")
    $b=$s.Range('B1')
    Assert-Equal 'True' $b.Validation.Value 'original selection'
    Select-Choice $b 'Red; Redish'
    Select-Choice $b 'Redish'
    Select-Choice $b 'Redish; red'
    Select-Choice $b 'red'
    Select-Choice $b 'red; *?'
    Select-Choice $b '*?'
    Select-Choice $b '*?; Part\; A\\B'
    Select-Choice $b 'Part\; A\\B'
    Select-Choice $b 'Part\; A\\B; %p|'
    Assert-Equal 'One' $s.Range('B2').Value2 'independent cell'
    Select-Choice $s.Range('B2') 'One; Two'
    Select-Choice $s.Range('C1') 'A'
    Select-Choice $s.Range('C1') 'A; C'
    Select-Choice $s.Range('D1') 'Redish'
    Select-Choice $s.Range('F1') 'One'
    Select-Choice $s.Range('G1') 'Redish'
    Select-Choice $s.Range('G1') 'Redish; Two'
    Select-Choice $s.Range('H1') 'Three'
    Select-Choice $book.Worksheets.Item('Source').Range('D1') 'Two'
    $s.Range('A1').Value2='MissingSource'
    $b.Value2='Bogus'
    $x.Calculate()
    Assert-Equal 'False' $b.Validation.Value 'invalid empty source'
    $s.Range('A1').Value2='North'

    $b.Value2='Unlisted'
    $x.Calculate()
    Assert-Equal 'False' $b.Validation.Value 'invalid input'
    $b.ClearContents()
    $x.Calculate()
    Assert-Equal 'True' $b.Validation.Value 'cleared cell'
    $s.Range('A1').Value2='South'
    $x.Calculate()
    Select-Choice $b 'Three'
    $book.Worksheets.Item('Source').Range('B3').Value2='New'
    $x.Calculate()
    Select-Choice $b 'New'
    $book.Save()
    $book.Close($false)
    $book=$x.Workbooks.Open($Path,0,$false)
    $x.CalculateFull()
    $b=$book.Worksheets.Item("Input's").Range('B1')
    Assert-Equal 'New' $b.Value2 'reopen'
    Select-Choice $b 'New; Two'
    Write-Output 'Embedded-free Excel list choices, live source change, strict validation, independent cells and reopen passed.'
} finally {
    if($book){$book.Close($false)}
    if($x){$x.Quit()}
}
