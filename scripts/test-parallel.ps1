# Development-time full test run, split across processes.
#
# App tests change process-wide environment variables, so they cannot share a
# process on several threads. Separate processes each have their own environment
# and their own TEMP/LOCALAPPDATA, so whole batches can run side by side.
#
# This is NOT an admission check. verify-main.ps1 and publish.ps1 do not call it
# and do not read its results.
#
# Exit codes: 0 every test passed; 1 a test failed, hung, crashed or never
# reported; 3 every failure passed when rerun alone (look before trusting it).
param(
    [ValidateSet('app', 'core', 'all')]
    [string]$Suite = 'all',
    # 0 uses half of the logical processors.
    [ValidateRange(0, 64)]
    [int]$Workers = 0,
    # Optional substrings of full test names, comma separated from a command line.
    [string[]]$Filter = @(),
    # Kill a batch when one test runs this long without finishing.
    [ValidateRange(10, 3600)]
    [int]$StallSeconds = 240,
    # Wait this long for test programs of other worktrees to finish.
    [ValidateRange(0, 600)]
    [int]$WaitMinutes = 0,
    # Start even if another worktree is testing. Its port and timing tests may then fail.
    [switch]$Force
)
$ErrorActionPreference = 'Stop'
$Filter = @($Filter | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
. (Join-Path $PSScriptRoot 'performance-report.ps1')
Ensure-CellanCargoPath
$repo = Split-Path -Parent $PSScriptRoot
$cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
if (!(Test-Path -LiteralPath $cargo)) { $cargo = 'cargo' }
if (!$Workers) { $Workers = [Math]::Max(2, [int][Math]::Floor([Environment]::ProcessorCount / 2)) }

# Tests that need the machine to themselves. They run one at a time after the pool.
$exclusiveTargets = '^core-test:perf_'
$exclusiveNames = @(
    '(^|::)perf_',
    # Picks a free port in 7878..7898, releases it and expects to bind it again.
    '(^|::)legacy_restart_avoids_stale_port_',
    '(^|::)concurrent_multi_net_instances_auto_port_',
    # Crashes a host, expects nobody else on its port, and allows 5 seconds for the takeover.
    '(^|::)failover_p1_shared_drive_host_crash_'
) -join '|'

function Get-ForeignTestProcess([string]$OwnTarget) {
    $own = $OwnTarget.TrimEnd('\') + '\'
    @(Get-Process -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -and $_.Path -match '\\deps\\[^\\]+-[0-9a-f]{16}\.exe$' -and
        !$_.Path.StartsWith($own, [StringComparison]::OrdinalIgnoreCase)
    })
}

if (!('CellanParallel.Pool' -as [type])) {
    # Windows PowerShell compiles this with a C# 5 compiler.
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

namespace CellanParallel {
    public class Batch {
        public string Target, Exe, Dir;
        public List<string> Names = new List<string>();
    }
    public class Result {
        public string Target, Name, Status, Output = "";
        public double Seconds;
    }
    public class Pool {
        static readonly Regex Event = new Regex("\"event\": ?\"(\\w+)\"");
        static readonly Regex Name = new Regex("\"name\": ?\"((?:[^\"\\\\]|\\\\.)*)\"");
        static readonly Regex Time = new Regex("\"exec_time\": ?([0-9.eE+-]+)");
        static readonly Regex Out = new Regex("\"stdout\": ?\"((?:[^\"\\\\]|\\\\.)*)\"");

        public readonly List<Result> Results = new List<Result>();
        public readonly List<string> Anomalies = new List<string>();
        public int Requeued;
        readonly Queue<Batch> queue = new Queue<Batch>();
        readonly HashSet<Process> live = new HashSet<Process>();
        readonly object gate = new object();
        readonly string tempRoot;
        readonly int stallMs;
        int busy, sequence;
        bool stopped;

        public Pool(string tempRoot, int stallSeconds) {
            this.tempRoot = tempRoot;
            stallMs = stallSeconds * 1000;
        }

        public int Done { get { lock (gate) return Results.Count; } }
        public int Bad { get { lock (gate) return Results.Count(r => r.Status != "ok" && r.Status != "ignored"); } }

        public Thread[] Start(IEnumerable<Batch> batches, int workers) {
            foreach (var b in batches) queue.Enqueue(b);
            var threads = new Thread[workers];
            for (int i = 0; i < workers; i++) {
                threads[i] = new Thread(Work) { IsBackground = true };
                threads[i].Start();
            }
            return threads;
        }

        void Work() {
            while (true) {
                Batch batch = null;
                lock (gate) {
                    if (stopped) return;
                    if (queue.Count > 0) { batch = queue.Dequeue(); busy++; }
                    else if (busy == 0) return;
                }
                // A running batch may still hand back tests after a crash.
                if (batch == null) { Thread.Sleep(50); continue; }
                try { Run(batch); }
                catch (Exception e) { lock (gate) Anomalies.Add(batch.Target + ": " + e.Message); }
                finally { lock (gate) busy--; }
            }
        }

        public void Stop() {
            Process[] running;
            lock (gate) { stopped = true; running = live.ToArray(); }
            foreach (var p in running) KillTree(p);
        }

        static void KillTree(Process p) {
            try {
                var info = new ProcessStartInfo("taskkill.exe", "/T /F /PID " + p.Id);
                info.UseShellExecute = false; info.CreateNoWindow = true;
                info.RedirectStandardOutput = info.RedirectStandardError = true;
                using (var k = Process.Start(info)) k.WaitForExit(15000);
            } catch (Exception) { }
            try { if (!p.HasExited) p.Kill(); } catch (Exception) { }
        }

        static string Unescape(string s) { try { return Regex.Unescape(s); } catch (Exception) { return s; } }

        void Run(Batch batch) {
            string temp = Path.Combine(tempRoot, Interlocked.Increment(ref sequence).ToString("D5"));
            var args = new StringBuilder("--exact --test-threads=1 -Z unstable-options --format=json --report-time");
            foreach (var n in batch.Names) args.Append(' ').Append(n);
            var info = new ProcessStartInfo(batch.Exe, args.ToString());
            info.WorkingDirectory = batch.Dir;
            info.UseShellExecute = false; info.CreateNoWindow = true;
            info.RedirectStandardOutput = info.RedirectStandardError = true;
            info.StandardOutputEncoding = info.StandardErrorEncoding = new UTF8Encoding(false);
            var env = info.EnvironmentVariables;
            foreach (var key in env.Keys.Cast<string>().ToArray())
                if (key.StartsWith("SC_", StringComparison.OrdinalIgnoreCase) ||
                    key.StartsWith("CELLAN_", StringComparison.OrdinalIgnoreCase)) env.Remove(key);
            foreach (var key in new[] { "TEMP", "TMP", "LOCALAPPDATA" }) {
                string dir = Path.Combine(temp, key);
                Directory.CreateDirectory(dir);
                env[key] = dir;
            }
            env["CARGO_MANIFEST_DIR"] = batch.Dir;
            // Only lets a stable libtest print per-test JSON events with times.
            env["RUSTC_BOOTSTRAP"] = "1";

            var wanted = new HashSet<string>(batch.Names, StringComparer.Ordinal);
            var stderr = new Queue<string>();
            string current = null;
            var sinceChange = Stopwatch.StartNew();
            var p = new Process(); p.StartInfo = info;
            var sync = new object();
            p.ErrorDataReceived += (s, e) => {
                if (e.Data == null) return;
                lock (sync) { stderr.Enqueue(e.Data); if (stderr.Count > 60) stderr.Dequeue(); }
            };
            p.OutputDataReceived += (s, e) => {
                if (e.Data == null) return;
                // A child process may leave text in front of an event on the same line.
                int at = e.Data.IndexOf("{ \"type\": \"test\"", StringComparison.Ordinal);
                if (at < 0) return;
                string line = e.Data.Substring(at);
                Match ev = Event.Match(line), nm = Name.Match(line);
                if (!ev.Success || !nm.Success) return;
                string name = Unescape(nm.Groups[1].Value), kind = ev.Groups[1].Value;
                lock (sync) {
                    if (!wanted.Contains(name)) return;
                    if (kind == "started") { current = name; sinceChange.Restart(); return; }
                    if (kind != "ok" && kind != "failed" && kind != "ignored") return;
                    wanted.Remove(name);
                    if (current == name) current = null;
                    sinceChange.Restart();
                    var r = new Result { Target = batch.Target, Name = name, Status = kind };
                    Match t = Time.Match(line), o = Out.Match(line);
                    if (t.Success) r.Seconds = double.Parse(t.Groups[1].Value, CultureInfo.InvariantCulture);
                    if (kind == "failed" && o.Success) r.Output = Unescape(o.Groups[1].Value);
                    lock (gate) Results.Add(r);
                }
            };
            bool hung = false; int code;
            lock (gate) {
                if (stopped) return;
                p.Start();
                live.Add(p);
            }
            try {
                p.BeginOutputReadLine(); p.BeginErrorReadLine();
                while (!p.WaitForExit(500)) {
                    lock (sync) hung = sinceChange.ElapsedMilliseconds > stallMs;
                    if (hung) { KillTree(p); break; }
                }
                // A leftover grandchild can hold the pipe open, so do not wait for ever.
                var drain = new Thread(() => { try { p.WaitForExit(); } catch (Exception) { } }) { IsBackground = true };
                drain.Start(); drain.Join(10000);
                code = p.HasExited ? p.ExitCode : -1;
            } finally {
                lock (gate) live.Remove(p);
            }

            lock (sync) lock (gate) {
                if (stopped) return;
                bool anyFailed = Results.Any(r => r.Status == "failed" && r.Target == batch.Target && batch.Names.Contains(r.Name));
                if (wanted.Count > 0) {
                    string tail = string.Join("\n", stderr.ToArray());
                    if (current != null && wanted.Remove(current)) {
                        Results.Add(new Result { Target = batch.Target, Name = current, Status = hung ? "hung" : "crashed",
                            Seconds = sinceChange.Elapsed.TotalSeconds, Output = "exit 0x" + code.ToString("X8") + "\n" + tail });
                        if (wanted.Count > 0) {
                            var rest = new Batch { Target = batch.Target, Exe = batch.Exe, Dir = batch.Dir };
                            rest.Names.AddRange(batch.Names.Where(wanted.Contains));
                            Requeued += rest.Names.Count;
                            queue.Enqueue(rest);
                        }
                    } else {
                        // No test was running, so nothing explains the gap. Do not retry in a loop.
                        foreach (var n in wanted)
                            Results.Add(new Result { Target = batch.Target, Name = n, Status = "missing",
                                Output = "exit 0x" + code.ToString("X8") + "\n" + tail });
                    }
                } else if (code != 0 && !anyFailed) {
                    Anomalies.Add(batch.Target + ": exit 0x" + code.ToString("X8") + " after every test in the batch passed, last " + batch.Names.Last());
                }
            }
            try { Directory.Delete(temp, true); } catch (Exception) { }
        }
    }
}
'@
}

function Build-TestPrograms([string[]]$CargoArgs) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { $output = @(& $cargo @CargoArgs --no-run --message-format=json 2>&1 | ForEach-Object { $_.ToString() }) }
    finally { $code = $LASTEXITCODE; $ErrorActionPreference = $previous }
    $messages = @($output | Where-Object { $_.StartsWith('{') } | ForEach-Object { $_ | ConvertFrom-Json })
    if ($code) {
        $messages | Where-Object { $_.reason -ceq 'compiler-message' -and $_.message.level -ceq 'error' } | ForEach-Object { Write-Host $_.message.rendered }
        $output | Where-Object { !$_.StartsWith('{') } | Select-Object -Last 20 | ForEach-Object { Write-Host $_ }
        throw "Build failed ($code)"
    }
    foreach ($m in $messages) {
        if ($m.reason -cne 'compiler-artifact' -or !$m.executable -or !$m.profile.test) { continue }
        if (@($m.target.kind) -ccontains 'example') { continue }
        $key = if ($m.target.name -ceq 'app') { 'app-bin' } elseif (@($m.target.kind) -contains 'lib') { 'core-lib' } else { "core-test:$($m.target.name)" }
        [pscustomobject]@{ Target = $key; Exe = [string]$m.executable; Dir = Split-Path -Parent ([string]$m.manifest_path) }
    }
}

function Get-CoreTestTargets {
    $previous = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    try { $json = (& $cargo metadata --no-deps --locked --offline --format-version 1 2>$null) -join ''; $code = $LASTEXITCODE }
    finally { $ErrorActionPreference = $previous }
    if ($code) { throw "cargo metadata failed ($code)" }
    $core = @(($json | ConvertFrom-Json).packages | Where-Object { $_.name -ceq 'sheetcore' })
    $names = @($core.targets | Where-Object { @($_.kind) -ccontains 'test' } | ForEach-Object { $_.name })
    if (!$names.Count) { throw 'No sheetcore test targets found' }
    $names
}

# A doc test needs a fenced or indented block in a doc comment. This digest covers every
# line that could open one, with the line before it, because that decides how an
# indented line is read. Empty means the source has forms this check does not follow.
function Get-DocBlockDigest {
    $unknown = [regex]'(?m)/\*[*!][^*/]|/\*[*!]\r?$|#!?\[.*\bdoc\s*=|^\s*doc\s*=\s*("|r#|\w+!)'
    $opener = [regex]'(?m)^[ \t]*//[/!](.*(```|~~~)| *\t| {4,}\S).*$'
    $files = [string[]]@([IO.Directory]::GetFiles((Join-Path $repo 'crates/core/src'), '*.rs', 'AllDirectories'))
    [Array]::Sort($files, [StringComparer]::Ordinal)
    $found = New-Object Text.StringBuilder
    foreach ($file in $files) {
        $text = [IO.File]::ReadAllText($file)
        if ($unknown.IsMatch($text)) { return '' }
        foreach ($m in $opener.Matches($text)) {
            $start = if ($m.Index -gt 1) { $text.LastIndexOf("`n", $m.Index - 2) + 1 } else { 0 }
            [void]$found.Append([IO.Path]::GetFileName($file)).Append("`n").Append($text, $start, $m.Index + $m.Length - $start).Append("`n")
        }
    }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($found.ToString()))) } finally { $sha.Dispose() }
}

function Get-TestNames([object]$Program) {
    Push-Location -LiteralPath $Program.Dir
    try { $lines = @(& $Program.Exe --list --format terse); $code = $LASTEXITCODE } finally { Pop-Location }
    if ($code) { throw "Cannot list tests of $($Program.Target) ($code)" }
    foreach ($line in $lines) { if ($line -cmatch '^(\S+): test$') { $Matches[1] } }
}

function New-Batches([object[]]$Tests, [double]$TargetSeconds, [int]$MaxNames) {
    # Longest first, so a slow test does not start when everything else has finished.
    foreach ($group in ($Tests | Group-Object Target)) {
        $batch = $null; $seconds = 0.0; $length = 0
        foreach ($t in ($group.Group | Sort-Object @{ Expression = 'Seconds'; Descending = $true }, Name)) {
            # Windows limits a command line to 32,767 characters.
            if ($batch -and ($seconds + $t.Seconds -gt $TargetSeconds -or $length + $t.Name.Length -gt 24000 -or $batch.Names.Count -ge $MaxNames)) {
                [pscustomobject]@{ Seconds = $seconds; Batch = $batch }
                $batch = $null
            }
            if (!$batch) {
                $batch = New-Object CellanParallel.Batch
                $batch.Target = $t.Target; $batch.Exe = $t.Exe; $batch.Dir = $t.Dir
                $seconds = 0.0; $length = 0
            }
            $batch.Names.Add($t.Name); $seconds += $t.Seconds; $length += $t.Name.Length + 1
        }
        if ($batch) { [pscustomobject]@{ Seconds = $seconds; Batch = $batch } }
    }
}

function Invoke-Pool([object[]]$Batches, [int]$Count, [string]$Label, [int]$Total) {
    $pool = New-Object CellanParallel.Pool -ArgumentList $tempRoot, $StallSeconds
    $list = New-Object 'System.Collections.Generic.List[CellanParallel.Batch]'
    foreach ($b in $Batches) { $list.Add($b) }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $threads = $pool.Start($list, $Count)
    try {
        $next = 15
        while (@($threads | Where-Object { $_.IsAlive }).Count) {
            Start-Sleep -Milliseconds 200
            if ($timer.Elapsed.TotalSeconds -ge $next) {
                Write-Host ("[{0}] {1}/{2} done, {3} not ok, {4:F0}s" -f $Label, $pool.Done, $Total, $pool.Bad, $timer.Elapsed.TotalSeconds)
                $next += 15
            }
        }
    } finally { $pool.Stop() }
    Write-Host ("[{0}] {1}/{2} done, {3} not ok, {4:F1}s" -f $Label, $pool.Done, $Total, $pool.Bad, $timer.Elapsed.TotalSeconds)
    return $pool
}

$prior = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
$targetRoot = Resolve-CellanVerifyTargetDir $repo
$stateDir = Join-Path $targetRoot 'parallel-tests'
$tempRoot = Join-Path $stateDir ('tmp-' + [guid]::NewGuid().ToString('N'))
$exitCode = 1
Push-Location -LiteralPath $repo
try {
    [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $targetRoot, 'Process')
    [void][IO.Directory]::CreateDirectory($tempRoot)
    $commit = (& git rev-parse HEAD).Trim()
    $dirty = [bool](& git status --porcelain)

    $timer = [Diagnostics.Stopwatch]::StartNew()
    # The app's dependencies switch on extra features in crates that sheetcore also uses,
    # so two cargo commands compile sheetcore twice and run one after the other.
    # One command for both compiles it once and lets the app start without waiting for
    # the core test programs. Its app program is the one a separate app build produces.
    # Core tests are named one by one because --tests would add the app's window test,
    # which is not part of this run. Examples are compiled but not run, as before.
    $coreTargets = @('--lib', '--examples') + @(Get-CoreTestTargets | ForEach-Object { '--test', $_ })
    $appTargets = @('--bin', 'app')
    $packages, $targets = switch ($Suite) {
        'core' { @('-p', 'sheetcore'), $coreTargets }
        'app' { @('-p', 'app', '--no-default-features', '--features', 'glow'), $appTargets }
        'all' { @('-p', 'sheetcore', '-p', 'app', '--no-default-features', '--features', 'app/glow'), ($coreTargets + $appTargets) }
    }
    $programs = @(Build-TestPrograms (@('test', '--locked', '--offline') + $packages + $targets))
    if (!$programs.Count) { throw 'No test programs were built' }
    $buildSeconds = $timer.Elapsed.TotalSeconds
    Write-Host ("Built {0} test programs in {1:F1}s" -f $programs.Count, $buildSeconds)

    # Times from earlier runs in this worktree only decide the order and batch size.
    $timesFile = Join-Path $stateDir 'durations.tsv'
    $known = New-Object 'System.Collections.Generic.Dictionary[string,double]' ([StringComparer]::Ordinal)
    if (Test-Path -LiteralPath $timesFile) {
        foreach ($line in [IO.File]::ReadAllLines($timesFile)) {
            $p = $line.Split("`t")
            if ($p.Count -eq 3) { $known["$($p[0])`t$($p[1])"] = [double]::Parse($p[2], [Globalization.CultureInfo]::InvariantCulture) }
        }
    }
    $tests = @(foreach ($program in $programs) {
        foreach ($name in (Get-TestNames $program)) {
            if ($Filter.Count -and !@($Filter | Where-Object { $name.Contains($_) }).Count) { continue }
            $key = "$($program.Target)`t$name"
            $seconds = if ($known.ContainsKey($key)) { $known[$key] } else { 0.2 }
            [pscustomobject]@{ Target = $program.Target; Name = $name; Exe = $program.Exe; Dir = $program.Dir; Seconds = $seconds
                Exclusive = ($program.Target -cmatch $exclusiveTargets -or $name -cmatch $exclusiveNames) }
        }
    })
    if (!$tests.Count) { throw 'No tests match' }
    $shared = @($tests | Where-Object { !$_.Exclusive })
    $alone = @($tests | Where-Object { $_.Exclusive })

    $deadline = [DateTime]::UtcNow.AddMinutes($WaitMinutes)
    $announced = $false
    while (!$Force) {
        $foreign = @(Get-ForeignTestProcess $targetRoot)
        if (!$foreign.Count) { break }
        if ([DateTime]::UtcNow -ge $deadline) {
            $foreign | ForEach-Object { Write-Host "  $($_.Id) $($_.Path)" }
            throw 'Another worktree is running tests. Both runs share ports 7878-7898 and the CPU, so either could report false failures. Wait, pass -WaitMinutes, or pass -Force.'
        }
        if (!$announced) { Write-Host "Waiting for tests of another worktree: $($foreign[0].Path)"; $announced = $true }
        Start-Sleep -Seconds 5
    }

    $timer.Restart()
    Write-Host ("Running {0} tests in {1} processes, then {2} alone" -f $shared.Count, $Workers, $alone.Count)
    $results = @(); $anomalies = @(); $requeued = 0
    if ($shared.Count) {
        $total = ($shared | Measure-Object Seconds -Sum).Sum
        $planned = @(New-Batches $shared ([Math]::Max(2, $total / ($Workers * 8))) 150 | Sort-Object Seconds -Descending)
        $pool = Invoke-Pool @($planned | ForEach-Object { $_.Batch }) $Workers 'parallel' $shared.Count
        $results += $pool.Results.ToArray(); $anomalies += $pool.Anomalies.ToArray(); $requeued += $pool.Requeued
    }
    if ($alone.Count) {
        $planned = @(New-Batches $alone ([double]::MaxValue) 150)
        $pool = Invoke-Pool @($planned | ForEach-Object { $_.Batch }) 1 'alone' $alone.Count
        $results += $pool.Results.ToArray(); $anomalies += $pool.Anomalies.ToArray(); $requeued += $pool.Requeued
    }

    # A failure next to other processes may come from the load. Ask each test again on its own.
    $bad = @($results | Where-Object { $_.Status -cne 'ok' -and $_.Status -cne 'ignored' })
    $rerun = @{}
    if ($bad.Count) {
        $lookup = @{}
        foreach ($t in $tests) { $lookup["$($t.Target)`t$($t.Name)"] = $t }
        $single = @(foreach ($r in $bad) { (New-Batches @($lookup["$($r.Target)`t$($r.Name)"]) 0 1).Batch })
        $pool = Invoke-Pool $single 1 'rerun' $bad.Count
        foreach ($r in $pool.Results) { $rerun["$($r.Target)`t$($r.Name)"] = $r }
        $anomalies += $pool.Anomalies.ToArray()
    }
    $real = @($bad | Where-Object { $r = $rerun["$($_.Target)`t$($_.Name)"]; !$r -or $r.Status -cne 'ok' })
    $loadOnly = @($bad | Where-Object { $r = $rerun["$($_.Target)`t$($_.Name)"]; $r -and $r.Status -ceq 'ok' })

    # Each listed test must have exactly one result.
    $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)
    $duplicates = @($results | Where-Object { !$seen.Add("$($_.Target)`t$($_.Name)") })
    $lost = @($tests | Where-Object { !$seen.Contains("$($_.Target)`t$($_.Name)") })

    # Doc tests need another build of sheetcore, so a run that found none is reused until
    # a comment that could hold one changes.
    $docs = 'not run'
    if ($Suite -ne 'app' -and !$Filter.Count) {
        $docsFile = Join-Path $stateDir 'no-doc-tests.txt'
        $digest = Get-DocBlockDigest
        if ($digest -and (Test-Path -LiteralPath $docsFile) -and [IO.File]::ReadAllText($docsFile) -ceq $digest) {
            $docs = 'none in the source (doc comments unchanged since the last doc test run)'
        } else {
            $previous = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
            try { $docOutput = @(& $cargo test --locked --offline -p sheetcore --doc 2>&1 | ForEach-Object { $_.ToString() }); $docCode = $LASTEXITCODE }
            finally { $ErrorActionPreference = $previous }
            $docs = [string](@($docOutput -cmatch '^test result: ') | Select-Object -Last 1)
            if ($docCode -or !$docs) { $docOutput | Select-Object -Last 40 | ForEach-Object { Write-Host $_ }; $anomalies += "doc tests failed ($docCode)" }
            elseif ($digest -and $docs -cmatch '^test result: ok\. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out') { [IO.File]::WriteAllText($docsFile, $digest) }
        }
    }
    $testSeconds = $timer.Elapsed.TotalSeconds

    foreach ($r in $results) { if ($r.Status -ceq 'ok') { $known["$($r.Target)`t$($r.Name)"] = $r.Seconds } }
    [IO.File]::WriteAllLines($timesFile, [string[]]@($known.GetEnumerator() | ForEach-Object { $_.Key + "`t" + $_.Value.ToString([Globalization.CultureInfo]::InvariantCulture) }))
    $runDir = Join-Path $stateDir ([DateTime]::Now.ToString('yyyyMMdd-HHmmss') + '-' + $commit.Substring(0, 8))
    [void][IO.Directory]::CreateDirectory($runDir)
    [IO.File]::WriteAllLines((Join-Path $runDir 'results.tsv'), [string[]]@($results | Sort-Object Target, Name | ForEach-Object {
        $again = $rerun["$($_.Target)`t$($_.Name)"]
        ($_.Target, $_.Name, $_.Status, $_.Seconds.ToString([Globalization.CultureInfo]::InvariantCulture), $(if ($again) { $again.Status } else { '' })) -join "`t"
    }))
    if ($bad.Count) {
        [IO.File]::WriteAllText((Join-Path $runDir 'failures.txt'), (@(foreach ($r in $bad) {
            $again = $rerun["$($r.Target)`t$($r.Name)"]
            "==== $($r.Target) $($r.Name)`nfirst run: $($r.Status)`n$($r.Output)`nalone: $(if ($again) { $again.Status + "`n" + $again.Output } else { 'no result' })`n"
        }) -join "`n"))
    }
    $passed = @($results | Where-Object { $_.Status -ceq 'ok' }).Count
    $ignored = @($results | Where-Object { $_.Status -ceq 'ignored' }).Count
    [ordered]@{
        commit = $commit; dirty = $dirty; suite = $Suite; filter = $Filter; workers = $Workers; forced = [bool]$Force
        build_seconds = [Math]::Round($buildSeconds, 1); test_seconds = [Math]::Round($testSeconds, 1)
        listed = $tests.Count; passed = $passed; ignored = $ignored; doc_tests = $docs; requeued = $requeued
        failed = @($real | ForEach-Object { "$($_.Target) $($_.Name)" })
        passed_only_alone = @($loadOnly | ForEach-Object { "$($_.Target) $($_.Name)" })
        without_result = @($lost | ForEach-Object { "$($_.Target) $($_.Name)" })
        anomalies = $anomalies
    } | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $runDir 'summary.json') -Encoding UTF8

    Write-Host ''
    Write-Host ("{0} listed, {1} passed, {2} ignored, {3} failed, {4} passed only when rerun alone. Tests took {5:F0}s." -f $tests.Count, $passed, $ignored, $real.Count, $loadOnly.Count, $testSeconds)
    if ($docs -cne 'not run') { Write-Host "Doc tests: $docs" }
    foreach ($r in $real) { Write-Host "FAILED ($($r.Status)) $($r.Target) $($r.Name)" -ForegroundColor Red }
    foreach ($r in $loadOnly) { Write-Host "ONLY IN PARALLEL ($($r.Status)) $($r.Target) $($r.Name)" -ForegroundColor Yellow }
    foreach ($t in $lost) { Write-Host "NO RESULT $($t.Target) $($t.Name)" -ForegroundColor Red }
    foreach ($a in $anomalies) { Write-Host "ANOMALY $a" -ForegroundColor Red }
    if ($duplicates.Count) { Write-Host "DUPLICATE RESULTS $($duplicates.Count)" -ForegroundColor Red }
    Write-Host "Records: $runDir"
    Write-Host 'Development check only. It does not replace verify-main.ps1.'
    $exitCode = if ($real.Count -or $lost.Count -or $duplicates.Count -or $anomalies.Count) { 1 } elseif ($loadOnly.Count) { 3 } else { 0 }
} finally {
    if ($null -eq $prior) { Remove-Item -LiteralPath 'Env:CARGO_TARGET_DIR' -ErrorAction SilentlyContinue }
    else { [Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $prior, 'Process') }
    if ((Split-Path -Parent ([IO.Path]::GetFullPath($tempRoot))) -eq [IO.Path]::GetFullPath($stateDir) -and (Test-Path -LiteralPath $tempRoot)) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    Pop-Location
}
exit $exitCode
