#![cfg(test)]

// Keep the executable script tests next to their entry points. These offline
// checks cover the wiring without activating a host or a local publishing job.
const BENCH: &str = include_str!("../../../scripts/bench-office-compare.py");
const SESSION: &str = include_str!("../../../scripts/office-session.ps1");
const SERVICE: &str = include_str!("../../../scripts/update-service.ps1");
const RELEASE: &str = include_str!("../../../scripts/publish.ps1");

fn sequence(source: &str, parts: &[&str]) {
    let mut tail = source;
    for part in parts {
        tail = tail
            .split_once(part)
            .unwrap_or_else(|| panic!("missing or out of order: {part}"))
            .1;
    }
}

#[test]
fn benchmark_bounds_both_readiness_events_before_memory_sampling() {
    sequence(
        BENCH,
        &[
            "def run_cellan_trial(",
            "deadline = t_spawn + READY_TIMEOUT",
            "reader.start()",
            "events.get(timeout=",
            "if stamp > deadline",
            "[boot] first_frame ",
            "[open] editable ",
            "get_win32_mem_mb(proc.pid)",
            "proc.terminate()",
        ],
    );
    assert!(!BENCH.contains("proc.stderr.readline()"));
}

#[test]
fn excel_probe_work_is_outside_activation_and_has_a_blank_comparison() {
    sequence(
        SESSION,
        &[
            "$prior = @(",
            "$LaunchTimer.Start()",
            "New-Object -ComObject",
            "$LaunchTimer.Stop()",
            "$window = [long]$app.Hwnd",
        ],
    );
    sequence(
        BENCH,
        &[
            ". $SessionScript",
            "-LaunchTimer $swTotal",
            "$swTotal.Start()",
            "$excel.Ready",
            "$swTotal.Stop()",
            "run_excel_trial(None",
            "results[\"excel_blank\"]",
        ],
    );
}

#[test]
fn workflow_probes_do_not_mutate_the_next_case() {
    let oracle = include_str!("../../../scripts/formula_diff/oracle_com.ps1");
    sequence(
        oracle,
        &[
            "foreach ($c in $isolatedQueue)",
            "$wb.Close($false)",
            "$workbooks.Open($tempFixture",
            "$wsTarget = Get-OrCreateWorksheet",
            "Apply-TypedValueToCell",
        ],
    );
}

#[test]
fn initial_state_is_opened_after_disposable_formula_probe() {
    let state = include_str!("../../../scripts/formula_diff/stateful_oracle.ps1");
    sequence(
        state,
        &[
            "$probeBook = $workbooks.Add()",
            "$probeBook.Worksheets.Item(1)",
            "$p0.Formula2",
            "$probeBook.Close($false)",
            "foreach ($planObj in $Plans)",
        ],
    );
}

#[test]
fn acceptance_uses_raw_serial_and_typed_pivot_keys() {
    let probe = include_str!("../examples/acceptance_probe.rs");
    sequence(
        probe,
        &[
            "sheetcore::pivot::member_date(&it.key)",
            "raw_date_leaked(raw",
            "wb.display_cell(si, sample_row, col)",
            "raw_date_leaked(serial, &formatted_display",
        ],
    );
    assert!(!probe.contains("looks_like_raw_date_serial"));
}

#[test]
fn update_service_uses_the_same_quoted_arguments_for_start_and_autorun() {
    assert!(SERVICE.contains("-ArgumentList (Get-CellanUpdateArguments $ServeDir $Port)"));
    assert!(RELEASE.contains("Get-CellanUpdateArguments $serveDir $Port"));
}

#[test]
fn previous_port_is_checked_before_staging_or_stopping() {
    sequence(
        RELEASE,
        &[
            "Assert-CellanPublishPort $previousVersion $Port",
            "Get-CellanUpdateProcesses $previousServer $Port",
            "$keyDir =",
        ],
    );
    sequence(
        SERVICE,
        &[
            "Assert-CellanServicePort $row.CommandLine $Port",
            "$old = @(Get-CellanUpdateProcesses",
            "Copy-Item -LiteralPath $SourceExe",
            "$old | Stop-Process",
        ],
    );
}

#[test]
fn installer_never_deletes_destination_as_a_preparation_step() {
    sequence(
        SERVICE,
        &[
            "function Move-CellanFileWithRetry",
            "[IO.File]::Replace($Source, $Destination",
            "Move-CellanFileWithRetry $staged $ServerBin",
            "Start-Process -FilePath $ServerBin",
        ],
    );
    assert!(!SERVICE.contains("[IO.File]::Delete($Destination)"));
}

#[test]
fn unsupported_update_urls_fail_before_signing_or_version_edits() {
    sequence(
        RELEASE,
        &[
            "Assert-CellanUpdateUrl $UpdateUrl",
            "$keyDir =",
            "$pubBlob =",
        ],
    );
}

#[test]
fn release_inputs_are_scoped_to_the_candidate_build() {
    sequence(
        RELEASE,
        &[
            "function Invoke-ReleaseBuildEnvironment",
            "$env:CELLAN_RELEASE_COMMIT = $Commit",
            "& $Build",
            "finally {",
            "SetEnvironmentVariable($name, $previous[$name]",
            "Invoke-ReleaseBuildEnvironment $releaseCommit $UpdateUrl $pubHex {",
            "Invoke-ReleaseCargoBuild -AllowOnlineFallback:",
            "Assert-ReleaseBuildInputs 'before signing'",
        ],
    );
}
