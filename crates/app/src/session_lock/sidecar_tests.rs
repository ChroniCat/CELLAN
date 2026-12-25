use super::*;
use crate::doc_io::save::check_save_host;
use crate::test_env::TestEnv;
use std::fs;

#[test]
fn three_workbooks_share_one_hidden_folder_and_withdraw_independently() {
    let env = TestEnv::new("shared-hidden-cards");
    let root = env.path("team");
    fs::create_dir(&root).unwrap();
    let files = ["汇总.xlsx", "汇总附表.xlsx", "货柜跟踪表.xlsx"].map(|n| root.join(n));
    let folder = root.join(".~CELLAN");
    for file in &files {
        fs::write(file, b"workbook").unwrap();
        assert!(read(file).is_none());
        assert!(!has_fresh_election(file));
        assert!(check_save_host(file, None).is_none());
        withdraw_host_session(file, "absent");
    }
    assert!(!folder.exists(), "只读探测与空撤卡不能建目录");

    let start = std::sync::Barrier::new(files.len());
    std::thread::scope(|scope| {
        for (index, file) in files.iter().enumerate() {
            let start = &start;
            scope.spawn(move || {
                let id = format!("host-{index}");
                start.wait();
                assert!(claim_election_for(file, &id));
                write_session(file, "team.test:7878", "host", &id, 1).unwrap();
                refresh_election(file, &id);
                assert_eq!(lock_path(file).parent(), Some(sidecar_dir(file).as_path()));
                assert_eq!(read(file).unwrap().session, id);
            });
        }
    });
    assert_eq!(fs::read_dir(&root).unwrap().count(), 4);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 6);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        assert_ne!(fs::metadata(&folder).unwrap().file_attributes() & 0x02, 0);
    }
    let first = &files[0];
    write_join_blocked_hint(first, "访客");
    assert_eq!(read_join_blocked_hint(first).as_deref(), Some("访客"));
    assert!(folder.join(".~sheetflow-汇总.xlsx.fw").is_file());
    let dead_stale = dead_claim_path(first, "gone").unwrap();
    fs::write(&dead_stale, b"").unwrap();
    backdate(&dead_stale);
    let dead_fresh = dead_claim_path(first, "active").unwrap();
    fs::write(&dead_fresh, b"").unwrap();
    withdraw_host_session(first, "host-0");
    assert!(!dead_stale.exists() && !fw_hint_path(first).exists());
    assert!(
        dead_fresh.exists(),
        "fresh active .dead-* marker must NOT be unlinked by cleanup_stale_aux_files"
    );
    fs::remove_file(&dead_fresh).unwrap();
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 4);
    for (index, file) in files.iter().enumerate().skip(1) {
        let id = format!("host-{index}");
        assert_eq!(read(file).unwrap().session, id);
        assert_eq!(read_election(file).unwrap().0, id);
        withdraw_host_session(file, &id);
    }
    assert!(!folder.exists());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
    for file in files {
        assert_eq!(fs::read(file).unwrap(), b"workbook");
    }
}

#[test]
fn sidecar_cleanup_preserves_unrelated_files_and_rejects_name_collisions() {
    let env = TestEnv::new("sidecar-collision");
    let file = env.path("a.xlsx");
    let folder = sidecar_dir(&file);
    fs::write(&folder, b"reserved").unwrap();
    assert!(!claim_election_for(&file, "blocked"));
    assert!(write_session(&file, "team.test:7878", "host", "blocked", 1).is_err());
    assert!(check_save_host(&file, None).is_some());
    assert_eq!(fs::read(&folder).unwrap(), b"reserved");
    assert!(!legacy_path(&file, "lock").exists());
    assert!(!legacy_path(&file, "elect").exists());

    fs::remove_file(&folder).unwrap();
    assert!(claim_election_for(&file, "first"));
    write_session(&file, "team.test:7878", "host", "first", 1).unwrap();
    let other = env.path("a.xlsx.dead-other.xlsx");
    let other_marker = dead_claim_path(&other, "next").unwrap();
    fs::write(&other_marker, b"other").unwrap();
    fs::write(folder.join("keep.txt"), b"keep").unwrap();
    withdraw_host_session(&file, "first");
    assert_eq!(fs::read(other_marker).unwrap(), b"other");
    assert_eq!(fs::read(folder.join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn legacy_election_or_incomplete_card_defers_promotion_and_save() {
    let env = TestEnv::new("legacy-claim");
    let file = env.path("legacy.xlsx");
    for suffix in ["elect", "lock"] {
        let path = legacy_path(&file, suffix);
        fs::write(&path, b"version=2").unwrap();
        assert!(!claim_election_for(&file, "new"));
        assert_eq!(
            probe_failover(&file, None, None, "", false),
            FailoverProbe::WaitElection
        );
        assert!(check_save_host(&file, None).is_some());
        assert_eq!(fs::read(&path).unwrap(), b"version=2");
        assert!(!sidecar_dir(&file).exists());
        backdate(&path);
    }
    assert!(claim_election_for(&file, "new"));
    write_session(&file, "team.test:7878", "new", "new", 1).unwrap();
    assert!(check_save_host(&file, Some("new")).is_none());
    withdraw_host_session(&file, "new");
    assert!(legacy_path(&file, "lock").exists());
    assert!(legacy_path(&file, "elect").exists());
}

fn backdate(path: &Path) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(STALE_SECS + 60),
        )
        .unwrap();
}

#[test]
fn live_legacy_host_wins_even_after_new_host_publishes() {
    let env = TestEnv::new("legacy-late-host");
    let file = env.path("ledger.xlsx");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let old = env.path(".~sheetflow-ledger.xlsx.lock");
    let body = format!(
        "host={}\nuser=旧版\nsession=old\nbeat=1\npeers=1\n",
        listener.local_addr().unwrap()
    );
    fs::write(&old, &body).unwrap();
    backdate(&old);
    assert_eq!(read(&file).unwrap().session, "old");
    assert!(!claim_election_takeover(&file, "new", Some("old")));
    assert!(check_save_host(&file, None).unwrap().contains("旧版"));

    fs::remove_file(&old).unwrap();
    assert!(claim_election_for(&file, "new"));
    write_session(&file, "team.test:7878", "new", "new", 1).unwrap();
    fs::write(&old, &body).unwrap();
    backdate(&old);
    let observed = read_for_coordination(&file, &mut ProbeCache::new()).unwrap();
    assert_eq!(observed.session, "old");
    assert!(!wins_tiebreak_with_peers(1, "new", Some(5), &observed));
    assert!(
        matches!(probe_failover(&file, None, Some("new"), "", false), FailoverProbe::JoinNewHost(info) if info.session == "old")
    );
    assert!(
        check_save_host(&file, Some("new"))
            .unwrap()
            .contains("旧版")
    );
    assert!(write_session(&file, "team.test:7878", "new", "new", 1).is_err());
    withdraw_host_session(&file, "new");
    assert!(!lock_path(&file).exists());
    assert_eq!(fs::read_to_string(old).unwrap(), body);
}

#[test]
fn stale_legacy_card_does_not_mask_current_host_or_use_its_timestamp() {
    let env = TestEnv::new("stale-legacy-card");
    let file = env.path("ledger.xlsx");
    let old = legacy_path(&file, "lock");
    fs::write(&old, "host=old.test:7878\nsession=old\nbeat=1\n").unwrap();
    let old_info = read(&file).unwrap();
    assert_eq!(
        probe_host_for_file(&file, &old_info),
        HostLiveness::UnreachableButFresh
    );
    assert!(!claim_election_for(&file, "new"));
    backdate(&old);
    assert!(claim_election_for(&file, "new"));
    write_session(&file, "team.test:7878", "新版", "new", 1).unwrap();
    assert_eq!(probe_host_for_file(&file, &old_info), HostLiveness::Dead);
    assert_eq!(
        read_for_coordination(&file, &mut ProbeCache::new())
            .unwrap()
            .session,
        "new"
    );
    assert!(check_save_host(&file, Some("new")).is_none());
    assert!(check_save_host(&file, None).unwrap().contains("新版"));
    assert!(!claim_election_for(&file, "third"));
    withdraw_host_session(&file, "new");
}

#[test]
fn cancelled_election_removes_only_its_empty_directory() {
    let env = TestEnv::new("cancelled-election");
    let file = env.path("cancel.xlsx");
    assert!(claim_election_for(&file, "cancel"));
    release_election_for(&file, "other");
    assert!(elect_path(&file).exists());
    release_election_for(&file, "cancel");
    assert!(!sidecar_dir(&file).exists());
}
