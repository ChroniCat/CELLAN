# CELLAN Benchmark v1.1. Compatible with Windows PowerShell 5.1 and PowerShell 7.
[CmdletBinding()]
param(
    [ValidateSet('Quick', 'Standard', 'Full', 'Desktop')] [string]$Mode = 'Quick',
    [string]$Compare = 'Reference',
    [ValidateRange(1, 50)] [int]$Repeats = 3,
    [ValidateRange(0, 10)] [int]$Warmups = 1,
    [string]$Filter = '',
    [switch]$List
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$runner = Join-Path $root 'benchmarks\run.py'
$argv = @('-X', 'utf8', $runner, '--mode', $Mode, '--compare', $Compare,
          '--repeats', $Repeats, '--warmups', $Warmups)
if ($Filter) { $argv += @('--filter', $Filter) }
if ($List) { $argv += '--list' }
$oldPath = $env:PATH
try {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;$oldPath"
    if (Get-Command python.exe -ErrorAction SilentlyContinue) {
        & python.exe @argv
    } else {
        & py.exe -3 @argv
    }
    $code = $LASTEXITCODE
} finally {
    $env:PATH = $oldPath
}
exit $code
