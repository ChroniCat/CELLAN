#![cfg(test)]
#![cfg(windows)]
use super::*;

#[test]
fn m5p2b_495_clipboard_exit_does_not_wait_for_a_busy_renderer() {
    use std::sync::mpsc;
    use std::time::Duration;
    let _env = crate::test_env::TestEnv::new("delayed-shutdown-deadline");
    let (release, go) = mpsc::channel();
    let (ready, wait) = mpsc::channel();
    let (done, completed) = mpsc::channel();
    let (exited, cleanup) = mpsc::channel();
    let request = Arc::new(AtomicU8::new(PUBLISHED));
    let worker = Worker {
        window: 0,
        request: request.clone(),
        deadline: Default::default(),
        thread: std::thread::spawn(move || {
            let _ = ready.send(());
            let _ = go.recv_timeout(Duration::from_secs(5));
            let _ = exited.send(());
        }),
    };
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    let idle = Worker {
        window: 0,
        request: Arc::new(AtomicU8::new(PUBLISHED)),
        deadline: Default::default(),
        thread: std::thread::spawn(|| {}),
    };
    let exit = std::thread::spawn(move || {
        finish_retiring_workers(vec![worker, idle], Duration::from_millis(15));
        let _ = done.send(());
    });
    let bounded = completed.recv_timeout(Duration::from_secs(1)).is_ok();
    // Always unblock our stand-in and finish cleanup, including on baseline failure.
    let _ = release.send(());
    cleanup.recv_timeout(Duration::from_secs(2)).unwrap();
    exit.join().unwrap();
    assert_eq!(request.load(Ordering::Acquire), FINISH);
    assert!(bounded, "shutdown waited for the blocked renderer");
}
