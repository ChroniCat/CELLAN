#requires -Version 5.1
# libtest --list also includes ignored cases. Compare both lists before
# running a probe so an absent or reclassified test cannot count as coverage.
function Assert-CellanSelectedTests {
    param(
        [string[]]$Names,
        [AllowEmptyCollection()][string[]]$Listed,
        [AllowEmptyCollection()][string[]]$Optional,
        [switch]$Ignored
    )
    if (!$Names) { throw 'No tests selected.' }
    $pending = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($name in $Names) {
        if ([string]::IsNullOrWhiteSpace($name) -or !$pending.Add($name)) {
            throw "Empty or duplicate expected test: $name"
        }
    }
    foreach ($name in $Listed) {
        if (!$pending.Remove($name)) { throw "Duplicate or unexpected registered test: $name" }
    }
    if ($pending.Count) { throw "Missing registered tests: $($pending -join ', ')" }
    if (!$Ignored -and $Optional) { throw "Unexpected ignored tests: $($Optional -join ', ')" }
    if ($Ignored) {
        foreach ($name in $Optional) {
            if ($name -cnotin $Names -or !$pending.Add($name)) { throw "Unexpected ignored test: $name" }
        }
        if ($pending.Count -ne $Names.Count) { throw 'Expected ignored test was registered as an ordinary test.' }
    }
}

function Confirm-CellanTestRegistration {
    param(
        [Parameter(Mandatory)][string[]]$CargoTarget,
        [Parameter(Mandatory)][string[]]$Names,
        [switch]$Ignored
    )
    $listed = @(& cargo.exe test @CargoTarget -- --list --format terse --exact @Names)
    if ($LASTEXITCODE) { throw 'Cannot list the compiled test target.' }
    $optional = @(& cargo.exe test @CargoTarget -- --ignored --list --format terse --exact @Names)
    if ($LASTEXITCODE) { throw 'Cannot list ignored tests in the compiled target.' }
    $allNames = @(foreach ($line in $listed) { if ($line -cmatch '^(\S+): test$') { $Matches[1] } })
    $optionalNames = @(foreach ($line in $optional) { if ($line -cmatch '^(\S+): test$') { $Matches[1] } })
    Assert-CellanSelectedTests -Names $Names -Listed $allNames -Optional $optionalNames -Ignored:$Ignored
    Write-Host "[inventory] $($Names.Count) exact names, $($optionalNames.Count) ignored."
}
