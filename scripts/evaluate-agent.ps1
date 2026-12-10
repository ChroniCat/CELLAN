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
    [string]$OutJson
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$keys = @('CELLAN_EVAL_MODE', 'CELLAN_EVAL_BASE_URL', 'CELLAN_EVAL_MODEL',
    'CELLAN_EVAL_USE_APP', 'CELLAN_EVAL_OMIT_USAGE', 'SC_CELLAN_EVAL_API_KEY', 'PATH')
$saved = @{}
foreach ($key in $keys) {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
}
$encoding = [Console]::OutputEncoding
Push-Location -LiteralPath $root
try {
    [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
    $env:SC_CELLAN_EVAL_API_KEY = $null
    $env:CELLAN_EVAL_MODE = $null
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

    $exe = $binaries[0]
    $output = @(& $exe @testArgs $name)
    $rc = $LASTEXITCODE
    $lines = @($output | Where-Object { $_ -cmatch 'CELLAN_MODEL_EVAL=\{' })
    if ($lines.Count -ne 1) { throw 'The evaluator did not emit a complete report.' }
    $payload = ($lines[0] -csplit 'CELLAN_MODEL_EVAL=', 2)[1]
    $report = $payload | ConvertFrom-Json
    $expected = if ($Live) { 'live' } else { 'loopback_replay' }
    if ($report.mode -cne $expected -or $report.schema_version -ne 1 -or
        $report.cases -ne 4 -or $report.samples.Count -ne $report.cases -or
        ($report.passed + $report.failed) -ne $report.cases) {
        throw 'The reported mode or question coverage is invalid.'
    }
    $bytes = [Text.Encoding]::UTF8.GetBytes($payload)
    $file = [IO.File]::Open($outPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try { $file.Write($bytes, 0, $bytes.Length) } finally { $file.Dispose() }
    Write-Host "[agent-eval] $expected, $($report.passed)/$($report.cases) passed, $($report.model_calls) model calls"
    Write-Host "[agent-eval] $outPath"
    if ($rc -ne 0 -or $report.failed -ne 0) { throw 'Evaluation failed. See the per-case report.' }
} finally {
    foreach ($key in $keys) {
        [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process')
    }
    [Console]::OutputEncoding = $encoding
    Pop-Location
}
