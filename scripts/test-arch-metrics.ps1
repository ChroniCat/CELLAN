#requires -Version 5.1
# Run the same Rust source filter as Metrics without executing the admission script.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'arch-baseline.ps1'), [ref]$null, [ref]$errors)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
$node = $ast.Find({
    param($n)
    $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $n.Name -ceq 'Strip-RustCommentsAndTests'
}, $false)
. ([scriptblock]::Create($node.Extent.Text))

function Assert-ProductionLines([string]$Name, [string[]]$Source, [int[]]$Expected) {
    $actual = @(Strip-RustCommentsAndTests -Lines $Source | Where-Object {
        $_.Code -match 'wb\.sheet_mut\(|wb\.dirty\s*='
    } | ForEach-Object { $_.LineNo })
    if (($actual -join ',') -cne ($Expected -join ',')) {
        throw "$Name expected $($Expected -join ',') but counted $($actual -join ',')"
    }
}

$write = 'fn edit() { wb.sheet_mut(0); }'
$dirty = 'fn finish() { wb.dirty = true; }'
Assert-ProductionLines 'whole test module' @('#![cfg(test)]', $write, $dirty) @()
Assert-ProductionLines 'module documentation' @('//! Helpers', '', ' // details', ' #![cfg(test)] // module', $write) @()
Assert-ProductionLines 'item only' @('#[cfg(test)]', $write, $dirty) @(3)
Assert-ProductionLines 'nested module' @('mod child {', '#![cfg(test)]', $write, '}', $dirty) @(3,5)
Assert-ProductionLines 'line comment' @('// #![cfg(test)]', $write) @(2)
Assert-ProductionLines 'block comment' @('/*', '#![cfg(test)]', '*/', $write) @(4)
Assert-ProductionLines 'nested block comment' @('/* outer /* inner */', '#![cfg(test)]', '*/', $write) @(4)
Assert-ProductionLines 'literal' @('const HEADER: &str = r#"', '#![cfg(test)]', '"#;', $write) @(4)
Assert-ProductionLines 'conditional production' @('#![cfg(any(test, windows))]', $write, $dirty) @(2,3)
Assert-ProductionLines 'case sensitive' @('#![cfg(TEST)]', $write) @(2)
Assert-ProductionLines 'normal' @($write, $dirty) @(1,2)
Write-Host 'Rust production metrics source filter tests passed.'
