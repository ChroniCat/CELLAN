#![cfg(test)]
use super::*;

#[test]
fn m5p2b_889_reset_during_active_execution_cannot_restore_stale_state() {
    let _env = TestEnv::new("nonblocking_warm_reset");
    let host = MockWorkbookHost::new_with_sample();
    let backend = MontyBackend::new();
    let mut was_blocked = false;
    let mut reset = false;
    let _result = backend.execute(
        base_req("saved_total = 200\nprint('in progress')\nwb_read_range('Sales', 'A1:B3')"),
        &host,
        &CancelToken::new(),
        &mut |_| {
            if backend.state.try_lock().is_err() {
                was_blocked = true;
            } else if !reset && backend.state.try_lock().is_ok_and(|s| s.session.is_none()) {
                backend.reset_session();
                reset = true;
            }
        },
    );
    assert!(
        !was_blocked,
        "the progress callback cannot reset while the execution holds the state mutex"
    );
    assert!(reset);
    assert!(!backend.has_warm_session(), "a reset session was put back");
}

#[test]
fn m5p2b_889_final_progress_reset_cannot_return_an_old_patch() {
    let _env = TestEnv::new("m5p2b_final_progress_reset");
    let host = MockWorkbookHost::new_with_sample();
    let script = "wb_read_range('Sales', 'A1:B3')\nwb_set_cell(4,2,99,sheet='Sales')";
    for should_reset in [false, true] {
        let backend = MontyBackend::new();
        let mut reset = false;
        let outcome = backend
            .execute(base_req(script), &host, &CancelToken::new(), &mut |_| {
                if should_reset && backend.has_warm_session() {
                    backend.reset_session();
                    reset = true;
                }
            })
            .unwrap();
        assert_eq!(reset, should_reset);
        assert_eq!(
            outcome.ok, !reset,
            "stale success following final progress reset"
        );
        assert_eq!(outcome.staged_patch.is_some(), !reset);
        if reset {
            assert_eq!(outcome.error_code.as_deref(), Some("cancelled"));
        }
        assert_eq!(backend.has_warm_session(), !reset);
    }
}
