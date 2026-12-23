use super::*;

#[path = "../../../core/tests/support/stress.rs"]
mod stress;

#[test]
fn absent_election_does_not_promote_over_a_live_host() {
    let env = crate::test_env::TestEnv::new("live-host-without-elect");
    let file = env.path("ledger.xlsx");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    write_session(&file, &addr, "original", "old", 10).unwrap();
    // A legacy host can advertise a healthy room without an election file.
    assert!(!claim_election_takeover(&file, "new", Some("old")));
    assert!(!elect_path(&file).exists());
    assert_eq!(read(&file).unwrap().session, "old");
    assert!(claim_election_for(&file, "old"));
    refresh_election(&file, "");
    assert_eq!(read_election(&file).unwrap().0, "old");
}

#[cfg(windows)]
#[test]
fn temporarily_unreadable_discovery_card_defers_promotion() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("busy-discovery");
    let file = env.path("ledger.xlsx");
    write_session(&file, "office.test:7878", "host", "older", 10).unwrap();
    let exclusive = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(lock_path(&file))
        .unwrap();
    assert!(!claim_election_for(&file, "next"));
    drop(exclusive);
    assert!(!elect_path(&file).exists());
    assert_eq!(read(&file).unwrap().session, "older");
}

#[test]
fn host_can_publish_after_reclaiming_an_incomplete_expired_discovery_card() {
    let env = crate::test_env::TestEnv::new("expired-discovery");
    let file = env.path("ledger.xlsx");
    ensure_sidecar_dir(&file).unwrap();
    std::fs::write(lock_path(&file), b"version=2").unwrap();
    assert!(!claim_election_for(&file, "new"));
    set_age(&lock_path(&file), true);
    assert!(claim_election_for(&file, "new"));
    publish_session_card(
        &file,
        "office.test:7878",
        &[],
        "second",
        "new",
        2,
        "",
        Some(1),
        DiscoveryWrite::Heartbeat {
            observed: None,
            won_tiebreak: false,
        },
        &mut ProbeCache::new(),
    )
    .unwrap();
    assert_eq!(read(&file).unwrap().session, "new");
}

#[cfg(windows)]
#[test]
fn expired_owner_cannot_acknowledge_a_failed_renewal() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("unwritable-renewal");
    let file = env.path("ledger.xlsx");
    assert!(claim_election_for(&file, "old"));
    let elect = elect_path(&file);
    set_age(&elect, true);
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&elect)
        .unwrap();
    assert!(!claim_election_for(&file, "old"));
    drop(reader);
    assert!(claim_election_for(&file, "new"));
    assert_eq!(read_election(&file).unwrap().0, "new");
}

fn set_age(path: &Path, old: bool) {
    unhide_before_replace(path);
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let now = std::time::SystemTime::now();
    let time = if old {
        now - std::time::Duration::from_secs(STALE_SECS + 100)
    } else {
        now
    };
    file.set_modified(time).unwrap();
    drop(file);
    hide_sidecar(path);
}

#[test]
fn delayed_renewal_and_release_cannot_change_a_successor() {
    let env = crate::test_env::TestEnv::new("delayed-election-write");
    let file = env.path("ledger.xlsx");
    let election = elect_path(&file);
    assert!(claim_election_for(&file, "before"));
    let observed = read_election(&file).unwrap();
    // Pause after reading the old record and complete a real takeover before
    // dispatching either of the old host's two pending filesystem operations.
    set_age(&election, true);
    assert!(claim_election_for(&file, "after"));
    assert!(!change_election_if_current(&file, Some(&observed), || {
        atomic_write_text(&election, &format_election("before")).is_ok()
    }));
    assert!(!change_election_if_current(&file, Some(&observed), || {
        remove_file_retry(&election).is_ok()
    }));
    release_election(&file);
    assert_eq!(read_election(&file).unwrap().0, "after");
}

#[test]
fn delayed_heartbeat_and_cleanup_preserve_the_successors_discovery_card() {
    let env = crate::test_env::TestEnv::new("discovery-handoff");
    let file = env.path("ledger.xlsx");
    let host = "office.test:7878";
    assert!(claim_election_for(&file, "old"));
    write_session(&file, host, "first", "old", 1).unwrap();
    let old_view = read(&file).unwrap();
    assert!(claim_election_takeover(&file, "new", Some("old")));
    // The old card can still be visible just after the election changed hands.
    let old_beat = || {
        publish_session_card(
            &file,
            host,
            &[],
            "first",
            "old",
            1,
            "",
            Some(2),
            DiscoveryWrite::Heartbeat {
                observed: Some(&old_view),
                won_tiebreak: false,
            },
            &mut ProbeCache::new(),
        )
    };
    assert_eq!(
        old_beat().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    write_session(&file, host, "second", "new", 2).unwrap();
    let successor = read(&file).unwrap();
    assert!(old_beat().is_err());
    assert!(write_session(&file, host, "first", "old", 1).is_err());
    remove_for_session(&file, "old");
    assert_eq!(read(&file).unwrap().session, "new");
    // A cleanup owns the guard from its ownership check through its unlink.
    let deleting = discovery_guard(&file).unwrap();
    assert!(write_session(&file, host, "third", "new", 2).is_err());
    remove_for_session(&file, "new");
    assert_eq!(read(&file).unwrap().user, "second");
    drop(deleting);

    // Independent rooms that have actually observed one another may still
    // honor the existing peer-count tiebreak even if the loser owns .elect.
    assert!(wins_tiebreak_with_peers(1, "old", Some(2), &successor));
    publish_session_card(
        &file,
        host,
        &[],
        "first",
        "old",
        1,
        "",
        Some(2),
        DiscoveryWrite::Heartbeat {
            observed: Some(&successor),
            won_tiebreak: true,
        },
        &mut ProbeCache::new(),
    )
    .unwrap();
    assert_eq!(read(&file).unwrap().session, "old");
}

#[test]
fn concurrent_candidates_only_promote_one_expired_election() {
    let env = crate::test_env::TestEnv::new("expired-election-contenders");
    let file = env.path("ledger.xlsx");
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 3) {
        let old = format!("departed-{seed}");
        assert!(claim_election_for(&file, &old));
        set_age(&elect_path(&file), true);
        if seed % 2 == 1 {
            // An interrupted older client can leave its reclaim marker behind.
            let abandoned = dead_claim_path(&file, &old).unwrap();
            std::fs::write(&abandoned, b"").unwrap();
            set_age(&abandoned, true);
        }
        let mut rng = stress::Rng::new(seed);
        let nodes = 3 + rng.below(3);
        let ready = std::sync::Barrier::new(nodes);
        let winners = std::thread::scope(|scope| {
            let mut candidates = Vec::new();
            for i in 0..nodes {
                let file = &file;
                let ready = &ready;
                candidates.push(scope.spawn(move || {
                    let id = format!("candidate-{seed}-{i}");
                    ready.wait();
                    claim_election_for(file, &id).then_some(id)
                }));
            }
            candidates
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(winners.len(), 1, "seed={seed} winners={winners:?}");
        assert_eq!(read_election(&file).unwrap().0, winners[0]);
        release_election_for(&file, &winners[0]);
    }
}

#[test]
fn seeded_room_hosts_follow_shared_filesystem_leases() {
    let env = crate::test_env::TestEnv::new("seeded-smb-lease");
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 3) {
        let mut rng = stress::Rng::new(seed);
        let file = env.path(&format!("room-{seed}.xlsx"));
        let sessions: Vec<_> = (0..3 + rng.below(3)).map(|i| format!("host-{i}")).collect();
        // Track discovery and election separately. During startup, disconnect or
        // recovery either sidecar can temporarily exist on its own.
        let mut election = None;
        let mut advertised = None;
        let mut expired = false;
        for step in 0..stress::count("CELLAN_STRESS_STEPS", 20) {
            let node = rng.below(sessions.len());
            let op = rng.below(8);
            match op {
                0..=2 => {
                    let same = election == Some(node);
                    let can_win = same
                        || ((election.is_none() || expired)
                            && advertised.is_none_or(|host| host == node));
                    assert_eq!(
                        claim_election_for(&file, &sessions[node]),
                        can_win,
                        "claim seed={seed} step={step} node={node} election={election:?} advertised={advertised:?} expired={expired}"
                    );
                    if can_win {
                        election = Some(node);
                        expired = false;
                    }
                }
                3 => {
                    release_election_for(&file, &sessions[node]);
                    remove_for_session(&file, &sessions[node]);
                    if election == Some(node) {
                        election = None;
                        expired = false;
                    }
                    if advertised == Some(node) {
                        advertised = None;
                    }
                }
                4 => {
                    if let Some(host) = election {
                        // A hostname-only card has no numeric probe endpoint. The
                        // normal liveness path then uses the server's file clock.
                        write_session(&file, "office.test:7878", "editor", &sessions[host], 10)
                            .unwrap();
                        advertised = Some(host);
                        refresh_election(&file, &sessions[host]);
                        expired = false;
                    }
                }
                5 => {
                    // Host disconnected and stopped renewing. Its wall-clock beat
                    // can still be in the future while the filesystem lease expires.
                    if let Some(host) = election {
                        if let Some(card) = advertised.take() {
                            remove_for_session(&file, &sessions[card]);
                        }
                        let beat = if rng.below(2) == 0 {
                            now_secs() + 120
                        } else {
                            now_secs() - 120
                        };
                        let record = format!(
                            "machine=remote\npid=1\nbeat={beat}\nsession={}\n",
                            sessions[host]
                        );
                        atomic_write_text(&elect_path(&file), &record).unwrap();
                        set_age(&elect_path(&file), true);
                        expired = true;
                    }
                }
                6 => {
                    if let Some(host) = advertised {
                        release_election_for(&file, &sessions[host]);
                        if election == Some(host) {
                            election = None;
                            expired = false;
                        }
                    }
                }
                _ => {
                    if let Some(host) = election {
                        refresh_election(&file, &sessions[host]);
                        expired = false;
                    }
                }
            }
            assert_eq!(
                read_election(&file).map(|e| e.0),
                election.map(|i| sessions[i].clone()),
                "election seed={seed} step={step} op={op}"
            );
            assert_eq!(
                read(&file).map(|e| e.session),
                advertised.map(|i| sessions[i].clone()),
                "card seed={seed} step={step} op={op}"
            );
        }
    }
}

#[test]
fn foreign_save_host_blocks_fresh_modern_election_and_allows_owner_or_stale() {
    let env = crate::test_env::TestEnv::new("h5-modern-elect-save");
    let file = env.path("ledger.xlsx");
    std::fs::write(&file, b"workbook").unwrap();

    // Another client holds fresh `.~CELLAN/*.elect` before writing `.lock`.
    assert!(claim_election_for(&file, "sess-electing"));
    assert!(read(&file).is_none());
    assert!(
        foreign_save_host(&file, None).is_err(),
        "unhosted writer must be blocked while another client holds fresh modern .elect"
    );
    assert!(
        foreign_save_host(&file, Some("sess-other")).is_err(),
        "different session must be blocked while another client holds fresh modern .elect"
    );
    assert!(
        foreign_save_host(&file, Some("sess-electing"))
            .unwrap()
            .is_none(),
        "election owner must be allowed to save"
    );

    // Once `.elect` is proven stale (> STALE_SECS) with no live host card, saving is allowed.
    let stale_beat = now_secs().saturating_sub(STALE_SECS + 100);
    atomic_write_text(
        &elect_path(&file),
        &format!("machine=REMOTE\npid=1\nbeat={stale_beat}\nsession=sess-electing\n"),
    )
    .unwrap();
    set_age(&elect_path(&file), true);
    assert!(
        foreign_save_host(&file, None).unwrap().is_none(),
        "proven-stale modern .elect must not block save"
    );

    // Corrupt / 0-byte fresh `.elect` must fail closed.
    unhide_before_replace(&elect_path(&file));
    std::fs::write(elect_path(&file), b"").unwrap();
    assert!(
        foreign_save_host(&file, None).is_err(),
        "fresh unreadable modern .elect must fail closed"
    );
}

#[test]
fn foreign_save_host_classifies_unreachable_path_and_permission_errors() {
    let env = crate::test_env::TestEnv::new("m5-save-host-err-classify");

    let denied = classify_save_host_io_err(&std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "denied",
    ));
    assert!(denied.contains("权限"), "got: {denied}");
    assert!(!denied.contains("无法确认工作簿的协作状态"));

    let missing = classify_save_host_io_err(&std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "missing",
    ));
    assert!(missing.contains("无法访问共享盘路径"), "got: {missing}");
    assert!(!missing.contains("无法确认工作簿的协作状态"));

    #[cfg(windows)]
    {
        let err5 = classify_save_host_io_err(&std::io::Error::from_raw_os_error(5));
        assert!(err5.contains("权限"), "os error 5 got: {err5}");
        for code in [2, 3, 53, 64, 67, 1231] {
            let msg = classify_save_host_io_err(&std::io::Error::from_raw_os_error(code));
            assert!(
                msg.contains("无法访问共享盘路径"),
                "os error {code} must report unreachable path, got: {msg}"
            );
        }
        if let Some(drive) = (b'E'..=b'Z')
            .rev()
            .find(|&d| std::fs::metadata(format!("{}:\\", d as char)).is_err())
        {
            let disconnected = PathBuf::from(format!("{}:\\finance\\book.xlsx", drive as char));
            let err = foreign_save_host(&disconnected, None).unwrap_err();
            assert!(
                err.contains("无法访问共享盘路径"),
                "disconnected/unmapped drive must report unreachable path, got: {err}"
            );
        }
    }

    let other = classify_save_host_io_err(&std::io::Error::other("协作目录已被同名文件占用"));
    assert_eq!(other, SAVE_HOST_BUSY_MSG);

    // Local save into a not-yet-created subdirectory under an existing drive remains allowed.
    let fresh_local = env.path("not_created_yet/new_book.xlsx");
    assert!(foreign_save_host(&fresh_local, None).unwrap().is_none());
}

#[test]
fn publish_session_card_protects_foreign_unreachable_fresh_and_transfers_elect_on_tiebreak() {
    let env = crate::test_env::TestEnv::new("h11-publish-unreachable-and-tiebreak");
    let file = env.path("ledger.xlsx");
    std::fs::write(&file, b"workbook").unwrap();

    // 1. Even if session A owns `.elect`, a non-tiebreak heartbeat observing a foreign
    //    `UnreachableButFresh` `.lock` MUST return WouldBlock without clobbering `.lock`.
    assert!(claim_election_for(&file, "sess-a"));
    let foreign_body = format!(
        "version=2\nfile=ledger.xlsx\nhost=office.test:7878\nhosts=office.test:7878\nuser=HostB\nmachine=PC-B\npid=22\nbeat={}\nsession=sess-b\nstarted_ms=2000\npeers=1\n",
        now_secs()
    );
    atomic_write_text(&lock_path(&file), &foreign_body).unwrap();
    let foreign_b = read(&file).unwrap();
    assert_eq!(
        probe_host_for_file(&file, &foreign_b),
        HostLiveness::UnreachableButFresh
    );
    let err = publish_session_card(
        &file,
        "office.test:7879",
        &[],
        "HostA",
        "sess-a",
        1000,
        "",
        Some(2),
        DiscoveryWrite::Heartbeat {
            observed: Some(&foreign_b),
            won_tiebreak: false,
        },
        &mut ProbeCache::new(),
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(
        read(&file).unwrap().session,
        "sess-b",
        "foreign UnreachableButFresh .lock must never be clobbered"
    );

    // 2. When `won_tiebreak == true` succeeds, `.elect` transfers atomically from loser to winner
    //    so the winner's next regular heartbeat succeeds immediately.
    release_election_for(&file, "sess-a");
    remove(&file);
    assert!(claim_election_for(&file, "sess-loser"));
    write_session_full(
        &file,
        "office.test:7878",
        &[],
        "Loser",
        "sess-loser",
        2000,
        "",
        Some(1),
    )
    .unwrap();
    let loser_card = read(&file).unwrap();
    assert!(election_owned_by_card(&file, &loser_card));
    assert!(wins_tiebreak_with_peers(
        1000,
        "sess-winner",
        Some(3),
        &loser_card
    ));
    publish_session_card(
        &file,
        "office.test:7879",
        &[],
        "Winner",
        "sess-winner",
        1000,
        "",
        Some(3),
        DiscoveryWrite::Heartbeat {
            observed: Some(&loser_card),
            won_tiebreak: true,
        },
        &mut ProbeCache::new(),
    )
    .unwrap();
    let winner_card = read(&file).unwrap();
    assert_eq!(winner_card.session, "sess-winner");
    assert_eq!(
        read_election(&file).map(|e| e.0),
        Some("sess-winner".to_string()),
        "tiebreak winner must receive .elect ownership atomically"
    );
    assert!(election_owned_by_card(&file, &winner_card));
    assert!(!election_owned_by_card(&file, &loser_card));
    publish_session_card(
        &file,
        "office.test:7879",
        &[],
        "Winner",
        "sess-winner",
        1000,
        "",
        Some(3),
        DiscoveryWrite::Heartbeat {
            observed: Some(&winner_card),
            won_tiebreak: false,
        },
        &mut ProbeCache::new(),
    )
    .unwrap();

    // 3. When `.elect` is absent before `won_tiebreak == true`, `.elect` is created for winner.
    release_election_for(&file, "sess-winner");
    assert!(!elect_path(&file).exists());
    let cur_card = read(&file).unwrap();
    publish_session_card(
        &file,
        "office.test:7880",
        &[],
        "Winner2",
        "sess-winner-2",
        500,
        "",
        Some(4),
        DiscoveryWrite::Heartbeat {
            observed: Some(&cur_card),
            won_tiebreak: true,
        },
        &mut ProbeCache::new(),
    )
    .unwrap();
    assert_eq!(
        read_election(&file).map(|e| e.0),
        Some("sess-winner-2".to_string())
    );

    // 4. `refresh_election_checked` reports true for owner and false when foreign fresh `.elect` exists.
    assert!(refresh_election_checked(&file, "sess-winner-2"));
    assert!(!refresh_election_checked(&file, "sess-intruder"));
    assert_eq!(
        read_election(&file).map(|e| e.0),
        Some("sess-winner-2".to_string())
    );
    withdraw_host_session(&file, "sess-winner-2");
}
