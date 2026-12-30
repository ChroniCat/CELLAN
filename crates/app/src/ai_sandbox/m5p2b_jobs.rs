#![cfg(test)]
use super::*;

#[test]
fn m5p2b_852_reserve_before_receiving_and_release_on_abort() {
    let _env = crate::test_env::TestEnv::new("incoming_checkpoint_memory");
    let start = global_parent_checkpoint_bytes();
    let ceiling = start + 128 * 1024;
    {
        let mut a = ParentCheckpointVault::with_limits(96 * 1024, ceiling);
        let b = ParentCheckpointVault::with_limits(96 * 1024, ceiling);
        assert!(a.try_replace(vec![7; 80 * 1024]));
        let mut first = IncomingCheckpoint::begin(40 * 1024, &b);
        assert!(!first.rejected);
        first.buf.extend_from_slice(&[9; 1024]);
        let second = IncomingCheckpoint::begin(16 * 1024, &b);
        assert!(
            second.rejected && second.buf.capacity() == 0,
            "more bytes allocated than fit across active sessions"
        );
        assert_eq!(global_parent_checkpoint_bytes(), start + 120 * 1024);
        drop(first);
        assert_eq!(global_parent_checkpoint_bytes(), start + 80 * 1024);
        let mut third = IncomingCheckpoint::begin(48 * 1024, &b);
        assert!(!third.rejected);
        third.buf.resize(48 * 1024, 5);
        let mut b = b;
        assert!(third.finish(&mut b));
        assert_eq!(b.bytes().unwrap().len(), 48 * 1024);
        assert_eq!(global_parent_checkpoint_bytes(), ceiling);
        assert_eq!(a.bytes().unwrap()[7], 7);
    }
    assert_eq!(global_parent_checkpoint_bytes(), start);
}
