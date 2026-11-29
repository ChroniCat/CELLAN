$ErrorActionPreference='Stop'
[Console]::InputEncoding=[Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
trap {
    $cause=$_.Exception
    while ($cause.InnerException) {$cause=$cause.InnerException}
    [Console]::Error.Write($cause.Message)
    exit 1
}
$request=ConvertFrom-Json ([Console]::In.ReadToEnd().TrimStart([char]0xfeff))
function Usable($cert) {
    $now=[DateTime]::Now
    if (!$cert.HasPrivateKey -or $cert.NotBefore -gt $now -or $cert.NotAfter -le $now -or $cert.PublicKey.Oid.Value -ne '1.2.840.113549.1.1.1') {return $false}
    foreach ($extension in $cert.Extensions) {
        if ($extension -is [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]) {
            $purposes=@($extension.EnhancedKeyUsages | ForEach-Object Value)
            if (!($purposes | Where-Object { $_ -in @('2.5.29.37.0','1.3.6.1.4.1.311.10.3.12','1.3.6.1.5.5.7.3.36') })) {return $false}
        }
        if ($extension -is [Security.Cryptography.X509Certificates.X509KeyUsageExtension] -and
            ([int]$extension.KeyUsages -band 192) -eq 0) {return $false}
    }
    return $true
}
function PersonalCertificates {
    $store=[Security.Cryptography.X509Certificates.X509Store]::new('My','CurrentUser')
    try {
        $store.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadOnly)
        $store.Certificates
    } finally { $store.Close() }
}
if ($request.mode -eq 'list') {
    $rows=@(PersonalCertificates | Where-Object { Usable $_ } | ForEach-Object {
        @{thumbprint=$_.Thumbprint; subject=$_.Subject; expires=$_.NotAfter.ToString('yyyy-MM-dd')}
    })
    [Console]::Out.Write((ConvertTo-Json -InputObject $rows -Compress))
    exit 0
}
if ($request.mode -eq 'recalculate-wps') {
    if ($null -eq [Type]::GetTypeFromProgID('Excel.Application')) {
        [Console]::Out.Write('UNAVAILABLE')
        exit 0
    }
    . (Join-Path $PSScriptRoot 'office_instance.ps1')
    $excel=$null
    $book=$null
    try {
        $excel=New-PrivateOfficeInstance 'Excel.Application'
        $excel.Visible=$false
        $excel.DisplayAlerts=$false
        $excel.AutomationSecurity=3
        $excel.EnableEvents=$false
        $excel.AskToUpdateLinks=$false
        if ($excel.AutomationSecurity -ne 3 -or $excel.EnableEvents) { throw 'Cannot isolate Excel.' }
        # The isolated projection contains the native BIFF and no private attachments.
        $book=$excel.Workbooks.Open($request.path,0,$true)
        if ($book.Connections.Count -ne 0 -or $book.Sheets.Count -ne $book.Worksheets.Count) { throw 'Unexpected connection or sheet.' }
        $excel.Calculation=-4105
        $excel.CalculateFullRebuild()
        if ([int]$excel.CalculationState -ne 0) { throw 'Excel did not complete calculation.' }
        $book.CheckCompatibility=$false
        $book.SaveAs($request.donor,56,'')
    } finally {
        if ($book) {$book.Close($false)}
        if ($excel) {$excel.Quit()}
    }
    [Console]::Out.Write('OK')
    exit 0
}
if ($request.mode -eq 'verify-legacy') {
    . (Join-Path $PSScriptRoot 'office_instance.ps1')
    $excel=$null
    $view=$null
    try {
        $excel=New-PrivateOfficeInstance 'Excel.Application'
        $excel.Visible=$false
        $excel.DisplayAlerts=$false
        $excel.EnableEvents=$false
        $excel.AutomationSecurity=3
        $excel.AskToUpdateLinks=$false
        # Protected View lets Excel apply its original binary signature filter
        # without editing or activating the contents of the workbook.
        $view=if ($null -ne $request.password) { $excel.ProtectedViewWindows.Open($request.path,$request.password) } else { $excel.ProtectedViewWindows.Open($request.path) }
        $set=$view.Workbook.Signatures
        if ($set.Count -lt 1) {throw 'Excel cannot verify the legacy document signature.'}
        for ($i=1; $i -le $set.Count; $i++) {
            $sig=$set.Item($i)
            if (!$sig.IsSigned -or [int]$sig.Details.ContentVerificationResults -ne 3) {throw 'Excel rejected the legacy document signature.'}
        }
    } finally { if ($view) {$view.Close() | Out-Null}; if ($excel) {$excel.Quit()} }
    [Console]::Out.Write('OK')
    exit 0
}
Add-Type -AssemblyName WindowsBase,System.Security
Add-Type -Path (Join-Path $PSScriptRoot 'document_sign.cs') -ReferencedAssemblies @('System.dll','System.Core.dll','System.Xml.dll','System.Security.dll',[System.IO.Packaging.Package].Assembly.Location)
$cert=$null
if ($request.mode -in 'sign','cfb-sign') {
    if ($request.thumbprint -notmatch '\A[A-Fa-f0-9]{40}\z') {throw 'Invalid certificate fingerprint'}
    $cert=PersonalCertificates | Where-Object Thumbprint -eq $request.thumbprint | Select-Object -First 1
    if (!(Usable $cert)) {throw 'The selected RSA signing certificate has no usable private key, is expired, or cannot sign documents.'}
}
switch ($request.mode) {
    'sign'   { [CellanDocumentSignature]::SignPackage($request.path,$cert) }
    'strip'  { [CellanDocumentSignature]::RemovePackageSignatures($request.path) }
    'verify' { [CellanDocumentSignature]::VerifyPackage($request.path,$request.thumbprint) }
    'cfb-sign'   { [CellanDocumentSignature]::SignCompound($request.data,[string[]]$request.names,$request.xml,$cert) }
    'cfb-verify' { [CellanDocumentSignature]::VerifyCompound($request.data,[string[]]$request.names,$request.xml,$request.thumbprint) }
    default { throw 'Unknown document signature operation' }
}
[Console]::Out.Write('OK')
