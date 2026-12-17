# Offline synthetic unit tests for blindspot-performance-results.ps1.
#requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'blindspot-performance-results.ps1')

function Assert-BlindspotTest($Condition, [string]$Message) {
    if (!$Condition) { throw "Blindspot performance self-test failed: $Message" }
}
function Assert-BlindspotFailure([scriptblock]$Action, [string]$Expected) {
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -notlike "*$Expected*") {
            throw "Expected error containing '$Expected', got: $($_.Exception.Message)"
        }
        return
    }
    throw "Expected failure containing '$Expected'"
}

$specs = @(Get-CellanBlindspotRequiredCases)
Assert-BlindspotTest ($specs.Count -eq 7) 'expected 7 required blindspot cases'

function New-ValidLog([hashtable]$Overrides = @{}) {
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add("running $($specs.Count) tests")
    foreach ($s in $specs) {
        $m = [ordered]@{}
        foreach ($k in $s.metrics.Keys) {
            $rule = $s.metrics[$k]
            if ($rule.ContainsKey('min')) {
                $m[$k] = [double]$rule.min
            } elseif ([double]$rule.max -eq 0.0) {
                $m[$k] = 0.0
            } else {
                $m[$k] = [math]::Round([double]$rule.max * 0.25, 2)
            }
        }
        $passed = $true
        if ($Overrides.ContainsKey($s.name)) {
            $ov = $Overrides[$s.name]
            if ($ov.ContainsKey('_passed')) { $passed = $ov['_passed'] }
            foreach ($ok in $ov.Keys) {
                if ($ok -ne '_passed') { $m[$ok] = $ov[$ok] }
            }
        }
        $payload = ([ordered]@{ case = $s.name; passed = $passed; metrics = $m } | ConvertTo-Json -Compress)
        $lines.Add("test $($s.test) ... PERF_BLINDSPOT_JSON: $payload")
        $lines.Add('ok')
    }
    $lines.Add("test result: ok. $($specs.Count) passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
    return $lines.ToArray()
}

# 1. Valid log passes and preserves all 7 cases in order.
$valid = ConvertFrom-BlindspotPerformanceLog -Lines (New-ValidLog)
Assert-BlindspotTest ($valid.schema_version -eq 1 -and $valid.passed -and $valid.case_count -eq 7) 'valid parse'
Assert-BlindspotTest ($valid.cases[0].case -ceq 'ctrl_a_axis_anti_explosion') 'first case order'
Assert-BlindspotTest ($valid.cases[6].case -ceq 'ai_read_obs_and_preview_rects_ui_budget') 'last case order'

# 2. Hard-limit exceedance fails hard.
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines (New-ValidLog @{
        rich_collab_host_idle_frames = @{ idle_rehash_count = 1 }
    })
} 'exceeded hard limit'

Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines (New-ValidLog @{
        split_pane_budgeted_cf_convergence = @{ steady_frame_p95_ms = 25.5 }
    })
} 'exceeded hard limit'

# 3. Minimum threshold violation fails hard (e.g., print preview evicted textures < 60).
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines (New-ValidLog @{
        print_preview_60_images_lru_and_cleanup = @{ textures_loaded = 48 }
    })
} 'fell below minimum'

# 4. passed=$false rejected.
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines (New-ValidLog @{
        cf_manager_500_fragmented_rules = @{ _passed = $false }
    })
} 'reported passed=False'

# 5. Missing case rejected.
$missingLines = @(New-ValidLog | Where-Object { $_ -notmatch 'ai_read_obs_and_preview_rects_ui_budget' })
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines $missingLines
} 'Invalid blindspot performance test summary'

# 6. Duplicate case record rejected.
$dupLines = @(New-ValidLog)
$dupIdx = [array]::FindIndex($dupLines, [Predicate[string]]{ param($l) $l -match 'PERF_BLINDSPOT_JSON:.*ctrl_a_axis_anti_explosion' })
$dupList = [System.Collections.Generic.List[string]]::new([string[]]$dupLines)
$dupList.Insert($dupIdx + 1, ($dupLines[$dupIdx] -replace '^test \S+ \.\.\. ', ''))
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines $dupList.ToArray()
} 'Duplicate blindspot performance case'

# 7. Unknown test rejected.
$badTest = @(New-ValidLog)
$badTest[1] = 'test perf_blindspot_tests::unknown_case ... ok'
Assert-BlindspotFailure {
    ConvertFrom-BlindspotPerformanceLog -Lines $badTest
} 'Unexpected or repeated blindspot performance test'

Write-Host "Blindspot performance result checks passed ($($PSVersionTable.PSVersion))"
