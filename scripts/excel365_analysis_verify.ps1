# Synthetic native Excel feature check. No sign-in or workbook upload. Use -OnlineImage to
# explicitly permit Excel to download the public test PNG. Exit 1 means the oracle did not pass.
param([switch]$OnlineImage)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '../crates/core/src/office_instance.ps1')
$x = $null
$book = $null
$failures = [Collections.Generic.List[string]]::new()
$fixture = Join-Path ([IO.Path]::GetTempPath()) ("cellan-365-" + [Guid]::NewGuid().ToString('N') + ".xlsx")
$beforeFixture = $env:CELLAN_TEST_365_FIXTURE
$beforeImage = $env:CELLAN_TEST_365_IMAGE
try {
    $env:CELLAN_TEST_365_FIXTURE = $fixture
    $env:CELLAN_TEST_365_IMAGE = if ($OnlineImage) { '1' } else { '0' }
    Push-Location (Join-Path $PSScriptRoot '..')
    try {
        & (Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe') test --offline -q -p sheetcore --test external_pivot write_excel365_acceptance_workbook
        if ($LASTEXITCODE -ne 0) { throw 'CELLAN fixture generation failed' }
    } finally { Pop-Location }
    $x = New-PrivateOfficeInstance 'Excel.Application'
    $x.Visible = $false
    $x.DisplayAlerts = $false
    $x.AutomationSecurity = 3
    $x.EnableEvents = $false
    $book = $x.Workbooks.Open($fixture,0,$true)
    $s = $book.Worksheets.Item(1)
    # Editing an input forces a different result from the CELLAN-written formula caches.
    $s.Range('C1') = 17
    $product = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Office\ClickToRun\Configuration' -ErrorAction SilentlyContinue).ProductReleaseIds
    Write-Output "Excel $($x.Version) build $($x.Build), product $product"
    $x.CalculateFull()
    if ($s.Range('E1').Text -eq 'A' -and $s.Range('F1').Value2 -eq 37 -and
        $s.Range('E2').Text -eq 'B' -and $s.Range('F2').Value2 -eq 70) { Write-Output 'GROUPBY PASS (A=37, B=70)' }
    else { $failures.Add("GROUPBY $($s.Range('E1').Text)") }
    if ($s.Range('F6').Text -eq 'X' -and $s.Range('G6').Text -eq 'Y' -and
        $s.Range('E7').Text -eq 'A' -and $s.Range('F7').Value2 -eq 17 -and $s.Range('G7').Value2 -eq 20 -and
        $s.Range('E8').Text -eq 'B' -and $s.Range('F8').Value2 -eq 30 -and $s.Range('G8').Value2 -eq 40) {
        Write-Output 'PIVOTBY PASS (A=17/20, B=30/40)'
    } else { $failures.Add("PIVOTBY $($s.Range('E6').Text)") }
    if ($OnlineImage) {
        $s.Range('F12').Formula2 = '=TYPE(E12)'
        $x.CalculateFull()
        $deadline = [DateTime]::UtcNow.AddSeconds(45)
        while ($s.Range('F12').Value2 -ne 128 -and $s.Range('E12').Text -notin @('#NAME?','#BLOCKED!','#CONNECT!') -and
            [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 500; $x.Calculate() }
        if ($s.Range('F12').Value2 -eq 128) { Write-Output 'IMAGE PASS (online rich value)' }
        else { $failures.Add("IMAGE $($s.Range('E12').Text), TYPE=$($s.Range('F12').Value2)") }
    }
    if ($failures.Count) { throw ($failures -join ', ') }
} finally {
    if ($book) { $book.Close($false) }
    if ($x) { $x.Quit() }
    $env:CELLAN_TEST_365_FIXTURE = $beforeFixture
    $env:CELLAN_TEST_365_IMAGE = $beforeImage
    if ([IO.File]::Exists($fixture)) { [IO.File]::Delete($fixture) }
}
