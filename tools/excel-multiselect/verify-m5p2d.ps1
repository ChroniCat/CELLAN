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
 Write-Output "Excel $($x.Version) $($x.Build) fresh process $officePid, synthetic sheet, candidate addin in memory"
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
   # A user may open a sheet containing full-length text that could be
   # auto-converted if its original NumberFormat is General.
   foreach ($label in @('leading space','supplementary','digits','protected supplementary','protected leading space')) {
     $literal=switch ($label) {
       'leading space' {' '+('x'*32766)}
       'supplementary' {[char]::ConvertFromUtf32(0x1F600)+('y'*32765)}
       'protected supplementary' {[char]::ConvertFromUtf32(0x1F600)+('y'*32765)}
       'protected leading space' {' '+('x'*32766)}
       'digits' {'1'*32767}
     }
     $fmt=$cell.NumberFormat
     $cell.NumberFormat='@'
     $sh.Range('D1').NumberFormat='@'
     $cell.Value2=$literal
     $sh.Range('D1').Value2=$literal
     $cell.NumberFormat=$fmt
     $protected=$label.StartsWith('protected')
     if ($protected) {
        $cell.Locked=$false
        $sh.Protect()
     }
     if ($cell.Value2 -cne $literal -or $cell.HasFormula -or $literal.Length -ne 32767) {throw 'Invalid pre-existing literal'}
     $add.Connect($x)
     $x.StatusBar=$false
     $cell.Value2=$opts[162]
     Write-Output "Restore $label old=$($literal.Length) actual=$($cell.Value2.Length) formula=$($cell.HasFormula) format=$($cell.NumberFormat) status=$($x.StatusBar)"
     if ($cell.Value2 -cne $literal -or $cell.HasFormula -or $cell.NumberFormat -ne $fmt -or [string]$x.StatusBar -notlike '*CELLAN*') {throw "Full literal was lost: $label"}
     # Simulate confirmation of a shorter choice and use the real ribbon undo.
     $write=$add.GetType().GetMethod('Write',([Reflection.BindingFlags]'Instance,NonPublic'))
     $null=$write.Invoke($add,[Object[]]@($cell,$literal,$opts[162]))
     if ($cell.Value2 -cne $opts[162]) {throw 'Shorter choice failed'}
     $add.UndoChoice($null)
     if ($cell.Value2 -cne $literal -or $cell.HasFormula -or $cell.NumberFormat -ne $fmt -or $cell.Validation.Formula1 -ne '=$D$1:$D$163') {throw "Full literal undo failed: $label"}
     $add.Disconnect()
     if ($protected) {
       $sh.Unprotect()
       $cell.Locked=$true
     }
   }
   $otherSheet=$wb.Worksheets.Add()
   $sh.Activate()
   # XMLSS here ONLY seeds a fixture, never used by the plugin. COM Value2
   # cannot initialize a full text value beginning '=' even in text format.
   foreach ($label in @('formula text','protected digits')) {
     $lit=if ($label -eq 'formula text') {'=01'+('x'*32763)+'Z'} else {'3'*32767}
     foreach ($dest in @($cell,$sh.Range('D1'))) {
        $dest.Value2='SYNTHETICSEED'
        $xml=$dest.Value(11)
        $dest.Value(11)=$xml.Replace('SYNTHETICSEED',$lit)
     }
     $cell.NumberFormat='General'
     $cell.Validation.Delete()
     $cell.Validation.Add(3,1,1,'=$D$1:$D$163')
     if ($cell.HasFormula -or $cell.Value2 -cne $lit -or $sh.Range('D1').Value2 -cne $lit) {throw 'Invalid recovery fixture'}
     if ($label -eq 'protected digits') {
        $cell.Locked=$false
        $sh.Protect()
     }
     $cell.Select() | Out-Null
     $add.Connect($x)
     $x.StatusBar=$false
     $cell.Value2=$opts[162]
     $method=$add.GetType().GetMethod('RecoveryFor',([Reflection.BindingFlags]'Instance,NonPublic'))
     $rec=$method.Invoke($add,[Object[]]@($cell))
     Write-Output "Recovery $label old=$($lit.Length) recovered=$($rec.Original.Length) formula=$($cell.HasFormula) status=$($x.StatusBar)"
     if (!$rec -or $rec.Original -cne $lit -or $cell.HasFormula -or [string]$x.StatusBar -notlike '*CELLAN*') {throw 'Full original missing from recovery'}
     $view=$add.GetType().GetMethod('RecoveryText',([Reflection.BindingFlags]'Static,NonPublic')).Invoke($null,[Object[]]@($rec.Original))
     try { if (!$view.ReadOnly -or $view.Text -cne $lit) {throw 'Recovery view truncated original'} } finally { $view.Dispose() }
     if ($method.Invoke($add,[Object[]]@($sh.Range('B2')))) {throw 'Recovery leaked to neighbor'}
     if ($method.Invoke($add,[Object[]]@($otherSheet.Range('A2')))) {throw 'Recovery leaked to another sheet'}
     $other=$x.Workbooks.Add()
     try {
       $other.Worksheets.Item(1).Name='Options'
       if ($method.Invoke($add,[Object[]]@($other.Worksheets.Item(1).Range('A2')))) {throw 'Recovery leaked to another workbook'}
     } finally { $other.Close($false) }
     if (!$method.Invoke($add,[Object[]]@($cell))) {throw 'Closing another workbook cleared recovery'}
     if ($label -eq 'formula text') {
       $cell.Formula='=D2'
       $rec=$method.Invoke($add,[Object[]]@($cell))
       if (!$cell.HasFormula -or $cell.Formula -cne '=D2' -or $rec.Original -cne $lit) {throw 'Formula changed while recovering original'}
       Write-Output "Recovery retains current formula $($cell.Formula) and previous $($rec.Original.Length) units."
       $closing=$add.GetType().GetMethod('BookClosing',([Reflection.BindingFlags]'Instance,NonPublic'))
       $null=$closing.Invoke($add,[Object[]]@($wb,$false))
       if ($method.Invoke($add,[Object[]]@($cell))) {throw 'Workbook close retained recovery'}
     }
     $add.Disconnect()
     if ($method.Invoke($add,[Object[]]@($cell))) {throw 'Disconnected add-in retained recovery'}
   }
   $sh.Unprotect()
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
 Write-Output "PID $officePid closed synthetic workbook. Remaining workbooks=$($x.Workbooks.Count)"
 if(!$x.Workbooks.Count){$x.Quit()}
}
