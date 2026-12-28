<#
.SYNOPSIS
    CELLAN PGO（Profile-Guided Optimization）热路径样本采集与合并脚本。

.DESCRIPTION
    在干净工作树内按 release 配置采集 PGO 样本。
      1. 定位本机 Rust 工具链的 llvm-profdata.exe（需已安装 llvm-tools-preview）；
      2. 使用 -C profile-generate=<profraw_dir>（保留 +crt-static 与 target-cpu=x86-64-v3）构建插桩产物；
      3. 运行 sheetcore 核心压测（perf_wave_bench + perf_probe）采集核心引擎与 OOXML 读写样本；
      4. 构建插桩 app.exe（cargo build --release --features wgpu,glow），
         在隔离的 LOCALAPPDATA/TEMP 环境下打开真实公式工作簿并驱动 120 帧滚动/排版/DX12 渲染后自动退出；
      5. 调用 llvm-profdata merge 合并生成 cellan.profdata（scripts\publish.ps1 发版时会自动检测并启用）。

.EXAMPLE
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\pgo_collect.ps1

.EXAMPLE
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\pgo_collect.ps1 -SkipAppBench -BenchFilter date_format
#>
param(
    [string]$WorkDir = "",
    [string]$Output = "",
    [string]$BenchFilter = "",
    [switch]$SkipCoreBench,
    [switch]$SkipAppBench,
    [switch]$Online,
    [switch]$Help
)

$ErrorActionPreference = "Stop"

function Show-Usage {
    @"
CELLAN PGO Profile Collector (scripts/pgo_collect.ps1)

用法:
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\pgo_collect.ps1 [参数]

参数:
  -WorkDir <目录>      训练数据父目录。默认使用本树 target\pgo 下的独立子目录。路径不能含空白。
  -Output <文件>       指定全新的 .profdata 路径，旁边会生成同名 .json 完成记录。
  -BenchFilter <名称>  仅运行匹配的 perf_wave_bench 子项（留空运行全套）
  -SkipCoreBench       跳过 sheetcore perf_wave_bench 采集
  -SkipAppBench        跳过 app.exe (wgpu+glow) 渲染与滚动采集
  -Online              允许 Cargo 联网解析（默认附加 --offline --locked）
  -Help                显示本帮助信息

前置要求:
  rustup component add llvm-tools-preview

默认完整采集按提交存入主仓库 .worktrees\.release-cache\pgo。正式编译自动选择同提交、同工具链的完整结果。
限定范围或自选目录时，使用日志中输出的完整路径传给 -PgoProfdata。保留相邻的 .json 完成记录。
  powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\publish.ps1 "" "<更新说明>"
"@ | Write-Host
}

if ($Help) {
    Show-Usage
    exit 0
}

function Find-LlvmProfdata {
    $sysroot = (& rustc --print sysroot).Trim()
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($sysroot)) {
        throw "Unable to run 'rustc --print sysroot'. Ensure the Rust MSVC toolchain is installed."
    }
    $hostTriple = ""
    foreach ($line in (& rustc -vV)) {
        if ($line -match '^host:\s*(\S+)') {
            $hostTriple = $Matches[1]
            break
        }
    }
    $candidates = @()
    if ($hostTriple) {
        $candidates += Join-Path $sysroot "lib\rustlib\$hostTriple\bin\llvm-profdata.exe"
    }
    $cmd = Get-Command llvm-profdata -ErrorAction SilentlyContinue
    if ($cmd) {
        $candidates += $cmd.Source
    }
    $candidates += @(
        "C:\Program Files\LLVM\bin\llvm-profdata.exe",
        "C:\Program Files (x86)\LLVM\bin\llvm-profdata.exe"
    )
    foreach ($p in $candidates) {
        if ($p -and (Test-Path -LiteralPath $p)) {
            return (Resolve-Path -LiteralPath $p).Path
        }
    }
    throw @"
Cannot find llvm-profdata.exe in Rust sysroot ($sysroot) or PATH.
Install the Rust LLVM tools component first:
  rustup component add llvm-tools-preview
"@
}

$repoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'performance-report.ps1')
. (Join-Path $PSScriptRoot 'pgo-profile.ps1')
Set-StrictMode -Version 3

function Invoke-TrainingApp([string]$Exe, [string]$Book, [string]$Log) {
    $env:SC_SCROLL_PROBE = '1'
    $env:SC_SCROLL_EXIT = '1'
    $env:SC_AUTO_SHARE = '0'
    $env:SC_NO_CLOSE_PROMPT = '1'
    $env:SC_NO_OPEN_DIALOG = '1'
    $proc = Start-Process -FilePath $Exe -ArgumentList ('"' + $Book + '"') -PassThru -WindowStyle Hidden -RedirectStandardError $Log
    try {
        if (!$proc.WaitForExit(45000)) {
            if (!$proc.HasExited) { $proc.Kill(); $proc.WaitForExit() }
            throw 'Training app timed out'
        }
        $proc.WaitForExit()
        if ($proc.ExitCode) { throw "Training app returned $($proc.ExitCode)" }
    } finally { $proc.Dispose() }
    if (![regex]::IsMatch([IO.File]::ReadAllText($Log), '(?m)^\[scroll\].* n=120\b.*update\(\) n=120\b')) {
        throw 'Training app did not finish the scroll probe'
    }
}

function Invoke-TrainingWave([string]$Exe, [array]$WaveArgs, [string]$Discard, $Step) {
    # Never merge compiler probes, benchmark enumeration or a previous run.
    $dest = $env:LLVM_PROFILE_FILE
    try {
        $env:LLVM_PROFILE_FILE = $Discard
        $names = @(& $Exe --list @WaveArgs)
        if ($LASTEXITCODE -or $names.Count -ne 1) { throw 'No matching core workload' }
        $Step.selected = [array]($names[0] | ConvertFrom-Json)
    } finally { $env:LLVM_PROFILE_FILE = $dest }
    $results = @(& $Exe @WaveArgs)
    if ($LASTEXITCODE) { throw "Training benchmark failed ($LASTEXITCODE)" }
    $Step.measured = @(foreach ($line in $results) {
        if ($line -cmatch '^PERF_WAVE_JSON:\s*(.+)$') {
            $record = ConvertFrom-Json $Matches[1]
            Assert-CellanBenchmarkMetrics $record.bench $record.metrics
            $record.bench
        }
    })
    Assert-CellanPgoCases $Step.selected $Step.measured $BenchFilter
}

function Invoke-TrainingFixture([string]$Exe, [string]$Book, $Step) {
    if (Test-Path -LiteralPath $Book) { throw 'Training input already exists' }
    $rows = @(& $Exe --one 100000 mixed)
    if ($LASTEXITCODE -or $rows.Count -ne 1) { throw "Training input failed ($LASTEXITCODE)" }
    $record = ConvertFrom-Json $rows[0]
    if ($record.PSObject.Properties['error'] -or $record.kind -cne 'mixed' -or $record.cells -ne 100000 -or
        $record.source_rows -ne 256 -or $record.save_ms -lt 0 -or $record.save2_ms -lt 0 -or
        $record.fixture_bytes -le 0 -or $record.fixture_bytes -ne (Get-Item -LiteralPath $Book).Length) {
        throw 'Unverified training input'
    }
    $Step.kind = $record.kind
    $Step.cells = $record.cells
    $Step.bytes = $record.fixture_bytes
    $Step.sha256 = Get-CellanFileSha256 $Book
}

$plan = @(Get-CellanPgoPlan (!$SkipCoreBench) (!$SkipAppBench) $BenchFilter)
$envPattern = '^(PATH|CARGO_TARGET_DIR|TEMP|TMP|TMPDIR|LOCALAPPDATA|APPDATA|LLVM_PROFILE_FILE|SC_.*)$'
$saved = @{}
foreach ($item in Get-ChildItem Env:) {
    if ($item.Name -match $envPattern) { $saved[$item.Name] = $item.Value }
}
Push-Location -LiteralPath $repoRoot
$flags = Save-AndClearCargoBuildEnv
try {
    Ensure-CellanCargoPath
    $head = Get-CellanCandidateState $repoRoot
    if ($head.git_dirty) { throw 'Training requires a clean candidate checkout' }
    $commit = $head.commit
    $compiler = Get-CellanPgoCompiler
    $llvmProfdata = Find-LlvmProfdata
    $runId = [guid]::NewGuid().ToString('N')
    $local = Join-Path $repoRoot "target\pgo\$runId"
    $work = $local
    if ($WorkDir) { $work = Join-Path ($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($WorkDir)) $runId }
    if (!$Output) {
        $Output = if ($WorkDir -or $BenchFilter -or $SkipCoreBench -or $SkipAppBench) {
            Join-Path $work 'cellan.profdata'
        } else {
            Join-Path (Get-CellanPgoStore $repoRoot $commit) "$runId\cellan.profdata"
        }
    }
    $out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
    foreach ($path in $local,$work,$out) {
        if (!(Test-CellanPgoCompilerPath $path)) { throw 'PGO paths cannot contain whitespace' }
    }
    if ((Test-Path -LiteralPath $out) -or (Test-Path -LiteralPath "$out.json")) { throw 'Use a fresh PGO output path' }
    $target = Join-Path $local 'target'
    $tmp = Join-Path $work 'tmp'
    $discard = Join-Path $work 'unmeasured'
    $book = Join-Path $tmp 'qa07-mixed-100000.xlsx'
    foreach ($dir in $target,$tmp,$discard,(Join-Path $tmp 'local'),(Join-Path $tmp 'roaming')) {
        [void][IO.Directory]::CreateDirectory($dir)
    }
    foreach ($name in $saved.Keys) {
        if ($name -match '^SC_') { [Environment]::SetEnvironmentVariable($name,$null,'Process') }
    }
    $env:CARGO_TARGET_DIR = $target
    $env:TEMP = $env:TMP = $env:TMPDIR = $env:SC_PERF_DIR = $tmp
    $env:LOCALAPPDATA = Join-Path $tmp 'local'
    $env:APPDATA = Join-Path $tmp 'roaming'
    $env:LLVM_PROFILE_FILE = $ignoreRaw = Join-Path $discard 'ignored-%p-%m.profraw'
    $env:RUSTFLAGS = "-C target-feature=+crt-static -C target-cpu=x86-64-v3 -C profile-generate=$discard"
    $flagsBuild = @('build','--release','--locked')
    if (!$Online) { $flagsBuild += '--offline' }
    $examples = @('-p','sheetcore')
    if ('wave' -in $plan) { $examples += @('--example','perf_wave_bench') }
    if ('fixture' -in $plan) { $examples += @('--example','perf_probe') }
    Write-Host "[pgo] Training $commit in $work ($plan)"
    & cargo @flagsBuild @examples
    if ($LASTEXITCODE) { throw "Failed to build training examples ($LASTEXITCODE)" }
    if ('app' -in $plan) {
        & cargo @flagsBuild -p app --features 'wgpu,glow'
        if ($LASTEXITCODE) { throw "Failed to build training app ($LASTEXITCODE)" }
    }
    Assert-CellanCandidate $repoRoot $commit 'PGO build'
    $steps = @()
    $rawFiles = @()
    foreach ($phase in $plan) {
        $raw = Join-Path $work $phase
        [void](New-Item -ItemType Directory -Path $raw)
        $env:LLVM_PROFILE_FILE = Join-Path $raw 'cellan-%p-%m.profraw'
        $step = [ordered]@{name=$phase}
        switch ($phase) {
            'wave' {
                $waveArgs = @()
                if ($BenchFilter) { $waveArgs = @('--filter',$BenchFilter) }
                Invoke-TrainingWave (Join-Path $target 'release\examples\perf_wave_bench.exe') $waveArgs $ignoreRaw $step
            }
            'fixture' { Invoke-TrainingFixture (Join-Path $target 'release\examples\perf_probe.exe') $book $step }
            'app' {
                $step.input = Get-CellanFileSha256 $book
                if ($step.input -cne $steps[-1].sha256) { throw 'Training workbook changed before app launch' }
                Invoke-TrainingApp (Join-Path $target 'release\app.exe') $book (Join-Path $tmp 'scroll.log')
                $step.frames = 120
            }
        }
        $files = @(Get-ChildItem -LiteralPath $raw -Filter '*.profraw' -File)
        if (!$files.Count -or @($files | Where-Object { !$_.Length }).Count) { throw "No complete raw data for $phase" }
        $step.files = @($files | ForEach-Object { "$runId/$phase/$($_.Name)" })
        $steps += $step
        $rawFiles += $files.FullName
    }

    # Publish an immutable pair. A profile without its matching receipt is never consumed.
    $env:LLVM_PROFILE_FILE = $ignoreRaw
    $folder = Split-Path -Parent $out
    [void][IO.Directory]::CreateDirectory($folder)
    $staged = Join-Path $folder "$runId.profdata.part"
    & $llvmProfdata merge -o $staged @rawFiles
    if ($LASTEXITCODE) { throw "llvm-profdata merge failed ($LASTEXITCODE)" }
    $receipt = [ordered]@{
        schema=1; complete=$true; run=$runId; commit=$commit; compiler=$compiler
        target='x86_64-pc-windows-msvc/x86-64-v3/crt-static'
        core=(!$SkipCoreBench); app=(!$SkipAppBench); filter=$BenchFilter
        steps=$steps; sha256=(Get-CellanFileSha256 $staged)
    }
    Assert-CellanPgoProfile $staged $receipt $commit $compiler
    Assert-CellanCandidate $repoRoot $commit 'PGO merge'
    [IO.File]::WriteAllText("$staged.json", ($receipt | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))
    [IO.File]::Move($staged,$out)
    [IO.File]::Move("$staged.json","$out.json")
    Write-Host "[pgo] Completed $($rawFiles.Count) training streams. Profile: $out"
} finally {
    foreach ($name in @(Get-ChildItem Env: | ForEach-Object Name)) {
        if ($name -match $envPattern -and !$saved.ContainsKey($name)) {
            [Environment]::SetEnvironmentVariable($name,$null,'Process')
        }
    }
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name,$saved[$name],'Process') }
    Restore-CargoBuildEnv $flags
    Pop-Location
}
