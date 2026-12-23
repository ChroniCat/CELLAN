# Checks the choice of the intranet address, then replaces a stand-in update service in a temporary folder on a free port. The real service is never touched.
#requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'update-service.ps1')

function Assert-ServiceTest($Condition, [string]$Message) {
    if (!$Condition) { throw "Update service test failed: $Message" }
}

function New-TestAddress([int]$Index, [string]$Alias, [string]$Address, [string]$State = 'Preferred') {
    return [pscustomobject]@{ InterfaceIndex = $Index; InterfaceAlias = $Alias; IPAddress = $Address; AddressState = $State }
}
function Get-LanChoice([object[]]$Addresses, [int[]]$Routed, [string]$Previous) {
    $routes = @($Routed | ForEach-Object { [pscustomobject]@{ InterfaceIndex = $_ } })
    try { return Select-CellanLanAddress $Addresses $routes $Previous 3>$null } catch { return "refused: $($_.Exception.Message)" }
}

# The adapters of the release machine during the first v2.15 build: the VPN owned the best default route
# and the LAN sat on a virtual switch.
$lan = New-TestAddress 27 'vEthernet (LAN-External)' '192.168.3.232'
$fakeVpn = New-TestAddress 73 'iKuuuVPN' '198.18.0.1'
$machine = @($fakeVpn, (New-TestAddress 25 'vEthernet (GitLab-Internal)' '172.30.241.1'), $lan,
    (New-TestAddress 67 'vEthernet (WSL)' '172.25.224.1'), (New-TestAddress 17 'WLAN' '169.254.136.57' 'Tentative'))
$privateVpn = New-TestAddress 80 'Office VPN' '10.8.0.6'
$last = 'http://192.168.3.232:48768'
foreach ($case in @(
    @('VPN outside the private ranges', $machine, @(73, 27), '', '192.168.3.232'),
    @('previous address kept', $machine, @(73, 27), $last, '192.168.3.232'),
    @('previous address kept without a default route', $machine, @(73), $last, '192.168.3.232'),
    @('previous address kept next to a private VPN', ($machine + $privateVpn), @(80, 27), $last, '192.168.3.232'),
    @('private VPN is ambiguous', ($machine + $privateVpn), @(80, 27), '', 'refused: *10.8.0.6 (Office VPN)*-UpdateUrl*'),
    @('a published VPN address is not repeated', $machine, @(73, 27), 'http://198.18.0.1:48768', '192.168.3.232'),
    @('LAN address changed', @($fakeVpn, (New-TestAddress 27 'LAN' '192.168.3.77')), @(73, 27), $last, '192.168.3.77'),
    @('an address still being assigned is not used', @((New-TestAddress 27 'LAN' '192.168.3.232' 'Tentative')), @(27), $last, 'refused: *none*'),
    @('only a VPN', @($fakeVpn), @(73), '', 'refused: *none*'),
    @('offline', @(), @(), '', 'refused: *none*')
)) {
    $choice = Get-LanChoice $case[1] $case[2] $case[3]
    Assert-ServiceTest ($choice -like $case[4]) "$($case[0]): $choice"
}
foreach ($address in '10.0.0.1', '172.16.0.1', '172.31.255.1', '192.168.0.1') { Assert-ServiceTest (Test-CellanPrivateIPv4 $address) $address }
foreach ($address in '172.15.0.1', '172.32.0.1', '198.18.0.1', '169.254.1.1', '127.0.0.1', '100.64.0.1', '8.8.8.8') { Assert-ServiceTest (!(Test-CellanPrivateIPv4 $address)) $address }

$source = @'
using System; using System.IO; using System.Net; using System.Net.Sockets; using System.Text;
static class Program {
    static void Main(string[] args) {
        int port = 0;
        foreach (string a in args) if (a.StartsWith("--port=")) port = int.Parse(a.Substring(7));
        File.WriteAllText(AppDomain.CurrentDomain.BaseDirectory + "cwd.txt", Environment.CurrentDirectory);
        var listener = new TcpListener(IPAddress.Loopback, port); listener.Start();
        var end = DateTime.UtcNow.AddMinutes(2);
        while (DateTime.UtcNow < end) {
            if (!listener.Pending()) { System.Threading.Thread.Sleep(10); continue; }
            try { using (var c = listener.AcceptTcpClient()) using (var s = c.GetStream()) {
                s.Read(new byte[4096], 0, 4096);
                var b = Encoding.ASCII.GetBytes("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: " + "@BODY@".Length + "\r\nConnection: close\r\n\r\n@BODY@");
                s.Write(b, 0, b.Length);
            } } catch (IOException) {}
        }
    }
}
'@
$root = Join-Path ([IO.Path]::GetTempPath()) ('cellan-update-service-' + [guid]::NewGuid().ToString('N'))
$hostDir = Join-Path $root 'host'
$serveDir = Join-Path $root 'serve'
foreach ($directory in $hostDir, $serveDir) { [void][IO.Directory]::CreateDirectory($directory) }
$oldExe = Join-Path $root 'old.exe'
$newExe = Join-Path $root 'new.exe'
$name = 'cellan-test-' + [guid]::NewGuid().ToString('N').Substring(0, 12)
$bin = Join-Path $hostDir "$name.exe"
$probe = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, 0)
$probe.Start(); $port = $probe.LocalEndpoint.Port; $probe.Stop()

function Stop-TestService {
    $running = @(Get-Process -Name $name -ErrorAction SilentlyContinue)
    $running | Stop-Process -Force -ErrorAction SilentlyContinue
    $running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
}
function Get-TestServiceId { return (@(Get-Process -Name $name -ErrorAction SilentlyContinue | ForEach-Object { $_.Id }) -join ',') }
function Install-TestService([string]$Exe, [double]$ReplaceTimeout = 20) {
    Install-CellanUpdateService -SourceExe $Exe -ServerBin $bin -ServeDir $serveDir -Port $port -ReplaceTimeoutSeconds $ReplaceTimeout
}
function Test-SameFile([string]$Left, [string]$Right) {
    return [Convert]::ToBase64String([IO.File]::ReadAllBytes($Left)) -ceq [Convert]::ToBase64String([IO.File]::ReadAllBytes($Right))
}

$held = $null
$release = $null
try {
    Add-Type -TypeDefinition $source.Replace('@BODY@', 'CELLAN-UPDATE-OK') -OutputAssembly $oldExe -OutputType WindowsApplication
    Add-Type -TypeDefinition $source.Replace('@BODY@', 'CELLAN-UPDATE-OK resume') -OutputAssembly $newExe -OutputType WindowsApplication

    # First installation, started from a directory which must stay deletable.
    $caller = Join-Path $root 'release-worktree'
    [void][IO.Directory]::CreateDirectory($caller)
    Push-Location $caller
    try { Install-TestService $oldExe } finally { Pop-Location }
    Assert-ServiceTest ((Get-CellanUpdateHealth $port) -ceq 'CELLAN-UPDATE-OK') 'first installation answers'
    Assert-ServiceTest ([IO.File]::ReadAllText((Join-Path $hostDir 'cwd.txt')).TrimEnd('\') -eq $hostDir) 'service runs in its own directory'
    [IO.Directory]::Delete($caller)

    # The file stays locked: the previous service must come back.
    $before = Get-TestServiceId
    $held = [IO.File]::Open($bin, 'Open', 'Read', 'Read')
    $warnings = @()
    Install-CellanUpdateService -SourceExe $newExe -ServerBin $bin -ServeDir $serveDir -Port $port -ReplaceTimeoutSeconds 1 -WarningVariable warnings -WarningAction SilentlyContinue
    Assert-ServiceTest ((Get-CellanUpdateHealth $port) -ceq 'CELLAN-UPDATE-OK') 'previous service answers after a failed replacement'
    Assert-ServiceTest ((Get-TestServiceId) -and (Get-TestServiceId) -cne $before) 'previous service was started again'
    Assert-ServiceTest ($warnings.Count -eq 1 -and "$($warnings[0])" -like '*still in use*') 'failed replacement is reported'
    Assert-ServiceTest (Test-SameFile $bin $oldExe) 'previous program is intact'

    # The file is released a moment after the old service has ended, as during the v2.14 release.
    $release = [powershell]::Create().AddScript({ param($stream) Start-Sleep -Milliseconds 1500; $stream.Dispose() }).AddArgument($held)
    [void]$release.BeginInvoke()
    Install-TestService $newExe
    Assert-ServiceTest ((Get-CellanUpdateHealth $port) -ceq 'CELLAN-UPDATE-OK resume') 'replaced once the file is released'
    Assert-ServiceTest (Test-SameFile $bin $newExe) 'new program is installed'

    # A current service is left alone, and an older one at another path is only reported.
    $current = Get-TestServiceId
    Install-TestService $oldExe
    Assert-ServiceTest ((Get-TestServiceId) -ceq $current) 'current service keeps running'
    Stop-TestService
    Install-TestService $oldExe
    $current = Get-TestServiceId
    $warnings = @()
    Install-CellanUpdateService -SourceExe $newExe -ServerBin (Join-Path $root "other\$name.exe") -ServeDir $serveDir -Port $port -WarningVariable warnings -WarningAction SilentlyContinue
    Assert-ServiceTest ((Get-TestServiceId) -ceq $current -and $warnings.Count -eq 1) 'foreign service is left running'
    Assert-ServiceTest (@(Get-ChildItem -LiteralPath $hostDir -Filter '*.new').Count -eq 0) 'no staging leftovers'
} finally {
    if ($held) { $held.Dispose() }
    if ($release) { $release.Dispose() }
    Stop-TestService
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host "Update service checks passed ($($PSVersionTable.PSVersion))"
