# Shared by test tools. Only the BIFF8 subprocesses require forced cleanup
# of a private instance when the parent times out during a blocking COM call.
if (-not ('CellanTestOffice' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;

public static class CellanTestOffice
{
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObject(IntPtr attributes, string name);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern bool SetInformationJobObject(IntPtr job, int infoClass,
        ref ExtendedLimits limits, int size);

    [DllImport("kernel32.dll")]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);

    [StructLayout(LayoutKind.Sequential)]
    struct BasicLimits
    {
        public long processTime, jobTime;
        public uint flags;
        public UIntPtr minimumWorkingSet, maximumWorkingSet;
        public uint activeProcessLimit;
        public UIntPtr affinity;
        public uint priorityClass, schedulingClass;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct IoCounters
    {
        public ulong readOps, writeOps, otherOps;
        public ulong readBytes, writeBytes, otherBytes;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct ExtendedLimits
    {
        public BasicLimits basic;
        public IoCounters io;
        public UIntPtr processMemory, jobMemory, peakProcessMemory, peakJobMemory;
    }

    public static int Pid(long window)
    {
        uint id;
        GetWindowThreadProcessId(new IntPtr(window), out id);
        return (int)id;
    }

    public static IntPtr Bind(Process process)
    {
        var job = CreateJobObject(IntPtr.Zero, null);
        var limits = new ExtendedLimits();
        limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if (job == IntPtr.Zero)
            throw new InvalidOperationException("JobObject unavailable");
        if (!SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(typeof(ExtendedLimits))) ||
            !AssignProcessToJobObject(job, process.Handle))
        {
            CloseHandle(job);
            throw new InvalidOperationException("AssignProcessToJobObject failed");
        }
        return job;
    }

    public static void Close(IntPtr job, bool idle)
    {
        if (job == IntPtr.Zero) return;
        if (!idle)
        {
            // Keep the timeout safeguard during a trial. Disarm it before
            // releasing a session no longer known to be exclusively ours.
            var limits = new ExtendedLimits();
            if (!SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(typeof(ExtendedLimits))))
                throw new InvalidOperationException("Cannot release Office job safely");
        }
        CloseHandle(job);
    }
}
"@
}

function Get-CellanOfficeInputHash([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = $null
    try {
        $stream = [IO.File]::OpenRead($Path)
        return ([BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant()
    } finally {
        if ($null -ne $stream) { $stream.Dispose() }
        $sha.Dispose()
    }
}

function Get-CellanOfficePid([long]$Window) {
    [CellanTestOffice]::Pid($Window)
}

# A COM activation can return an already running application. Never write to it
# until the window belongs to a new process with no open workbooks.
function Test-CellanOfficeIdle($App, [switch]$AllowVisible) {
    $books = $App.Workbooks
    if ($null -eq $books) { return $false }
    try {
        $count = $books.Count
        $visible = $App.Visible
        return ($count -is [int] -and $count -eq 0 -and
            ($AllowVisible -or ($visible -is [bool] -and !$visible) -or ($visible -is [int] -and $visible -eq 0)))
    } finally {
        if ([Runtime.InteropServices.Marshal]::IsComObject($books)) {
            [void][Runtime.InteropServices.Marshal]::ReleaseComObject($books)
        }
    }
}

function New-CellanOfficeSession([string[]]$ProgIds, [switch]$WithJob, [Diagnostics.Stopwatch]$LaunchTimer) {
    $lock = [Threading.Mutex]::new($false, 'Local\CELLAN.NativeOffice.' + $ProgIds[0])
    $held = $false
    $app = $null
    $proc = $null
    $ready = $false
    try {
        try { $held = $lock.WaitOne([TimeSpan]::FromSeconds(60)) }
        catch [Threading.AbandonedMutexException] { $held = $true }
        if (!$held) { throw 'Office activation timeout.' }
        $prior = @(Get-Process -ErrorAction Stop | ForEach-Object Id)
        if (!$prior.Count) { throw 'Cannot determine existing Office processes.' }
        $started = [DateTime]::UtcNow
        if ($LaunchTimer) { $LaunchTimer.Start() }
        foreach ($name in $ProgIds) {
            try { $app = New-Object -ComObject $name -ErrorAction Stop } catch { continue }
            if ($null -ne $app) { break }
        }
        if ($LaunchTimer) { $LaunchTimer.Stop() }
        if ($null -eq $app) { throw "COM unavailable: $ProgIds" }
        $window = [long]$app.Hwnd
        if (!$window) { throw 'Missing Office window.' }
        $id = [int](Get-CellanOfficePid $window)
        if ($id -le 0 -or $prior -contains $id) {
            throw "Cannot use an existing or unidentified Office process ($id)."
        }
        # Retain the process handle. Never look it up by a reusable PID for cleanup.
        $proc = Get-Process -Id $id -ErrorAction Stop
        if ($proc.Handle -eq [IntPtr]::Zero -or $proc.HasExited -or
            $proc.StartTime.ToUniversalTime() -lt $started.AddSeconds(-3) -or
            !(Test-CellanOfficeIdle $app) -or (Get-CellanOfficePid ([long]$app.Hwnd)) -ne $id) {
            throw 'Office is busy, visible or not exclusively identified.'
        }
        $job = [IntPtr]::Zero
        if ($WithJob) {
            try { $job = [CellanTestOffice]::Bind($proc) }
            catch {
                if (!$proc.HasExited -and (Get-CellanOfficePid $app.Hwnd) -eq $id -and
                    (Test-CellanOfficeIdle $app)) { $app.Quit() }
                throw
            }
        }
        $ready = $true
        return [pscustomobject]@{ App=$app; Process=$proc; ProgId=$name; Job=$job }
    } finally {
        if ($held) { $lock.ReleaseMutex() }
        $lock.Dispose()
        if (!$ready) {
            if ($null -ne $proc) { $proc.Dispose() }
            if ($null -ne $app -and [Runtime.InteropServices.Marshal]::IsComObject($app)) {
                [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
            }
        }
    }
}

function Close-CellanOfficeSession($Session, [switch]$AllowVisible) {
    if ($null -eq $Session) { return }
    $app = $Session.App
    $proc = $Session.Process
    $idle = $false
    try {
        if (!$proc.HasExited -and $proc.Id -eq (Get-CellanOfficePid ([long]$app.Hwnd)) -and
            (Test-CellanOfficeIdle $app -AllowVisible:$AllowVisible)) {
            $idle = $true
            $app.Quit()
        }
    } catch {
        Write-Warning "Could not confirm an idle private Office session at exit: $_"
    } finally {
        if ([Runtime.InteropServices.Marshal]::IsComObject($app)) {
            [void][Runtime.InteropServices.Marshal]::FinalReleaseComObject($app)
        }
        $proc.Dispose()
        [CellanTestOffice]::Close($Session.Job, $idle)
    }
}

# A successful method invocation is insufficient while xlCalculating/xlPending
# is reported. Neither a failed calculation nor an unknown state authorizes
# reading the on-disk cache as an observation from this run.
function Invoke-CellanOfficeRecalc {
    param($App, [int]$TimeoutSec, [string[]]$Methods = @('CalculateFullRebuild','CalculateFull','Calculate'))
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSec)
    $errors = @()
    foreach ($method in $Methods) {
        try { [void]$App.$method() } catch { $errors += "$method $_"; continue }
        $retried = $false
        while ($true) {
            $state = $App.CalculationState
            if ($state -isnot [int] -and $state -isnot [Enum]) { throw 'Unknown CalculationState.' }
            if ([DateTime]::UtcNow -ge $deadline) { throw "Calculation timeout ($method, $state)." }
            if ([int]$state -eq 0) { return $method }
            if ([int]$state -notin @(1,2)) { throw "Unexpected CalculationState: $state" }
            if ([int]$state -eq 2 -and !$retried) {
                $retried = $true
                [void]$App.Calculate()
            }
            Start-Sleep -Milliseconds 50
        }
    }
    throw "Cannot recalculate: $($errors -join ' | ')"
}

function Invoke-CellanPivotRefresh($Pivot, [bool]$Requested) {
    $result = [ordered]@{ requested=$Requested; called=$false; returned=$null; error=$null }
    if ($Requested) {
        try {
            $value = $Pivot.RefreshTable()
            $result.called = $true
            if ($value -is [bool]) { $result.returned = $value }
            if ($result.returned -ne $true) { $result.error = 'RefreshTable did not return true.' }
        } catch { $result.error = $_.Exception.Message }
    }
    return $result
}
