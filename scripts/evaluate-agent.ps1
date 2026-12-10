# Synthetic natural-language tasks through the real CELLAN agent loop.
# Default mode uses a deterministic loopback model. Live is opt-in and billable.
# Set SC_CELLAN_EVAL_API_KEY in the calling process only if the endpoint requires it.
[CmdletBinding(DefaultParameterSetName = 'Offline')]
param(
    [Parameter(Mandatory, ParameterSetName = 'App')]
    [Parameter(Mandatory, ParameterSetName = 'Live')][switch]$Live,
    [Parameter(Mandatory, ParameterSetName = 'App')][switch]$UseAppConfig,
    [Parameter(Mandatory, ParameterSetName = 'Live')][string]$BaseUrl,
    [Parameter(Mandatory, ParameterSetName = 'Live')][string]$Model,
    [Parameter(ParameterSetName = 'App')]
    [Parameter(ParameterSetName = 'Live')][switch]$NoUsageRequest,
    [ValidateSet('Core', 'Extended', 'All')][string]$Suite = 'All',
    [string]$BaselineJson,
    [string]$OutJson
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$keys = @('CELLAN_EVAL_SUITE', 'CELLAN_EVAL_BASELINE_JSON', 'CELLAN_EVAL_MODE', 'CELLAN_EVAL_BASE_URL', 'CELLAN_EVAL_MODEL',
    'CELLAN_EVAL_USE_APP', 'CELLAN_EVAL_OMIT_USAGE', 'SC_CELLAN_EVAL_API_KEY', 'PATH')
$saved = @{}
foreach ($key in $keys) {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
}
$encoding = [Console]::OutputEncoding
$baselinePath = $null
Push-Location -LiteralPath $root
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
    $env:SC_CELLAN_EVAL_API_KEY = $null
    $env:CELLAN_EVAL_MODE = $null
    $env:CELLAN_EVAL_SUITE = $null
    $env:CELLAN_EVAL_BASELINE_JSON = $null
    if ($PSBoundParameters.ContainsKey('BaselineJson')) {
        if ([string]::IsNullOrWhiteSpace($BaselineJson) -or
            [IO.Path]::GetExtension($BaselineJson) -ne '.json' -or
            !(Test-Path -LiteralPath $BaselineJson -PathType Leaf)) {
            throw 'BaselineJson must point to an existing .json evaluation report.'
        }
        $baselinePath = (Resolve-Path -LiteralPath $BaselineJson).ProviderPath
    }
    $env:CELLAN_EVAL_BASE_URL = $null
    $env:CELLAN_EVAL_MODEL = $null
    $env:CELLAN_EVAL_USE_APP = $null
    $env:CELLAN_EVAL_OMIT_USAGE = $null
    if ([string]::IsNullOrWhiteSpace($OutJson)) {
        $OutJson = Join-Path $root ("target\agent-eval-{0}.json" -f [guid]::NewGuid().ToString('N'))
    }
    $outPath = [IO.Path]::GetFullPath($OutJson)
    if ([IO.Path]::GetExtension($outPath) -ne '.json' -or (Test-Path -LiteralPath $outPath)) {
        throw 'Use a new .json report path. Existing reports are never overwritten.'
    }
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($outPath))
    if ($Live) {
        if (!$UseAppConfig -and ([string]::IsNullOrWhiteSpace($Model) -or [string]::IsNullOrWhiteSpace($BaseUrl))) {
            throw 'Supply a model and base URL for live evaluation.'
        }
        Write-Host '[agent-eval] LIVE, synthetic tasks will be sent to the specified endpoint. This may incur charges.'
    }

    # Build without the evaluation key. Run only this exact test, leaving all
    # user profiles and inputs outside the per-question TestEnv.
    $cargo = (Get-Command cargo.exe -CommandType Application).Source
    $meta = @(& $cargo test --offline --locked -p app --no-default-features --features glow --bin app --no-run --message-format=json-render-diagnostics)
    if ($LASTEXITCODE) { throw 'Cannot build the agent evaluation binary.' }
    $binaries = @($meta | ForEach-Object {
        if ($_ -match '"compiler-artifact"' -and $_ -match '"executable"') {
            $entry = $_ | ConvertFrom-Json
            if ($entry.reason -eq 'compiler-artifact' -and $entry.target.name -ceq 'app' -and
                $entry.profile.test -and $entry.executable) { $entry.executable }
        }
    })
    if ($binaries.Count -ne 1) { throw 'Expected one app test executable.' }

    $name = 'ai_agent::model_eval::model_eval_business_cases_verify_delivery_and_usage'
    $testArgs = @('--exact', '--nocapture', '--test-threads=1')
    if ($Live) {
        $name = 'ai_agent::model_eval::model_eval_live_business_cases'
        $testArgs += '--ignored'
        $env:CELLAN_EVAL_MODE = 'explicit_live'
        if ($UseAppConfig) {
            $env:CELLAN_EVAL_USE_APP = '1'
        } else {
            $env:CELLAN_EVAL_BASE_URL = $BaseUrl
            $env:CELLAN_EVAL_MODEL = $Model
            $env:SC_CELLAN_EVAL_API_KEY = $saved['SC_CELLAN_EVAL_API_KEY']
        }
        if ($NoUsageRequest) { $env:CELLAN_EVAL_OMIT_USAGE = '1' }
    }

    if (!$Live) { $env:CELLAN_EVAL_MODE = 'explicit_replay' }
    $env:CELLAN_EVAL_SUITE = $Suite.ToLowerInvariant()
    if ($baselinePath) { $env:CELLAN_EVAL_BASELINE_JSON = $baselinePath }
    $exe = $binaries[0]
    $output = @(& $exe @testArgs $name)
    $rc = $LASTEXITCODE
    $lines = @($output | Where-Object { $_ -cmatch 'CELLAN_MODEL_EVAL=\{' })
    if ($lines.Count -ne 1) { throw 'The evaluator did not emit a complete report.' }
    $payload = ($lines[0] -csplit 'CELLAN_MODEL_EVAL=', 2)[1]
    $report = $payload | ConvertFrom-Json
    $expected = if ($Live) { 'live' } else { 'loopback_replay' }
    if ($report.mode -cne $expected -or $report.schema_version -ne 1 -or
        $report.suite -cne $env:CELLAN_EVAL_SUITE -or $report.cases -le 0 -or
        $report.samples.Count -ne $report.cases -or $report.selected_cases.Count -ne $report.cases -or
        ($report.selected_cases -join '|') -cne ($report.samples.case -join '|') -or
        @($report.selected_cases | Sort-Object -Unique).Count -ne $report.cases -or
        ($baselinePath -and $report.comparison.matched_cases -lt 1) -or
        ($report.passed + $report.failed) -ne $report.cases) {
        throw 'The reported mode or question coverage is invalid.'
    }
    $bytes = [Text.Encoding]::UTF8.GetBytes($payload)
    $file = [IO.File]::Open($outPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try { $file.Write($bytes, 0, $bytes.Length) } finally { $file.Dispose() }
    Write-Host "[agent-eval] $expected, $($report.passed)/$($report.cases) passed, $($report.model_calls) model calls"
    if ($baselinePath) {
        $compare = $report.comparison
        $metrics = $compare.totals
        Write-Host "[agent-eval] $($compare.matched_cases) matched, passes $($compare.baseline_passed) -> $($compare.current_passed)"
        foreach ($key in @('model_calls','tokens','elapsed_ms')) {
            $metric = $metrics.$key
            if ($null -eq $metric.delta) {
                Write-Host "[agent-eval] $key unavailable for one or more samples"
            } else {
                Write-Host "[agent-eval] $key $($metric.baseline) -> $($metric.current) (delta $($metric.delta))"
            }
        }
    }
    Write-Host "[agent-eval] $outPath"
    if ($rc -ne 0 -or $report.failed -ne 0) { throw 'Evaluation failed. See the per-case report.' }
} finally {
    foreach ($key in $keys) {
        [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process')
    }
    [Console]::OutputEncoding = $encoding
    Pop-Location
}
