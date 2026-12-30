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
