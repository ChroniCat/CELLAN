param([Parameter(Mandatory=$true)][string]$OutputDirectory,[string]$InputWorkbook)
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath($OutputDirectory)
[IO.Directory]::CreateDirectory($root)|Out-Null
$dll=& (Join-Path $PSScriptRoot 'install.ps1') -BuildOnly (Join-Path $root 'addin')
[void][Reflection.Assembly]::LoadFrom($dll)
$app=New-Object -ComObject Excel.Application
if($app.Workbooks.Count -ne 0){throw 'Existing workbooks in Excel COM instance; stopping.'}
$wb=$null
$add=New-Object Cellan.ExcelTools.MultiSelect
function Check([bool]$condition,[string]$message) {if(!$condition){throw $message}}
try{
    $app.Visible=$false
    $app.DisplayAlerts=$false
    $app.AutomationSecurity=3
    if($InputWorkbook){
        $wb=$app.Workbooks.Open([IO.Path]::GetFullPath($InputWorkbook),0,$true)
        $sheet=$wb.Worksheets.Item(1)
        $target=$sheet.Range('A2')
    }else{
    $wb=$app.Workbooks.Add()
    $sheet=$wb.Worksheets.Item(1)
    $sheet.Name="Options'2026"
    $target=$sheet.Range('A2')
    $other=$sheet.Range('B2')
    $src=$sheet.Range('D1:D3')
    $sheet.Range('D1').Value2='Red'
    $sheet.Range('D2').Value2='Blue'
    $sheet.Range('D3').Value2='Part; A'
    $target.Validation.Add(3,1,1,'=$D$1:$D$3')
    $other.Validation.Add(3,1,1,'=$D$1:$D$3')
    $ref="='Options''2026'!"+'$A$2:$A$8'
    $sheet.Names.Add('_CELLAN_MultiSelect_1',$ref,$false)|Out-Null
    $sheet.Range('F1').Value2="D1:D3"
    foreach($loc in @('E2','G4')) {
        $sheet.Range($loc).Validation.Add(3,1,1,'=INDIRECT($F$1)')
        $local="='Options''2026'!"+$sheet.Range($loc).Address
        $sheet.Names.Add(('_CELLAN_MultiSelect_'+$(if($loc -eq 'E2'){2}else{3})),$local,$false)|Out-Null
    }
    $target.Value2='Red'
    }
    $path=Join-Path $root ('multi-'+[Guid]::NewGuid().ToString('N')+'.xlsx')
    $wb.SaveAs($path,51)
    $wb.Close($false)
    $wb=$app.Workbooks.Open($path,0,$false)
    $sheet=$wb.Worksheets.Item(1)
    $target=$sheet.Range('A2')
    $target.Select()
    # Ordinary Excel validates one list member and rejects their joined string.
    $target.Value2='Red; Blue'
    Check (!$target.Validation.Value) 'Native list unexpectedly validated a combined value'
    $target.Value2='Red'
    Check ($target.Validation.Value) 'Native validation source failed'
    $add.Connect($app)
    $target.Value2='Blue'
    Check ($target.Value2 -ceq 'Red; Blue') ('Second choice: '+$target.Value2)
    $target.Value2='Part; A'
    Check ($target.Value2 -ceq 'Red; Blue; Part\; A') 'Literal semicolon lost'
    $target.Value2='Red'
    Check ($target.Value2 -ceq 'Blue; Part\; A') 'Repeat choice did not toggle'
    $add.UndoChoice($null)
    Check ($target.Value2 -ceq 'Red; Blue; Part\; A') 'Undo did not restore prior selections'
    $sheet.Range('B2').Select()
    $sheet.Range('B2').Value2='Blue'
    $sheet.Range('B2').Value2='Red'
    Check ($sheet.Range('B2').Value2 -ceq 'Red') 'Unmarked validation was modified'
    foreach($loc in @('E2','G4')) {
        $dynamic=$sheet.Range($loc)
        $dynamic.Select()
        $dynamic.Value2='Red'
        $dynamic.Value2='Blue'
        Check ($dynamic.Value2 -ceq 'Red; Blue') ('INDIRECT / multi-area choice failed at '+$loc)
    }
    $target.Locked=$false
    $sheet.Protect('private-probe')
    $target.Select()
    $target.Value2='Blue'
    Check ($target.Value2 -ceq 'Red; Part\; A') 'Editable cell on protected sheet failed'
    $add.UndoChoice($null)
    $sheet.Unprotect('private-probe')
    $wb.Save()
    $wb.Close($false)
    $wb=$app.Workbooks.Open($path,0,$true)
    $target=$wb.Worksheets.Item(1).Range('A2')
    $target.Select()
    Check ($target.Value2 -ceq 'Red; Blue; Part\; A') 'Combined value changed on native Save As'
    $target.Value2='Red'
    Check ($target.Value2 -ceq 'Blue; Part\; A') 'Hidden range marker was lost on native Save As'
    Write-Output ("PASS Excel "+$app.Version+" build "+$app.Build+"; "+$path)
}finally{
    $add.Disconnect()
    if($wb){$wb.Close($false)}
    $app.Quit()
}
