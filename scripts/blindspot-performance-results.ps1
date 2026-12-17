# Parse and strictly validate PERF_BLINDSPOT_JSON records emitted by perf_blindspot_tests.rs.
# Dot-sourcing never executes tests.

function Get-CellanBlindspotRequiredCases {
    @(
        [ordered]@{
            name = 'ctrl_a_axis_anti_explosion'
            label = 'Ctrl+A 整轴/筛选防爆炸（格式刷/清除/粘贴/高级筛选/协作）'
            test = 'perf_blindspot_tests::blindspot_ctrl_a_axis_anti_explosion'
            metrics = [ordered]@{
                elapsed_ms = @{ max = 4000.0; unit = 'ms' }
                rss_delta_mb = @{ max = 128.0; unit = 'MiB' }
                explicit_tail_styles = @{ max = 0.0; unit = 'count' }
            }
        }
        [ordered]@{
            name = 'rich_collab_host_idle_frames'
            label = '富对象协作 Host 空闲/悬停 60 帧零重哈希'
            test = 'perf_blindspot_tests::blindspot_rich_collab_host_idle_frames'
            metrics = [ordered]@{
                frame_p95_ms = @{ max = 16.0; unit = 'ms' }
                frame_peak_ms = @{ max = 50.0; unit = 'ms' }
                idle_rehash_count = @{ max = 0.0; unit = 'count' }
            }
        }
        [ordered]@{
            name = 'split_pane_budgeted_cf_convergence'
            label = '四象限拆分窗格 + 10 万行重复/公式条件格式收敛'
            test = 'perf_blindspot_tests::blindspot_split_pane_budgeted_cf_convergence'
            metrics = [ordered]@{
                first_frame_ms = @{ max = 100.0; unit = 'ms' }
                steady_frame_p95_ms = @{ max = 16.0; unit = 'ms' }
                settle_frames = @{ max = 30.0; unit = 'frames' }
            }
        }
        [ordered]@{
            name = 'cf_manager_500_fragmented_rules'
            label = '条件格式管理器 5 表 × 100 碎片规则（500 条）'
            test = 'perf_blindspot_tests::blindspot_cf_manager_500_fragmented_rules'
            metrics = [ordered]@{
                first_frame_ms = @{ max = 300.0; unit = 'ms' }
                steady_frame_p95_ms = @{ max = 16.0; unit = 'ms' }
            }
        }
        [ordered]@{
            name = 'pivot_ctx_menu_and_field_settings_high_card'
            label = '高基数透视表右键菜单 + 字段设置 5 万唯一值搜索'
            test = 'perf_blindspot_tests::blindspot_pivot_ctx_menu_and_field_settings_high_card'
            metrics = [ordered]@{
                menu_frame_p95_ms = @{ max = 16.0; unit = 'ms' }
                field_dlg_frame_p95_ms = @{ max = 24.0; unit = 'ms' }
            }
        }
        [ordered]@{
            name = 'print_preview_60_images_lru_and_cleanup'
            label = '打印预览 60 张独立图片 LRU 缓存与退出零纹理残留'
            test = 'perf_blindspot_tests::blindspot_print_preview_60_images_lru_and_cleanup'
            metrics = [ordered]@{
                steady_frame_p95_ms = @{ max = 35.0; unit = 'ms' }
                textures_after_close = @{ max = 0.0; unit = 'count' }
                textures_loaded = @{ min = 60.0; max = 256.0; unit = 'count' }
            }
        }
        [ordered]@{
            name = 'ai_read_obs_and_preview_rects_ui_budget'
            label = 'AI 10 万行读观测/漂移短路 + 筛选区审批预览有界渲染'
            test = 'perf_blindspot_tests::blindspot_ai_read_obs_and_preview_rects_ui_budget'
            metrics = [ordered]@{
                read_obs_and_drift_ms = @{ max = 80.0; unit = 'ms' }
                preview_frame_p95_ms = @{ max = 16.0; unit = 'ms' }
                preview_rects = @{ min = 1.0; max = 256.0; unit = 'count' }
            }
        }
    )
}

function ConvertFrom-BlindspotPerformanceLog([string[]]$Lines) {
    $specs = Get-CellanBlindspotRequiredCases
    $specByName = @{}
    $expectedTests = @()
    foreach ($s in $specs) {
        $specByName[$s.name] = $s
        $expectedTests += $s.test
    }

    $seenTests = @()
    $activeTest = ''
    $summaryOk = $false
    $records = [ordered]@{}

    foreach ($line in $Lines) {
        if ($line -cmatch '^test (\S+) \.\.\. ?(.*)$') {
            $activeTest = $Matches[1]
            if ($summaryOk -or $activeTest -cnotin $expectedTests -or $activeTest -cin $seenTests) {
                throw "Unexpected or repeated blindspot performance test '$activeTest'"
            }
            $seenTests += $activeTest
            $line = $Matches[2]
        }
        if ($activeTest -and $line -cmatch '^(?:FAILED|ignored)(?:,.*)?$') {
            throw "Blindspot performance test did not pass: '$activeTest'"
        }
        if ($line -cmatch '^test result:') {
            if ($summaryOk -or $seenTests.Count -ne $expectedTests.Count -or
                $line -cnotmatch "^test result: ok\. $($expectedTests.Count) passed; 0 failed; 0 ignored;") {
                throw "Invalid blindspot performance test summary: $line"
            }
            $summaryOk = $true
            $activeTest = ''
            continue
        }
        if ($line -cmatch 'PERF_BLINDSPOT_JSON:\s*(\{.*\})\s*$') {
            $json = $Matches[1]
            $rec = $json | ConvertFrom-Json -ErrorAction Stop
            $name = [string]$rec.case
            if ([string]::IsNullOrWhiteSpace($name) -or !$specByName.ContainsKey($name)) {
                throw "Unknown blindspot performance case '$name'"
            }
            if ($records.Contains($name)) {
                throw "Duplicate blindspot performance case '$name'"
            }
            $spec = $specByName[$name]
            if ($activeTest -cne $spec.test) {
                throw "Blindspot record '$name' emitted under wrong test '$activeTest' (expected '$($spec.test)')"
            }
            if ($rec.passed -isnot [bool] -or !$rec.passed) {
                throw "Blindspot case '$name' reported passed=$($rec.passed)"
            }
            if ($null -eq $rec.metrics) {
                throw "Blindspot case '$name' missing metrics object"
            }

            $validatedMetrics = [ordered]@{}
            foreach ($mName in $spec.metrics.Keys) {
                if (!$rec.metrics.PSObject.Properties[$mName]) {
                    throw "Blindspot case '$name' missing required metric '$mName'"
                }
                $rawVal = $rec.metrics.$mName
                if ($null -eq $rawVal -or $rawVal -is [bool] -or $rawVal -is [string]) {
                    throw "Blindspot case '$name' metric '$mName' is not numeric"
                }
                $val = [double]$rawVal
                if ([double]::IsNaN($val) -or [double]::IsInfinity($val) -or $val -lt 0) {
                    throw "Blindspot case '$name' metric '$mName' has invalid value $val"
                }
                $rule = $spec.metrics[$mName]
                if ($rule.ContainsKey('max') -and $val -gt [double]$rule.max) {
                    throw "Blindspot case '$name' metric '$mName'=$val exceeded hard limit $($rule.max)"
                }
                if ($rule.ContainsKey('min') -and $val -lt [double]$rule.min) {
                    throw "Blindspot case '$name' metric '$mName'=$val fell below minimum $($rule.min)"
                }
                $validatedMetrics[$mName] = [math]::Round($val, 3)
            }
            $records[$name] = [ordered]@{
                case = $name
                label = $spec.label
                test = $spec.test
                passed = $true
                metrics = $validatedMetrics
            }
        }
    }

    if (!$summaryOk) {
        throw 'Missing passing blindspot performance test summary'
    }
    foreach ($s in $specs) {
        if (!$records.Contains($s.name)) {
            throw "Missing blindspot performance case '$($s.name)'"
        }
    }

    $orderedCases = @()
    foreach ($s in $specs) {
        $orderedCases += [pscustomobject]$records[$s.name]
    }
    return [ordered]@{
        schema_version = 1
        passed = $true
        case_count = $orderedCases.Count
        tests = $seenTests
        cases = $orderedCases
    }
}
