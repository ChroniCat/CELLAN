#![cfg(test)]

use super::*;
use crate::UpdateUiState;
use crate::test_env::TestEnv;
use crate::update::{self, cng::TestKeyPair, make_test_signed_release};
use std::net::SocketAddrV4;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const NOTE: &str = "[CELLAN:windows-x86_64-v3] 修复保存问题";
fn key(env: &TestEnv) -> TestKeyPair {
    let kp = TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
    kp
}

fn offer(kp: &TestKeyPair, source: UpdateSource, version: &str) -> AvailableUpdate {
    AvailableUpdate {
        manifest: make_test_signed_release(kp, version, b"MZtest", NOTE).0,
        source,
    }
}

fn local() -> UpdateSource {
    UpdateSource::Lan {
        endpoint: SocketAddrV4::new([192, 168, 23, 7].into(), 48769),
    }
}

fn internal() -> UpdateSource {
    UpdateSource::Http {
        base_url: "http://127.0.0.1:12345".into(),
    }
}

#[test]
fn platform_marker_is_authenticated_and_legacy_is_scoped_to_configured_sources() {
    let env = TestEnv::new("update-target");
    let kp = key(&env);
    let mut good = offer(&kp, UpdateSource::GitHub, "99.1");
    assert!(valid_for_source(&good));
    assert_eq!(display_notes(&good.manifest.notes), "修复保存问题");
    good.manifest.notes = "[CELLAN:windows-x86_64-v3] Other".into();
    assert!(!valid_for_source(&good));
    let mut renamed = offer(&kp, local(), "99.1");
    renamed.manifest.exe = "CELLAN-win7.exe".into();
    assert!(!valid_for_source(&renamed));
    let mut legacy = AvailableUpdate {
        manifest: make_test_signed_release(&kp, "99.2", b"MZ", "Old").0,
        source: internal(),
    };
    assert!(valid_for_source(&legacy));
    for source in [UpdateSource::GitHub, local()] {
        legacy.source = source;
        assert!(!valid_for_source(&legacy));
        assert!(!UpdateUiState::default().offer(legacy.clone(), None));
    }
    for notes in [
        "[CELLAN:windows-x86_64-v3] [CELLAN:linux] Update",
        "[CELLAN:linux-x86_64] Update",
        "[CELLAN:windows7-x86_64] Update",
        "[CELLAN:windows-aarch64] Update",
        "[CELLAN:windows-x86_64-v3-broken",
        "Update [CELLAN:linux]",
    ] {
        let bad = make_test_signed_release(&kp, "99.9", b"MZ", notes).0;
        assert!(!update::verify_manifest_sig(&bad), "{notes}");
        let cached = update::app_dir().join("required-update.txt");
        std::fs::write(cached, bad.to_manifest_text()).unwrap();
        assert!(update::required_manifest().is_none());
        for source in [local(), internal(), UpdateSource::GitHub] {
            let a = AvailableUpdate {
                manifest: bad.clone(),
                source,
            };
            assert!(!UpdateUiState::default().offer(a.clone(), None));
            assert!(update::download_and_verify(&a, |_, _| {}).is_err());
        }
    }
}

#[test]
fn channels_select_newest_compatible_source_and_honor_retry_floor() {
    let env = TestEnv::new("update-channel-order");
    let kp = key(&env);
    let lan = offer(&kp, local(), "99.2");
    let public = offer(&kp, UpdateSource::GitHub, "99.2");
    let http = offer(&kp, internal(), "99.2");
    let mut wrong = offer(&kp, UpdateSource::GitHub, "99.5");
    wrong.manifest.notes = "tampered".into();
    assert_eq!(
        select([wrong, public.clone(), lan.clone()], None, None),
        Some(lan.clone())
    );
    assert_eq!(
        select([lan.clone(), http.clone()], None, None),
        Some(http.clone())
    );
    assert_eq!(
        select(
            [http.clone(), lan.clone(), public.clone()],
            Some("99.2"),
            Some(&internal())
        ),
        Some(lan.clone())
    );
    assert_eq!(
        select([lan.clone(), public.clone()], Some("99.2"), Some(&local())),
        Some(public)
    );
    assert_eq!(select([lan.clone(), http], Some("99.3"), None), None);
    let newer = offer(&kp, UpdateSource::GitHub, "99.3");
    assert_eq!(select([newer.clone(), lan], None, None), Some(newer));
    assert_eq!(select([offer(&kp, local(), VERSION)], None, None), None);
}

#[test]
fn volatile_source_failure_recovers_without_unlocking_existing_mandatory_version() {
    let env = TestEnv::new("update-channel-recovery");
    let kp = key(&env);
    let mut ui = UpdateUiState::default();
    let lan = offer(&kp, local(), "99.3");
    assert!(ui.offer(lan.clone(), None));
    assert!(ui.required() && ui.dialog_open && !ui.downloading);
    assert!(!ui.offer(lan.clone(), None));
    assert!(!ui.can_retry_later() && update::required_manifest().is_none());
    let now = Instant::now();
    ui.downloading = true;
    assert!(!ui.offer(offer(&kp, UpdateSource::GitHub, "99.4"), None));
    ui.fail_download("offline".into());
    assert!(ui.can_retry_later());
    ui.retry_unreachable_source_later(now);
    assert!(!ui.required() && !ui.dialog_open && ui.next_check.unwrap() > now);
    assert!(ui.offer(offer(&kp, internal(), "99.2"), None));
    assert!(ui.offer(lan, None));
    ui.fail_download("peer closed".into());
    assert!(!ui.can_retry_later());
    ui.retry_unreachable_source_later(now);
    assert!(ui.required());
    let mut restored = UpdateUiState::default();
    restored.restore_required_update();
    assert!(restored.required());
    assert_eq!(update::required_manifest().unwrap().version, "99.2");
    assert!(!restored.offer(offer(&kp, internal(), "99.1"), None));
    assert!(restored.offer(offer(&kp, internal(), "99.2"), None));
    assert!(restored.offer(offer(&kp, UpdateSource::GitHub, "99.3"), None));
    restored.fail_download("blocked".into());
    assert!(!restored.can_retry_later());
    assert_eq!(
        restored.available.as_ref().unwrap().manifest.version,
        "99.2"
    );
    assert_eq!(
        restored.channels.failed_source(Instant::now()),
        Some(&UpdateSource::GitHub)
    );
    assert!(restored.offer(offer(&kp, internal(), "99.2"), None));

    let mut reverse = UpdateUiState::default();
    assert!(reverse.offer(offer(&kp, local(), "99.4"), None));
    assert!(!reverse.offer(offer(&kp, internal(), "99.3"), None));
    assert_eq!(update::required_manifest().unwrap().version, "99.3");
    reverse.fail_download("closed".into());
    assert!(reverse.required() && !reverse.can_retry_later());
    assert!(reverse.offer(offer(&kp, internal(), "99.3"), None));
}

#[test]
fn silent_public_outage_does_not_change_normal_install_or_retry_schedule() {
    let env = TestEnv::new("update-channel-quiet");
    env.sc("SC_UPDATE_URL", "");
    let now = Instant::now();
    let mut state = Channels::default();
    assert!(state.public_due(false, now));
    assert!(state.public_due(true, now)); // First manual switch may follow an automatic probe.
    assert!(!state.public_due(false, now + Duration::from_secs(1)));
    assert!(!state.public_due(true, now + Duration::from_secs(10)));
    assert!(state.public_due(true, now + MANUAL_INTERVAL));
    assert!(state.public_due(false, now + MANUAL_INTERVAL + PUBLIC_INTERVAL));
    assert!(state.relay.is_none());
    assert!(probe(None, None, true).unwrap().is_none());
    assert!(update::required_manifest().is_none());
    assert!(!update::app_dir().join("update.txt").exists());
}

#[test]
fn switch_source_uses_same_version_share_when_http_package_is_missing() {
    let env = TestEnv::new("update-channel-switch");
    let kp = key(&env);
    let (m, exe) = make_test_signed_release(&kp, "99.1", b"MZexample", NOTE);
    let http = env.path("server");
    let shared = env.path("share");
    for dir in [&http, &shared] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("manifest.txt"), m.to_manifest_text()).unwrap();
    }
    std::fs::write(shared.join("CELLAN.exe"), &exe).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    env.sc("SC_UPDATE_URL", &url);
    env.sc("SC_UPDATE_DIR", shared.to_str().unwrap());
    let running = Arc::new(AtomicBool::new(true));
    let bg = running.clone();
    let worker =
        std::thread::spawn(move || update::serve_updates_on_listener(listener, http, Some(bg)));
    let first = probe(None, None, false);
    let switched = probe(
        Some("99.1"),
        Some(&UpdateSource::Http {
            base_url: url.clone(),
        }),
        true,
    );
    running.store(false, Ordering::Release);
    worker.join().unwrap().unwrap();
    assert_eq!(
        first.unwrap().unwrap().source,
        UpdateSource::Http { base_url: url }
    );
    let picked = switched.unwrap().unwrap();
    assert_eq!(picked.source, UpdateSource::SharedDir { dir: shared });
    assert_eq!(
        std::fs::read(update::download_and_verify(&picked, |_, _| {}).unwrap()).unwrap(),
        exe
    );
}

#[test]
fn publisher_stages_matching_platform_pair_without_modifying_signed_bytes() {
    let _env = TestEnv::new("update-channel-assets");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/test-publish-channels.ps1");
    let run = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-InputFormat",
            "None",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn temporary_download_keeps_room_fallback_before_and_during_transfer() {
    let env = TestEnv::new("temporary-room-source");
    let kp = key(&env);
    let room = offer(
        &kp,
        UpdateSource::CollabPeer {
            peer_site: 8,
            peer_name: "Peer".into(),
        },
        "99.2",
    );
    for during in [false, true] {
        for switch in [false, true] {
            let mut ui = UpdateUiState::default();
            if !during {
                assert!(ui.offer(room.clone(), Some(7)));
            }
            let lan = offer(&kp, local(), "99.3");
            assert!(ui.offer(lan.clone(), None));
            ui.downloading = true;
            ui.download_attempt = Some(update::DownloadAttempt::new());
            if during {
                assert!(!ui.offer(room.clone(), Some(7)));
                assert_eq!(ui.available, Some(lan));
                assert!(ui.downloading && ui.can_cancel_download());
            }
            if switch {
                assert_eq!(ui.cancel_download(true), (None, true));
            } else {
                ui.fail_download("peer offline".into());
            }
            assert_eq!(ui.peer_doc_uid, Some(7));
            assert_eq!(ui.available.as_ref(), Some(&room));
            assert!(!ui.can_retry_later());
            assert_eq!(update::required_manifest().unwrap(), room.manifest);
            let mut restart = UpdateUiState::default();
            restart.restore_required_update();
            assert_eq!(restart.peer_doc_uid, None);
            assert_eq!(
                restart.available.unwrap().source,
                UpdateSource::PendingSource
            );
        }
    }
}

#[test]
fn manual_check_after_temporary_failure_uses_only_the_durable_floor() {
    let env = TestEnv::new("temporary-recheck");
    let kp = key(&env);
    let mut ui = UpdateUiState::default();
    assert!(ui.offer(offer(&kp, local(), "99.3"), None));
    ui.fail_download("offline".into());
    assert_eq!(
        ui.probe_preferences(true, Instant::now()),
        (None, Some(local()))
    );
    assert!(ui.offer(offer(&kp, internal(), "99.2"), None));
    assert!(!ui.can_retry_later());
    assert!(ui.offer(offer(&kp, UpdateSource::GitHub, "99.3"), None));
    ui.fail_download("offline".into());
    assert_eq!(
        ui.probe_preferences(false, Instant::now()),
        (Some("99.2".into()), Some(UpdateSource::GitHub))
    );
    assert_eq!(
        ui.probe_preferences(true, Instant::now()),
        (Some("99.2".into()), None)
    );
    assert!(!ui.offer(offer(&kp, local(), "99.1"), None));
}
