[CmdletBinding(DefaultParameterSetName='Install')]
param(
    [Parameter(ParameterSetName='Uninstall')][switch]$Uninstall,
    [Parameter(ParameterSetName='Build',Mandatory=$true)][string]$BuildOnly
)
$ErrorActionPreference='Stop'
$prog='CELLAN.ExcelMultiSelect'
$cls='{486DACE0-AB54-4AC8-A998-D8E025CB5AFE}'
$library='CellanExcelMultiSelect.dll'
$folder=Join-Path $env:LOCALAPPDATA 'CELLAN\ExcelMultiSelect'
function Compile([string]$destination) {
    $framework=Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319'
    if (!(Test-Path (Join-Path $framework 'csc.exe'))) { $framework=Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319' }
    $interop=@()
    foreach($assembly in @('Microsoft.Office.Interop.Excel','Office','Extensibility')) {
        $lookup=@(Get-ChildItem -Path @("$env:WINDIR\assembly\GAC*\$assembly","$env:WINDIR\Microsoft.NET\assembly\GAC*\$assembly") -Recurse -Filter "$assembly.dll" -ErrorAction SilentlyContinue | Sort-Object FullName -Descending)
        if(!$lookup.Count){throw "Missing Office primary interop assembly: $assembly"}
        $interop+=('/link:'+$lookup[0].FullName)
    }
    [IO.Directory]::CreateDirectory($destination)|Out-Null
    $file=Join-Path $destination $library
    & (Join-Path $framework 'csc.exe') /nologo /target:library /optimize+ /platform:anycpu /reference:System.Windows.Forms.dll /reference:System.Core.dll /reference:System.Drawing.dll @interop "/out:$file" (Join-Path $PSScriptRoot 'CellanExcelMultiSelect.cs')
    if($LASTEXITCODE -ne 0){throw "Excel add-in compilation failed ($LASTEXITCODE)"}
    return $file
}
if($BuildOnly) { Compile $BuildOnly; return }
$paths=@("Software\Classes\$prog","Software\Classes\CLSID\$cls","Software\Microsoft\Office\Excel\Addins\$prog")
if(!$Uninstall){
    $dll=Compile $folder
    $identity=[Reflection.AssemblyName]::GetAssemblyName($dll).FullName
}
$views=if([Environment]::Is64BitOperatingSystem){@('Registry64','Registry32')}else{@('Registry32')}
foreach($view in $views){
    $root=[Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser',$view)
    try{
        if($Uninstall){foreach($path in $paths){$root.DeleteSubKeyTree($path,$false)};continue}
        $entries=@{
            ($paths[0]+'\CLSID')=@{''=$cls}
            ($paths[1]+'\ProgId')=@{''=$prog}
            ($paths[1]+'\InprocServer32')=@{''='mscoree.dll';ThreadingModel='Both';Class='Cellan.ExcelTools.MultiSelect';Assembly=$identity;RuntimeVersion='v4.0.30319';CodeBase=([Uri]$dll).AbsoluteUri}
            ($paths[2])=@{FriendlyName='CELLAN Multi-select';Description='Multi-select for marked CELLAN worksheet cells';LoadBehavior=3}
        }
        foreach($path in $entries.Keys){
            $key=$root.CreateSubKey($path)
            try{foreach($name in $entries[$path].Keys){$key.SetValue($name,$entries[$path][$name])}}finally{$key.Close()}
        }
    }finally{$root.Close()}
}
if($Uninstall){
    $dll=Join-Path $folder $library
    if(Test-Path -LiteralPath $dll){Remove-Item -LiteralPath $dll}
}
Write-Host 'Restart Excel for this change to take effect.'
