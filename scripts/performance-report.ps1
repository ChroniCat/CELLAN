#requires -Version 5.1
# Shared admission, comparison and archiving helpers. Dot-sourcing never runs tests.
. (Join-Path $PSScriptRoot 'performance-inventory.ps1')

function Invoke-CellanPerformanceAdmission {
    param([string]$Commit, [string]$Directory)
    $ErrorActionPreference = 'Stop'
    foreach ($name in @('test-performance-inventory','test-shared-performance-results','test-blindspot-performance-results','test-performance-report')) {
        & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "$name.ps1") | Out-Host
        if ($LASTEXITCODE) { throw "Performance checks failed: $name" }
    }
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'test-performance.ps1') -ExpectedCommit $Commit -OutDirectory $Directory | Out-Host
    if ($LASTEXITCODE) { throw "Performance admission failed. See $Directory" }
    $result = Read-CellanPerformanceReference (Join-Path $Directory 'report.json')
    Assert-CellanReferenceCoverage $result
    if ($result.commit -cne $Commit -or $result.needs_confirmation -or !$result.runs.Count -or
        !$result.metrics.PSObject.Properties['shared.frame_p95_ms']) {
        throw 'Incomplete performance admission'
    }
    return $result.verdict
}

function Test-CellanPerformanceImpact([string[]]$Paths) {
    foreach ($path in $Paths) {
        # Both sides of a rename are supplied by git diff --no-renames.
        if ($path -match '^(crates/|vendor/|assets/|\.cargo/|Cargo\.(toml|lock)$|rust-toolchain|scripts/(arch-baseline|verify-main|publish|test-data-integrity|.*performance.*)\.ps1$|docs/(architecture-baseline-m0|performance-.*)\.json$)') {
            return $true
        }
    }
    return $false
}

function Ensure-CellanCargoPath {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if (!(Test-Path -LiteralPath $cargoBin)) { return }
    $current = [Environment]::GetEnvironmentVariable('PATH', 'Process')
    $parts = @()
    if ($current) {
        $parts = @($current -split [IO.Path]::PathSeparator | Where-Object { $_ })
    }
    $normBin = [IO.Path]::GetFullPath($cargoBin).TrimEnd('\', '/')
    foreach ($p in $parts) {
        try {
            if ([IO.Path]::GetFullPath($p).TrimEnd('\', '/').Equals($normBin, [System.StringComparison]::OrdinalIgnoreCase)) {
                return
            }
        } catch {
            if ($p.TrimEnd('\', '/').Equals($normBin, [System.StringComparison]::OrdinalIgnoreCase)) {
                return
            }
        }
    }
    $next = if ($current) { "$cargoBin$([IO.Path]::PathSeparator)$current" } else { $cargoBin }
    [Environment]::SetEnvironmentVariable('PATH', $next, 'Process')
}

function Get-CellanPerformanceEnvironment {
    Ensure-CellanCargoPath
    $cpu = (Get-ItemProperty -LiteralPath 'HKLM:\HARDWARE\DESCRIPTION\System\CentralProcessor\0' -Name ProcessorNameString).ProcessorNameString.Trim()
    $memory = (Get-CimInstance -ClassName Win32_ComputerSystem -Property TotalPhysicalMemory -ErrorAction Stop).TotalPhysicalMemory
    $rust = & rustc --version
    if ($LASTEXITCODE -or !$rust -or !$cpu -or !$memory) { throw 'Cannot establish performance environment' }
    $data = [ordered]@{
        cpu = $cpu
        processors = [Environment]::ProcessorCount
        ram_gib = [math]::Round($memory / 1GB)
        os = [Environment]::OSVersion.VersionString
        rustc = [string]$rust
        build = 'wave-release+shared-bench/glow/lto-off/codegen-32/v1'
    }
    # Compare build inputs without exporting paths, flags, host names or other environment variables.
    $flags = @(Get-ChildItem Env: | Where-Object {
        $_.Name -match '^(RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_TARGET|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_.*_RUSTFLAGS|CARGO_PROFILE_(RELEASE|BENCH)_.*)$'
    } | Sort-Object Name | ForEach-Object { $_.Name + '=' + $_.Value })
    $signature = (@($data.Values) + $flags) -join "`n"
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $data.id = [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($signature))).Replace('-', '').ToLowerInvariant()
    } finally { $sha.Dispose() }
    [pscustomobject]$data
}

function Get-CellanWaveMetrics($Wave) {
    Assert-CellanPerformanceInventory -Performance $Wave.perf
    $metrics = [ordered]@{}
    foreach ($group in 'core_wave_benches','app_wave_benches') {
        foreach ($bench in $Wave.perf.$group.PSObject.Properties) {
            foreach ($field in $bench.Value.PSObject.Properties) {
                if (Get-CellanMetricUnit -Name $field.Name) {
                    $metrics.Add(($bench.Name + '.' + $field.Name), [double]$field.Value)
                }
            }
        }
    }
    return $metrics
}

function Get-CellanSharedMetricNames {
    @(
        'full_peak_ms','one_peak_ms','bulk_peak_ms','all_peak_ms',
        'full_wall_ms','one_wall_ms','bulk_wall_ms','all_wall_ms',
        'frame_p95_ms','converge_p95_ms','frame_peak_ms','switch_peak_ms','edit_peak_ms','rss_peak_mb'
    )
}

function Add-CellanSharedMetrics([Collections.IDictionary]$Metrics, $Shared) {
    if ($Shared.schema_version -ne 1 -or $Shared.rows -ne 250000 -or $Shared.rounds -ne 5 -or $Shared.seconds -ne 60) {
        throw 'Different shared performance workload'
    }
    foreach ($name in (Get-CellanSharedMetricNames)) {
        $value = $Shared.metrics.$name
        if ($null -eq $value -or $value -is [bool] -or $value -is [string] -or $value -lt 0 -or
            [double]::IsNaN($value) -or [double]::IsInfinity($value)) { throw "Invalid shared metric $name" }
        $Metrics.Add("shared.$name", [double]$value)
    }
}

function Get-CellanRequiredMetricNames([switch]$WaveOnly) {
    $contract = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\docs\architecture-baseline-m0.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $required = @((Get-CellanWaveMetrics $contract).Keys)
    if (!$WaveOnly) { $required += @(Get-CellanSharedMetricNames | ForEach-Object { "shared.$_" }) }
    $required
}

function Assert-CellanReferenceCoverage($Reference, [switch]$WaveOnly) {
    $required = @(Get-CellanRequiredMetricNames -WaveOnly:$WaveOnly)
    $names = @(Get-CellanInventoryKeys $Reference.metrics 'reference metrics')
    foreach ($key in $required) {
        if ($key -cnotin $names) { throw "Missing required reference metric $key" }
    }
    foreach ($key in $names) {
        $n = $Reference.metrics.$key
        if ($key -cnotmatch '^[a-z0-9_]+\.[a-z0-9_]+$' -or
            ($n -isnot [int] -and $n -isnot [long] -and $n -isnot [double] -and $n -isnot [decimal]) -or
            ($n -lt 0 -and $key -notlike '*.rss_delta_mb') -or [double]::IsNaN($n) -or [double]::IsInfinity($n)) {
            throw "Invalid reference metric $key"
        }
    }
}

function Read-CellanPerformanceReference([string]$Path) {
    $ref = Get-Content -LiteralPath $Path -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    if ($ref.PSObject.Properties['perf']) {
        # M0 was assembled in two commits. Its historical machine metadata is incomplete.
        $id = if ($ref.PSObject.Properties['perf_baseline_commit']) { $ref.perf_baseline_commit } else { $ref.commit }
        $ref = [pscustomobject]@{
            commit = $id
            environment = [pscustomobject]@{id='legacy'}
            metrics = [pscustomobject](Get-CellanWaveMetrics $ref)
            legacy_wave_only = $true
        }
    } elseif ($ref.schema_version -ne 1 -or $ref.environment.id -cnotmatch '^[0-9a-f]{64}$') {
        throw "Invalid performance reference $Path"
    } elseif ($ref.PSObject.Properties['reference_runs']) {
        if ($ref.reference_runs -ne 3 -or $ref.measured_utc.Count -ne 3) { throw "Incomplete reference $Path" }
    } elseif ($ref.dirty -isnot [bool] -or $ref.dirty -or $ref.verdict -cnotin 'GO','GO_WITH_WARNINGS' -or
              $ref.needs_confirmation -isnot [bool] -or $ref.needs_confirmation -or
              $ref.runs -isnot [array] -or $ref.runs.Count -notin 1,3) {
        throw "Unsuccessful or unfinished performance report $Path"
    }
    if ($ref.commit -cnotmatch '^[0-9a-f]{40}$' -or !$ref.metrics) { throw "Missing reference identity or metrics in $Path" }
    return $ref
}

function Get-CellanPerformanceRoot([string]$Repo) {
    $common = & git -C $Repo rev-parse --path-format=absolute --git-common-dir
    if ($LASTEXITCODE -or !$common) { throw 'Cannot locate the main checkout' }
    return Split-Path -Parent $common
}

function Get-CellanSharedVerifyTargetDir([string]$Repo) {
    $root = Get-CellanPerformanceRoot $Repo
    return [IO.Path]::GetFullPath((Join-Path $root '.worktrees\.release-cache\verify-target'))
}

function Resolve-CellanVerifyTargetDir([string]$Repo) {
    $current = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
    if (![string]::IsNullOrWhiteSpace($current)) {
        return [IO.Path]::GetFullPath($current)
    }
    return Get-CellanSharedVerifyTargetDir $Repo
}

function Get-CellanPreviousRelease([string]$Repo) {
    # The official release workflow archives dist/CELLAN after acceptance.
    # Select only that SHA, never the newest development report or file timestamp.
    $root = Get-CellanPerformanceRoot $Repo
    $version = Join-Path $root 'dist\CELLAN\版本.txt'
    $historical = Join-Path $Repo 'docs\performance-stable-v2.5.json'
    $id = ''
    if (Test-Path -LiteralPath $version -PathType Leaf) {
        $info = [IO.File]::ReadAllText($version)
        if ($info -cnotmatch '(?m)^Git: ([a-f0-9]{40})\r?$') { throw 'Missing Git commit in the release archive' }
        $id = $Matches[1]
        $registered = Join-Path $root "dist\performance\$id.json"
        if (Test-Path -LiteralPath $registered -PathType Leaf) {
            $saved = Read-CellanPerformanceReference $registered
            if ($saved.commit -cne $id) { throw 'Archived performance report belongs to another commit' }
            return $saved
        }
    }
    if (Test-Path -LiteralPath $historical -PathType Leaf) {
        $saved = Read-CellanPerformanceReference $historical
        if (!$id) {
            $saved | Add-Member -NotePropertyName bundled_fallback -NotePropertyValue $true
            return $saved
        }
        if ($saved.commit -ceq $id) { return $saved }
    }
}

function Save-CellanReleasePerformance([string]$Repo, [string]$Commit, [string]$ReportPath) {
    $sample = Read-CellanPerformanceReference $ReportPath
    Assert-CellanReferenceCoverage $sample
    if ($sample.commit -cne $Commit -or $sample.needs_confirmation) { throw 'Publication and performance report differ' }
    $store = Join-Path (Get-CellanPerformanceRoot $Repo) 'dist\performance'
    [void][IO.Directory]::CreateDirectory($store)
    $archived = Join-Path $store "$Commit.json"
    if (!(Test-Path -LiteralPath $archived)) {
        $temp = "$archived.$([guid]::NewGuid().ToString('N')).tmp"
        [IO.File]::Copy($ReportPath, $temp, $false)
        if ((Get-FileHash -LiteralPath $temp).Hash -ne (Get-FileHash -LiteralPath $ReportPath).Hash) { throw 'Performance archive copy failed' }
        [IO.File]::Move($temp, $archived)
    }
    $existing = Read-CellanPerformanceReference $archived
    Assert-CellanReferenceCoverage $existing
    if ($existing.commit -cne $Commit) { throw 'Existing archive commit mismatch' }
    Write-Host "Release performance reference: $archived"
}

function Get-CellanMedianMetrics([object[]]$Runs) {
    if ($Runs.Count -notin 1,3) { throw 'Expected one run or three confirmation runs' }
    $result = [ordered]@{}
    $names = $Runs[0].metrics.PSObject.Properties.Name
    foreach ($run in $Runs) {
        if ((($run.metrics.PSObject.Properties.Name | Sort-Object) -join ',') -cne (($names | Sort-Object) -join ',')) {
            throw 'Metric inventory changed across runs'
        }
    }
    foreach ($name in $names) {
        $values = @($Runs | ForEach-Object { [double]$_.metrics.$name } | Sort-Object)
        $result.Add($name, $values[[int][math]::Floor($values.Count / 2)])
    }
    [pscustomobject]$result
}


function Read-CellanCalibrations([string]$Path) {
    $cfg = Get-Content -LiteralPath $Path -Raw -Encoding UTF8 -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
    if ($cfg.schema_version -ne 1 -or $cfg.rules -isnot [array]) { throw 'Invalid performance calibration file' }
    if (!$cfg.rules.Count) { return }
    $known = @(Get-CellanRequiredMetricNames)
    $seen = @{}
    foreach ($rule in $cfg.rules) {
        if ($rule.environment -cnotmatch '^[0-9a-f]{64}$' -or $rule.commit -cnotmatch '^[0-9a-f]{40}$' -or
            $rule.metrics -isnot [array] -or !$rule.metrics.Count) { throw 'Invalid performance calibration rule' }
        foreach ($name in $rule.metrics) {
            if ($name -isnot [string] -or $name -cnotin $known) { throw "Unknown calibration metric: $name" }
            $key = "$($rule.commit)/$($rule.environment)/$name"
            if ($seen.ContainsKey($key)) { throw "Duplicate calibration metric: $key" }
            $seen[$key] = $true
        }
        $rule
    }
}

function Compare-CellanPerformance {
    param($Metrics, $Environment, $Reference, [object[]]$Runs, [string[]]$Calibrated = @())
    $same = $null -ne $Reference -and $Reference.environment.id -ceq $Environment.id
    foreach ($property in $Metrics.PSObject.Properties) {
        $name = $property.Name
        $current = [double]$property.Value
        $unit = Get-CellanMetricUnit ($name.Split('.')[-1])
        if (!$unit) { throw "Unknown performance unit for $name" }
        $limit = if ($unit -eq 'mb') { 15 } else { 10 }
        $before = $null
        $change = $null
        $state = 'NO_BASELINE'
        if ($null -ne $Reference -and $Reference.metrics.PSObject.Properties[$name]) {
            $value = $Reference.metrics.$name
            if ($null -eq $value -or $value -is [string] -or $value -is [bool] -or
                [double]::IsNaN($value) -or [double]::IsInfinity($value) -or
                ($value -lt 0 -and $name -notlike '*.rss_delta_mb')) {
                throw "Invalid baseline metric $name"
            }
            $before = [double]$value
            if (!$same) { $state = 'ENVIRONMENT' }
            elseif ($before -le 0 -or ($name -like '*.rss_delta_mb' -and $current -le 0)) { $state = 'NONPOSITIVE' }
            elseif ($unit -eq 'ms' -and $before -lt 1) { $state = 'SMALL' }
            else {
                $pct = 100 * ($current - $before) / $before
                $change = [math]::Round($pct, 3)
                $state = 'OK'
                # Use a strict decimal comparison on every trial, including 1.20 -> 1.32 ms.
                $over = @($Runs | Where-Object { Test-CellanPerformanceLimit $_.metrics.$name $before $limit })
                if (Test-CellanPerformanceLimit $current $before $limit) {
                    $state = 'WARN'
                    if ($name -cin $Calibrated) {
                        if ($Runs.Count -eq 1) { $state = 'RECHECK' }
                        elseif ($over.Count -eq 3) { $state = 'FAIL' }
                    }
                } elseif ($over.Count) {
                    $state = 'TRANSIENT'
                }
            }
        }
        [pscustomobject]@{
            metric=$name; unit=$unit; baseline=$before; current=$current; change_pct=$change
            limit_pct=$limit; state=$state
        }
    }
}

function New-CellanPerformanceReport {
    param([string]$Commit, [bool]$Dirty, $Environment, [object[]]$Runs, $Fixed, $Stable, [array]$Calibrations = @())
    $metrics = Get-CellanMedianMetrics $Runs
    $comparisons = [ordered]@{}
    $verdict = 'GO'
    $confirm = $false
    foreach ($kind in 'fixed','stable') {
        $source = if ($kind -eq 'fixed') { $Fixed } else { $Stable }
        $id = if ($null -ne $source) { $source.commit } else { '' }
        $rules = @($Calibrations | Where-Object { $_.environment -ceq $Environment.id -and $_.commit -ceq $id })
        $enabled = @($rules | ForEach-Object { $_.metrics })
        foreach ($key in $enabled) {
            if (!$metrics.PSObject.Properties[$key] -or !$source.metrics.PSObject.Properties[$key]) {
                throw "Missing calibrated performance metric $kind $key"
            }
        }
        $rows = @(Compare-CellanPerformance $metrics $Environment $source $Runs $enabled)
        $warnings = @($rows | Where-Object state -in @('WARN','RECHECK','FAIL')).Count
        $transient = @($rows | Where-Object state -eq 'TRANSIENT').Count
        $incomplete = @($rows | Where-Object state -in @('NO_BASELINE','ENVIRONMENT')).Count
        if ($rows.state -contains 'RECHECK') { $confirm = $true }
        if ($rows.state -contains 'FAIL') { $verdict = 'NO-GO' }
        if ($verdict -eq 'GO' -and ($warnings -or $transient -or $incomplete -or $Dirty)) { $verdict = 'GO_WITH_WARNINGS' }
        $comparisons[$kind] = [ordered]@{
            bundled_fallback=($null -ne $source -and $null -ne $source.PSObject.Properties['bundled_fallback'])
            commit=$id; compared=@($rows | Where-Object { $null -ne $_.change_pct }).Count
            warnings=$warnings; transient=$transient; unverified=$incomplete; rows=$rows
        }
    }
    [pscustomobject][ordered]@{
        schema_version=1; commit=$Commit; dirty=$Dirty; timestamp_utc=[datetime]::UtcNow.ToString('o')
        environment=$Environment; verdict=$verdict; needs_confirmation=$confirm
        metrics=$metrics; comparisons=$comparisons; runs=$Runs
    }
}

function Format-CellanDelta($Row) {
    if ($null -eq $Row.baseline) { return '缺少样本' }
    $number = [string]$Row.baseline
    switch ($Row.state) {
        'ENVIRONMENT' { return "$number（环境不可比）" }
        'SMALL' { return "$number（小于 1 ms）" }
        'NONPOSITIVE' { return "$number（无有效比率）" }
    }
    return ('{0} ({1:+0.0##;-0.0##;0.0}%) {2}' -f $number, $Row.change_pct, $Row.state)
}

function Write-CellanPerformanceReport($Report, [string]$Directory) {
    $utf8 = [Text.UTF8Encoding]::new($false)
    $envInfo = $Report.environment
    $fixed = $Report.comparisons.fixed
    $stable = $Report.comparisons.stable
    $tree = if ($Report.dirty) { '有未提交修改，仅供诊断' } else { '工作树干净' }
    $stableLabel = if ($stable.bundled_fallback) { '内置 v2.5 参考（无本机发版记录）' } else { '上一稳定版' }
    $highlights = [ordered]@{
        'xlsx_open_save_delta_200k_x10.load_ms' = '打开 20 万行 × 10 列 XLSX'
        'xlsx_open_save_delta_200k_x10.delta_save_ms' = '增量保存同一工作簿'
        'recalc_full_100k_mixed.recalc_ms' = '10 万个混合公式全量重算'
        'sort_200k_x10.total_ms' = '20 万行 × 10 列排序'
        'app_grid_single_edit_30frames.total_ms' = '连续单格编辑 30 帧'
        'app_chart_scroll_50frames.chart_shapes_50frames_ms' = '模拟滚动 50 帧的图表绘制准备'
        'shared.frame_p95_ms' = '两人三表帧耗时 P95'
        'shared.converge_p95_ms' = '两端数据一致耗时 P95'
    }
    $table = @(
        '# CELLAN 性能成绩单'
        ''
        "**$($Report.verdict)**　提交 $($Report.commit)　$tree"
        ''
        "生成时间（UTC）$($Report.timestamp_utc)　共 $($fixed.rows.Count) 项指标"
        ''
        "$($envInfo.cpu) · $($envInfo.ram_gib) GiB · $($envInfo.os) · $($envInfo.rustc)"
        ''
        "构建 $($envInfo.build)　环境 $($envInfo.id)"
        ''
        '## 对比范围'
        ''
        '| 基准 | 提交 | 可比较 | 中位数超限 | 单轮超限 | 仅列数值 | 缺样或环境不可比 |'
        '| --- | --- | ---: | ---: | ---: | ---: | ---: |'
        "| 固定 | $($fixed.commit) | $($fixed.compared) | $($fixed.warnings) | $($fixed.transient) | $($fixed.rows.Count - $fixed.compared - $fixed.unverified) | $($fixed.unverified) |"
        "| $stableLabel | $($stable.commit) | $($stable.compared) | $($stable.warnings) | $($stable.transient) | $($stable.rows.Count - $stable.compared - $stable.unverified) | $($stable.unverified) |"
        ''
        "共运行 $($Report.runs.Count) 轮。耗时增长超过 10% 或内存增长超过 15% 时预警。TRANSIENT 表示单轮超限，中位数正常。缺样、环境差异、无效比率和低于 1 ms 的耗时基线单列。只有已校准的同环境指标连续三轮超限才按相对退化阻断。"
        ''
        '## 重点操作'
        ''
        "| 操作 | 当前 ms | 固定基准与变化 | $($stableLabel)与变化 |"
        '| --- | ---: | ---: | ---: |'
        foreach ($name in $highlights.Keys) {
            $f = $fixed.rows | Where-Object metric -eq $name
            if (!$f) { continue }
            $s = $stable.rows | Where-Object metric -eq $name
            "| $($highlights[$name]) | $($f.current) | $(Format-CellanDelta $f) | $(Format-CellanDelta $s) |"
        }
        ''
        '## 两人三个共享文件'
        ''
        '同机回环，每份 25 万行，每轮测量包括四组加入，每组重复五次。轮询峰值与加入总时间分开统计。连续编辑 60 秒，帧 P95 取两端合并后各采样窗口的最大 P95。'
        ''
        '| 轮次 | 加入时最慢轮询 ms | 编辑轮数 | 帧数 | 超过 50 ms | 最慢帧 ms | 帧 P95 ms | 结果一致 P95 ms | 采样工作集峰值 MiB |'
        '| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |'
        foreach ($run in $Report.runs) {
            $m = $run.shared
            "| $($run.index) | $($m.join_peak_ms) | $($m.pairs) | $($m.frames) | $($m.gt50) | $($m.frame_peak_ms) | $($m.frame_p95_ms) | $($m.converge_p95_ms) | $($m.rss_peak_mb) |"
        }
        if ($Report.runs.Count -gt 0 -and $Report.runs[0].PSObject.Properties['blindspot'] -and $null -ne $Report.runs[0].blindspot) {
            ''
            '## 反盲区专项门禁'
            ''
            '覆盖 Core 5 组核心反盲区回归（`perf_blindspot_regressions`）与 App 7 组真实场景硬门禁（`perf_blindspot_tests`）；任一用例失败、缺项或超硬上限即直接 `NO-GO`。'
            ''
            '| 轮次 | 用例 | 场景 | 结果 | 关键实测指标 |'
            '| ---: | --- | --- | --- | --- |'
            foreach ($run in $Report.runs) {
                if (!$run.PSObject.Properties['blindspot'] -or $null -eq $run.blindspot) { continue }
                foreach ($c in $run.blindspot.cases) {
                    $pairs = @($c.metrics.PSObject.Properties | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ', '
                    $st = if ($c.passed) { 'PASS' } else { 'FAIL' }
                    "| $($run.index) | $($c.case) | $($c.label) | $st | $pairs |"
                }
            }
        }
        ''
        '## 指标明细'
        ''
        '当前列取全部运行的中位数。百分比为当前值相对该列基准的变化，正数表示耗时或占用增加。完整报告和逐轮原始数据保存在同一目录。'
        ''
        "| 指标 | 单位 | 当前 | 固定基准与变化 | $($stableLabel)与变化 |"
        '| --- | --- | ---: | ---: | ---: |'
        for ($i=0; $i -lt $fixed.rows.Count; $i++) {
            $f = $fixed.rows[$i]
            $displayUnit = if ($f.unit -eq 'mb') { 'MiB' } else { 'ms' }
            "| $($f.metric) | $displayUnit | $($f.current) | $(Format-CellanDelta $f) | $(Format-CellanDelta $stable.rows[$i]) |"
        }
    )
    [IO.File]::WriteAllText((Join-Path $Directory 'report.md'), ($table -join "`n") + "`n", $utf8)
    [IO.File]::WriteAllText((Join-Path $Directory 'report.json'), ($Report | ConvertTo-Json -Depth 10) + "`n", $utf8)
}
