#![cfg(test)]
use super::*;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

struct Pause {
    path: std::path::PathBuf,
    refresh: bool,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}
static GATE: Mutex<Option<Pause>> = Mutex::new(None);
pub(super) fn pause_guard(path: &std::path::Path, refresh: bool) {
    let gate = {
        let mut g = GATE.lock().unwrap();
        if !g
            .as_ref()
            .is_some_and(|v| v.path == path && v.refresh == refresh)
        {
            return;
        }
        g.take().unwrap()
    };
    let _ = gate.entered.send(());
    let _ = gate.release.recv_timeout(Duration::from_secs(5));
}

#[test]
fn m5p2b_1035_first_file_hold_and_refresh_are_covered_by_the_lease_clock() {
    let env = crate::test_env::TestEnv::new("host-lease-initial-io");
    for (refresh, late) in [(false, false), (true, false), (false, true), (true, true)] {
        let path = env.path(&format!("synthetic-{refresh}-{late}.xlsx"));
        std::fs::write(&path, b"workbook").unwrap();
        let (tx, rx) = mpsc::channel();
        let (resume, hold) = mpsc::channel();
        *GATE.lock().unwrap() = Some(Pause {
            path: path.clone(),
            refresh,
            entered: tx,
            release: hold,
        });
        let mut hb = HostHeartbeat::start_with_interval(
            path.clone(),
            7878,
            "test".into(),
            "isolated".into(),
            session_lock::now_ms(),
            "s".into(),
            None,
            None,
            None,
            false,
            Duration::from_secs(3600),
        );
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let t = host_lease::awake_now();
        let early = hb.take_status_at(t + Duration::from_secs(1)).lease_lost;
        let lost = if late {
            hb.take_status_at(t + Duration::from_secs(session_lock::STALE_SECS + 1))
                .lease_lost
        } else {
            None
        };
        let stopped = hb.shared.0.lock().unwrap().stopped;
        let _ = resume.send(());
        hb.stop();
        assert!(early.is_none());
        eprintln!("refresh={refresh} late={late} stopped={stopped}");
        assert_eq!(lost.is_some(), late, "refresh={refresh}");
        assert_eq!(stopped, late, "refresh={refresh}");
        assert!(session_lock::read(&path).is_none());
    }
}
