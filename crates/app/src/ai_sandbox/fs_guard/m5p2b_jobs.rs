#![cfg(test)]
use super::*;
thread_local! { static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
thread_local! { static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(super) fn visited() {
    VISITED.set(VISITED.get() + 1);
}
pub(super) fn record() {
    SCANNED.set(SCANNED.get() + 1);
}

#[test]
fn m5p2b_886_successive_pages_share_one_bounded_listing_and_notice_changes() {
    let env = crate::test_env::TestEnv::new("m5p2b_paging");
    let dir = env.path("wide");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..104 {
        fs::write(dir.join(format!("{i:03}.csv")), []).unwrap();
    }
    let specs = mount_specs_from_paths(std::slice::from_ref(&dir));
    let root = specs[0].virtual_path.as_str();
    let mut mounts = ReadOnlyMounts::from_specs(&specs).unwrap();
    SCANNED.set(0);
    VISITED.set(0);
    let mut names = Vec::new();
    for offset in (0..104).step_by(8) {
        let p = mounts
            .list_files_page(root, false, None, 8, false, offset, None, None)
            .unwrap();
        assert_eq!(p.has_more, offset < 96);
        assert!(!p.incomplete);
        names.extend(p.entries.into_iter().map(|e| e.name));
    }
    assert_eq!(
        names,
        (0..104).map(|i| format!("{i:03}.csv")).collect::<Vec<_>>()
    );
    assert_eq!(
        SCANNED.get(),
        104,
        "each continuation sorted the entire directory again"
    );
    assert_eq!(VISITED.get(), 104 + 12);
    assert_eq!(mounts.listing.bytes, 0);
    let first = mounts
        .list_files_page(root, false, None, 8, false, 0, None, None)
        .unwrap();
    assert!(first.has_more);
    fs::write(dir.join("000-new.csv"), []).unwrap();
    let next = mounts.list_files_page(root, false, None, 8, false, 8, None, None);
    assert!(
        next.is_err() || next.unwrap().incomplete,
        "do not silently shift rows between pages"
    );
}

#[test]
fn m5p2b_886_filtered_offsets_share_rows_without_reusing_other_cursors() {
    let env = crate::test_env::TestEnv::new("m5p2b_filters");
    let dir = env.path("mixed");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..128 {
        for ext in ["csv", "xls"] {
            fs::write(dir.join(format!("{i:03}.{ext}")), []).unwrap();
        }
    }
    let specs = mount_specs_from_paths(std::slice::from_ref(&dir));
    let root = specs[0].virtual_path.as_str();
    let mut mounts = ReadOnlyMounts::from_specs(&specs).unwrap();
    SCANNED.set(0);
    VISITED.set(0);
    for offset in (0..128).step_by(4) {
        let p = mounts
            .list_files_page(
                root,
                false,
                Some(&[".CSV".into()]),
                4,
                false,
                offset,
                None,
                None,
            )
            .unwrap();
        assert_eq!(p.has_more, offset < 124);
        assert_eq!(p.entries[0].name, format!("{offset:03}.csv"));
        assert!(mounts.listing.bytes <= LISTING_RETAIN_BYTES);
    }
    assert_eq!(SCANNED.get(), 256);
    assert_eq!(VISITED.get(), 256 + 31);
    mounts
        .list_files_page(root, false, None, 4, false, 0, None, None)
        .unwrap();
    let changed = mounts
        .list_files_page(root, false, Some(&["xls".into()]), 4, false, 4, None, None)
        .unwrap();
    assert_eq!(changed.entries[0].name, "004.xls");
    let prior = mounts
        .list_files_page(root, false, Some(&["xls".into()]), 4, false, 1, None, None)
        .unwrap();
    assert_eq!(prior.entries[0].name, "001.xls");
}

#[test]
fn m5p2b_886_over_budget_page_cannot_silently_shift_a_changed_directory() {
    let env = crate::test_env::TestEnv::new("m5p2b_paging_overflow");
    let dir = env.path("overflow");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..256 {
        fs::write(dir.join(format!("{i:03}.csv")), []).unwrap();
    }
    let specs = mount_specs_from_paths(std::slice::from_ref(&dir));
    let root = specs[0].virtual_path.as_str();
    let mut mounts = ReadOnlyMounts::from_specs(&specs).unwrap();
    mounts.listing_budget = 2048;
    let first = mounts
        .list_files_page(root, false, None, 8, false, 0, None, None)
        .unwrap();
    assert!(first.has_more && !first.incomplete);
    assert!(mounts.listing.directories.is_empty() && mounts.listing.bytes <= 2048);
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(dir.join("000-new.csv"), []).unwrap();
    let next = mounts.list_files_page(root, false, None, 8, false, 8, None, None);
    assert!(
        next.is_err() || next.unwrap().incomplete,
        "directory changed between uncached pages"
    );
}
