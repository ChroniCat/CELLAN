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
