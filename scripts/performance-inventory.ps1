# Dot-sourced by the performance runner. M0 defines required names independently
# of the report chosen for timing comparisons.
function Get-CellanMetricUnit {
    param([string]$Name)
    if ($Name -in @('idle_repaint_delay_ms', 'file_mb', 'xml_mb')) { return }
    if ($Name -eq 'ms' -or $Name -like '*_ms') { return 'ms' }
    if ($Name -like '*_mb') { return 'mb' }
}

function ConvertTo-CellanDecimal([double]$Value) {
    # PowerShell versions differ when casting the binary double directly to decimal.
    $culture = [cultureinfo]::InvariantCulture
    [decimal]::Parse($Value.ToString('G15', $culture), [Globalization.NumberStyles]::Float, $culture)
}

function Test-CellanPerformanceLimit([double]$Value, [double]$Before, [double]$Limit) {
    (ConvertTo-CellanDecimal $Value) * 100 -gt (ConvertTo-CellanDecimal $Before) * (100 + (ConvertTo-CellanDecimal $Limit))
}

# Joint regression threshold: current > max(before * (1 + limit%), before + floor).
# The absolute floor keeps sub-millisecond and zero baselines bounded without flagging timer jitter.
function Get-CellanPerformanceFloor([string]$Unit) {
    if ($Unit -eq 'ms') { return 1.0 }
    return 0.0
}

function Test-CellanPerformanceRegression([double]$Value, [double]$Before, [double]$Limit, [double]$Floor) {
    if (!(Test-CellanPerformanceLimit $Value $Before $Limit)) { return $false }
    (ConvertTo-CellanDecimal $Value) -gt ((ConvertTo-CellanDecimal $Before) + (ConvertTo-CellanDecimal $Floor))
}

function Get-CellanInventoryKeys {
    param($Map, $Label)
    # Live reports contain ordered dictionaries. JSON reports contain note properties.
    if ($Map -is [Collections.IDictionary]) { return $Map.psbase.Keys }
    if ($null -eq $Map -or $Map.GetType() -ne [System.Management.Automation.PSCustomObject]) {
        throw "Expected an object for $Label"
    }
    foreach ($prop in $Map.PSObject.Properties) { $prop.Name }
}

function Assert-CellanBenchmarkMetrics {
    param($Name, $Metrics, $Required)
    if ($Name -isnot [string] -or $Name -cnotmatch '^[a-z][a-z0-9_]*\z') { throw 'Invalid benchmark name' }
    $keys = @(Get-CellanInventoryKeys $Metrics $Name)
    if (!$keys.Count) { throw "Empty metrics for $Name" }
    if ($null -ne $Required) {
        foreach ($key in $Required.PSObject.Properties.Name) {
            if ($keys -cnotcontains $key) { throw "Missing metric $Name.$key" }
            if (($Required.$key -is [bool]) -ne ($Metrics.$key -is [bool]) -or
                (($Required.$key -is [long] -or $Required.$key -is [int]) -and
                 $Metrics.$key -isnot [long] -and $Metrics.$key -isnot [int])) {
                throw "Invalid metric type for $Name.$key"
            }
            # The initial write is a full save. Only deltas exercise incremental save.
            if (("$Name.$key" -cin @('xlsx_open_save_delta_200k_x10.edit_used_delta',
                                    'xlsx_styles_3000_open_save.used_delta')) -and !$Metrics.$key) {
                throw "Expected incremental save for $Name.$key"
            }
            # A smaller fixture can look like an improvement. Keep workload sizes fixed.
            if ($key -in @('n','rows','cols','cells','formulas','charts','points_per_chart','edits','watermark_entries','styles','spilled_len') -and
                $Required.$key -ne $Metrics.$key) { throw "Changed workload for $Name.$key" }
        }
    }
    foreach ($key in $keys) {
        if ($key -cnotmatch '^[a-z][a-z0-9_]*\z') { throw "Invalid metric name for $Name" }
        $value = $Metrics.$key
        if ($value -is [bool] -and $key -notmatch '(^|_)(ms|mb)$') { continue }
        if (($value -isnot [long] -and $value -isnot [int] -and $value -isnot [double] -and
             $value -isnot [decimal] -and $value -isnot [single]) -or
            [double]::IsNaN($value) -or [double]::IsInfinity($value)) {
            throw "Invalid number for $Name.$key"
        }
        # RSS is a signed difference. Missing egui viewport information produces -1.
        if ($value -lt 0 -and $key -ne 'rss_delta_mb' -and
            !($key -eq 'idle_repaint_delay_ms' -and $value -eq -1)) {
            throw "Negative metric $Name.$key"
        }
    }
}

function Add-CellanBenchmark {
    param(
        [Parameter(Mandatory)][Collections.IDictionary]$Table,
        [Parameter(Mandatory)]$Record,
        [Parameter(Mandatory)][ValidateSet('core_wave_benches','app_wave_benches')][string]$Section
    )
    $keys = @(Get-CellanInventoryKeys $Record $Section)
    if ($keys -cnotcontains 'bench' -or $keys -cnotcontains 'metrics' -or $Record.bench -isnot [string]) {
        throw "Invalid benchmark record in $Section"
    }
    $name = $Record.bench
    if ($Table.Contains($name)) { throw "Duplicate benchmark $Section.$name" }
    Assert-CellanBenchmarkMetrics $name $Record.metrics
    $Table.Add($name, $Record.metrics)
}

function Assert-CellanPerformanceInventory {
    param(
        [Parameter(Mandatory)]$Performance,
        [switch]$SkipApp,
        [string]$ContractPath = (Join-Path $PSScriptRoot '..\docs\architecture-baseline-m0.json')
    )
    Set-StrictMode -Version 3
    $contract = (Get-Content -LiteralPath $ContractPath -Raw -Encoding UTF8 -ErrorAction Stop |
        ConvertFrom-Json -ErrorAction Stop).perf
    $sections = @(Get-CellanInventoryKeys $Performance 'performance')
    foreach ($section in @('core_wave_benches','app_wave_benches')) {
        $required = $contract.$section
        $names = @(Get-CellanInventoryKeys $required $section)
        $isApp = $section -eq 'app_wave_benches'
        $benchCount, $fieldCount = if ($isApp) { 5,18 } else { 19,78 }
        $fields = @(foreach ($name in $names) { Get-CellanInventoryKeys $required.$name $name })
        if ($names.Count -ne $benchCount -or $fields.Count -ne $fieldCount) { throw "Incomplete M0 contract for $section" }
        if ($isApp -and $SkipApp -and $sections -cnotcontains $section) { continue }
        if ($sections -cnotcontains $section) { throw "Missing section $section" }
        $actual = $Performance.$section
        $found = @(Get-CellanInventoryKeys $actual $section)
        if ($isApp -and $SkipApp -and !$found.Count) { continue }
        foreach ($name in $names) {
            if ($found -cnotcontains $name) { throw "Missing benchmark $section.$name" }
            Assert-CellanBenchmarkMetrics $name $actual.$name $required.$name
        }
        foreach ($name in $found) {
            if ($names -cnotcontains $name) { Assert-CellanBenchmarkMetrics $name $actual.$name }
        }
    }

    $limits = @{}
    foreach ($suite in $contract.core_perf_regressions) { $limits.Add($suite.suite, $suite) }
    if ($limits.Count -ne 5) { throw 'Incomplete M0 regression contract' }
    $seen = @{}
    $withNames = 0
    foreach ($result in $Performance.core_perf_regressions) {
        $name = $result.suite
        if ($name -isnot [string] -or !$name -or $seen.Contains($name)) { throw "Invalid or duplicate suite $name" }
        $seen.Add($name, $true)
        foreach ($field in @('passed','failed','ignored')) {
            $count = $result.$field
            if (($count -isnot [int] -and $count -isnot [long]) -or $count -lt 0) { throw "Invalid $field for $name" }
        }
        $minimum = 1
        $allowed = 0
        if ($limits.Contains($name)) {
            $minimum = $limits[$name].passed
            $allowed = $limits[$name].ignored
        }
        if ($result.status -isnot [string] -or $result.status -cne 'PASS' -or $result.failed -ne 0 -or $result.passed -lt $minimum -or
            $result.ignored -gt $allowed) { throw "Regression suite failed inventory check for $name" }
        # M0 and v2 predate ignored_names. Live reports must preserve the one historical exemption.
        if (@(Get-CellanInventoryKeys $result $name) -ccontains 'ignored_names') {
            $withNames++
            $ignored = $result.ignored_names
            if ($ignored -isnot [array] -or $ignored.Count -ne $result.ignored -or
                ($ignored.Count -and $ignored[0] -cne 'bench_data_ops_corpus')) { throw "Unexpected ignored tests for $name" }
        }
    }
    foreach ($name in $limits.Keys) {
        if ($seen.Keys -cnotcontains $name) { throw "Missing regression suite $name" }
    }
    if ($withNames -and $withNames -ne $seen.Count) { throw 'Incomplete ignored_names in performance regression suites' }
}
