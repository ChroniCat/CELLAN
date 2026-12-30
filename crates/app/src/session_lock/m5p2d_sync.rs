#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_669_cloud_token_in_workbook_leaf_is_local() {
    let _env = crate::test_env::TestEnv::new("sync_local_path");
    // The real temporary folder intentionally skips all cloud heuristics.
    let dir = std::path::Path::new("synthetic-local-book");
    for leaf in [
        "记录.xlsx",
        "OneDrive明细.xlsx",
        "共享盘迁移预算.xlsx",
        "WPS网盘结算.xlsx",
        "同步盘外.xlsx",
    ] {
        let path = dir.join(leaf);
        assert!(!is_dir_marked_shared(&path));
        assert!(!is_network_path(&path), "{leaf}");
    }
    assert!(is_network_path(&dir.join("OneDrive/记录.xlsx")));
}

#[test]
fn m5p2d_sync_672_inherited_share_cannot_report_local_success() {
    let env = crate::test_env::TestEnv::new("sync_inherited_shared");
    let parent = env.path("group");
    let sub = parent.join("finance");
    let sis = parent.join("planning");
    for p in [&sub, &sis] {
        std::fs::create_dir_all(p).unwrap();
    }
    let parent_mark = parent.join(SHARED_MARKER);
    std::fs::write(&parent_mark, b"cellan-lan-share=1\n").unwrap();
    let child = sub.join("synthetic.xlsx");
    let sibling = sis.join("other.xlsx");
    assert!(is_dir_marked_shared(&child));
    let result = set_dir_marked_shared(&child, false);
    assert!(result.is_err());
    assert!(is_dir_marked_shared(&child));
    assert!(is_dir_marked_shared(&sibling));
    assert!(parent_mark.exists());
    let own = sub.join(SHARED_MARKER);
    set_dir_marked_shared(&child, true).unwrap();
    assert!(set_dir_marked_shared(&child, false).is_err());
    assert!(
        own.exists(),
        "cannot complete cancellation, leave local intent unchanged"
    );
}

#[test]
fn m5p2d_sync_684_only_primary_refusal_overrides_fresh_lease() {
    let _env = crate::test_env::TestEnv::new("sync_lease_policy");
    use std::io::ErrorKind::{ConnectionRefused, TimedOut};
    for reverse in [false, true] {
        let mut a = [(true, Err(TimedOut)), (false, Err(ConnectionRefused))];
        if reverse {
            a.reverse();
        }
        assert!(matches!(
            combine_host_outcomes(a),
            ParallelProbeOutcome::TimedOutOrOther
        ));
        let mut b = [(true, Err(ConnectionRefused)), (false, Err(TimedOut))];
        if reverse {
            b.reverse();
        }
        assert!(matches!(combine_host_outcomes(b), ParallelProbeOutcome::Refused));
        let mut c = [(true, Err(ConnectionRefused)), (false, Ok(()))];
        if reverse {
            c.reverse();
        }
        assert!(matches!(
            combine_host_outcomes(c),
            ParallelProbeOutcome::Reachable
        ));
    }
    assert!(matches!(
        combine_host_outcomes([(false, Err(ConnectionRefused))]),
        ParallelProbeOutcome::TimedOutOrOther
    ));
}
