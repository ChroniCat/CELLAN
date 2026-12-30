# Run in a fresh, dedicated PowerShell only. Synthetic workbook in memory.
[CmdletBinding()]
param([ValidateSet(180,181)][int]$Case)
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$dir=Join-Path (Resolve-Path -LiteralPath .) ('target/m5/office-multiselect-'+[Guid]::NewGuid().ToString('N'))
$dll=& .\tools\excel-multiselect\install.ps1 -BuildOnly $dir
[void][Reflection.Assembly]::LoadFrom($dll)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class OwnExcelPid {
 [DllImport("user32.dll")]
 public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out int id);
}
"@
$prior=@(Get-Process -Name EXCEL -ErrorAction SilentlyContinue|ForEach-Object {$_.Id})
$x=New-Object -ComObject Excel.Application
$officePid=0
[void][OwnExcelPid]::GetWindowThreadProcessId([IntPtr]$x.Hwnd,[ref]$officePid)
if (!$officePid -or $prior -contains $officePid -or $x.Workbooks.Count -ne 0){throw 'Requires new empty Excel'}
$add=$null
$wb=$null
try {
 $x.Visible=$false
 $x.DisplayAlerts=$false
 $x.AutomationSecurity=3
 $wb=$x.Workbooks.Add()
 $sh=$wb.Worksheets.Item(1)
 $sh.Name='Options'
 Write-Output "Excel $($x.Version) $($x.Build) fresh process, synthetic sheet, candidate addin in memory"
 $cell=$sh.Range('A2')
 $sh.Names.Add('_CELLAN_MultiSelect_1','=Options!$A$2',$false)|Out-Null
 $cell.Validation.Add(3,1,1,'=$D$1:$D$163')
 $opts=@(1..163|ForEach-Object { ('Item{0:D3}' -f $_)+('z'*193) })
 for($n=0;$n -lt $opts.Count;$n++){$sh.Range('D'+($n+1)).Value2=$opts[$n]}
 $cell.Select() | Out-Null
 $add=New-Object Cellan.ExcelTools.MultiSelect

 if (!$Case -or $Case -eq 180) {
   $first=$opts[0..160] -join '; '
   $cell.Value2=$first
   $add.Connect($x)
   $cell.Value2=$opts[161]
   $limit=$opts[0..161] -join '; '
   if ($cell.Value2 -cne $limit -or $limit.Length -ne 32722) {throw 'Valid append failed'}
   for ($i=0;$i -lt 2;$i++) {
     $x.StatusBar=$false
     $cell.Value2=$opts[162]
     if ($cell.Value2 -cne $limit -or [string]$x.StatusBar -notlike '*CELLAN*') {throw 'Rejected append lost selections or warning'}
   }
   $add.UndoChoice($null)
   if ($cell.Value2 -cne $first) {throw 'Rejected append displaced valid undo'}
   $add.Disconnect()
   # Exercise the exact UTF-16 limit and a second rejected append after it.
   $tail=$opts[161]+('x'*45)
   $sh.Range('D162').Value2=$tail
   $add.Connect($x)
   Write-Output "Boundary active=$($x.ActiveCell.Address()) old=$($cell.Value2.Length) expected=$($first.Length) inputLength=$($tail.Length) row162=$($sh.Range('D162').Value2.Length)"
   $x.StatusBar=$false
   $cell.Value2=$tail
   $exact=$first+'; '+$tail
   Write-Output "Expected=$($exact.Length) received=$($cell.Value2.Length) prefix='$($cell.PrefixCharacter)' HasFormula=$($cell.HasFormula) prior=$($cell.Value2.StartsWith($first)) status=$($x.StatusBar)"
   if ($exact.Length -ne 32767 -or $cell.Value2 -cne $exact){throw 'Exact limit truncated'}
   $cell.Value2=$opts[162]
   if ($cell.Value2 -cne $exact){throw 'Exact boundary restore truncated'}
   $add.UndoChoice($null)
   if ($cell.Value2 -cne $first){throw 'Exact boundary undo failed'}
   $add.Disconnect()
   foreach ($leader in @('001', '=01')) {
     $firstOption=$leader+$opts[0].Substring(3)
     $sh.Range('D1').Value2="'"+$firstOption
     $seed=$leader+$first.Substring(3)
     $cell.Value2="'"+$seed
     $add.Connect($x)
     $cell.Value2=$tail
     if($cell.HasFormula){ throw 'A label became a formula' }
     $want=if($leader -eq '001'){$seed+'; '+$tail}else{$seed}
     if($cell.Value2 -cne $want){throw 'Leading digits or formula-like label not protected'}
     $add.UndoChoice($null)
     if($cell.Value2 -cne $seed){throw 'Failed to restore the original labels'}
     $add.Disconnect()
   }
   Write-Output '180 ok. Lengths 32520 -> 32722 -> 32722 -> 32722 -> 32520 and 32520 -> 32767 -> 32767 -> 32520.'
 }
 if (!$Case -or $Case -eq 181) {
 $sh.Range('D1').Value2='Red'
 $sh.Range('D2').Value2='Blue'
 $write=$add.GetType().GetMethod('Write',([Reflection.BindingFlags]'Instance,NonPublic'))
 foreach($isForm in @($false,$true)) {
  if ($isForm){$cell.Formula='=D1'}else{$cell.Value2='Red'}
  $add.Connect($x)
  $before=$cell.Value2
  $formula=$cell.HasFormula

   $denied=$false
   try { $null=$write.Invoke($add,[Object[]]@($cell,$before,'Red; Blue')) }
   catch { if ($_.Exception.GetBaseException() -isnot [InvalidOperationException]) { throw }; $denied=$true }
   if ($denied -ne $isForm) {throw 'Expected only formula targets to be rejected'}
   if ($isForm) {
     # Guarded formula targets must return before any modal picker opens.
     $x.StatusBar=$false
     $add.ShowChoices($null)
     if (!$cell.HasFormula -or !$x.StatusBar) {throw 'Ribbon must protect the original formula'}
     $double=$add.GetType().GetMethod('DoubleClick',([Reflection.BindingFlags]'Instance,NonPublic'))
     $clickArgs=[Object[]]@($sh,$cell,$false)
     $x.StatusBar=$false
     $null=$double.Invoke($add,$clickArgs)
     if (!$clickArgs[2] -or !$cell.HasFormula -or !$x.StatusBar) {throw 'Double-click must protect the original formula'}
   }
   if (!$isForm -and $cell.Value2 -cne 'Red; Blue') {throw 'Text multi-select failed'}
   $add.UndoChoice($null)
   if ($cell.Value2 -cne 'Red' -or [bool]$cell.HasFormula -ne $isForm) {throw 'Undo did not preserve input'}
   $sh.Range('D1').Value2='Green'
   $x.Calculate()
   if ($isForm -and ($cell.Formula -cne '=D1' -or $cell.Value2 -cne 'Green')) {throw 'Formula lost'}
   if (!$isForm -and $cell.Value2 -cne 'Red') {throw 'Text changed unexpectedly'}
   $add.Disconnect()
   $sh.Range('D1').Value2='Red'
  }
  Write-Output '181 ok. Plain text undo and formula guards on the ribbon, double-click and the write path. D1 change propagated to A2.'
 }
} finally {
 if ($add){$add.Disconnect()}
 if ($wb){$wb.Close($false)}
 if(!$x.Workbooks.Count){$x.Quit()}
}
