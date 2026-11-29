function New-PrivateOfficeInstance([string]$provider) {
    # Automation must never bind an existing interactive Office session to our job.
    Add-Type -TypeDefinition @"
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;

public static class OfficeJob
{
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObject(IntPtr attributes, string name);

    [DllImport("kernel32.dll")]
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

    public static void Bind(Process process)
    {
        var job = CreateJobObject(IntPtr.Zero, null);
        var limits = new ExtendedLimits();
        limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if (job == IntPtr.Zero)
            throw new InvalidOperationException("Office Job unavailable");
        if (!SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(typeof(ExtendedLimits))) ||
            !AssignProcessToJobObject(job, process.Handle))
        {
            CloseHandle(job);
            throw new InvalidOperationException("Office Job unavailable");
        }
        // The isolated helper holds this handle until Windows closes it on process exit.
    }
}
"@
    # Serialize activation within this Windows session; concurrent COM activations
    # can return the same automation server or fail before the first workbook opens.
    $mutexName = 'Local\CELLAN.NativeOffice.' + $provider
    $script:officeMutex = [Threading.Mutex]::new($false, $mutexName)
    try {
        $acquired = $script:officeMutex.WaitOne([TimeSpan]::FromSeconds(60))
    } catch [Threading.AbandonedMutexException] {
        $acquired = $true
    }
    if (-not $acquired) { throw '本机办公软件正在处理其他工作簿' }
    $prior = @(Get-Process -ErrorAction Stop | ForEach-Object Id)
    $started = [DateTime]::UtcNow
    $app = New-Object -ComObject $provider
    $id = [OfficeJob]::Pid([long]$app.Hwnd)
    if ($id -le 0 -or $prior -contains $id) {
        throw '工作区已有交互式办公软件实例'
    }
    $process = Get-Process -Id $id
    if ($process.StartTime.ToUniversalTime() -lt $started.AddSeconds(-2) -or $app.Workbooks.Count -ne 0) {
        throw '实例归属无法确认'
    }
    try {
        [OfficeJob]::Bind($process)
    } catch {
        $app.Quit()
        throw
    }
    return ,$app
}
