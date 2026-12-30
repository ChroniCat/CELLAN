#![cfg(test)]
use super::*;
thread_local! {static CALLS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}
pub(super) fn observe() {
    CALLS.set(CALLS.get() + 1);
}
#[test]
fn m5p2b_1343_folder_scan_completion_never_reresolves_the_existing_queue() {
    let env = crate::test_env::TestEnv::new("m5p2b_convert_queue");
    let root = env.path("new");
    std::fs::create_dir_all(&root).unwrap();
    let last = root.join("last.csv");
    std::fs::write(&last, b"a").unwrap();
    let mut panel = ConvertPanel::new(None);
    panel.add_files((0..499).map(|n| env.path(&format!("f{n}.csv"))).collect());
    assert_eq!(panel.queue.len(), 499);
    let finish = |panel: &mut ConvertPanel| {
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while panel.scan_job.is_some() {
            assert!(std::time::Instant::now() < limit);
            panel.poll_scan();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    CALLS.set(0);
    panel.scan_folder(root.clone());
    finish(&mut panel);
    assert_eq!(panel.queue.len(), 500);
    assert_eq!(panel.queue.last().unwrap().input.path, last);
    assert_eq!(
        CALLS.get(),
        0,
        "canonicalized paths while delivering a folder scan"
    );
    panel.scan_folder(root);
    finish(&mut panel);
    assert_eq!(panel.queue.len(), 500);
    assert_eq!(CALLS.get(), 0);
}
