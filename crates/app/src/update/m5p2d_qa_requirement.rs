#![cfg(test)]

use super::*;

#[test]
fn an_older_http_offer_does_not_mask_the_required_directory_version() {
    let env = crate::test_env::TestEnv::new("update-floor");
    let kp = cng::TestKeyPair::generate();
    env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
    let make = |dir: &str, version: &str| {
        let d = env.path(dir);
        std::fs::create_dir_all(&d).unwrap();
        let (manifest, bytes) = make_test_signed_release(&kp, version, b"local probe", "Test");
        std::fs::write(d.join("manifest.txt"), manifest.to_manifest_text()).unwrap();
        std::fs::write(d.join("CELLAN.exe"), bytes).unwrap();
        (d, manifest)
    };
    let (http, _) = make("older", "99.1");
    let (shared, min) = make("current", "99.2");
    env.sc("SC_UPDATE_DIR", shared.to_str().unwrap());
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    env.sc("SC_UPDATE_URL", &format!("http://127.0.0.1:{port}"));
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let bg = running.clone();
    let worker = std::thread::spawn(move || serve_updates_on_listener(listener, http, Some(bg)));
    let first = probe_all_sources();
    let in_memory = probe_sources_at_least(Some("99.2"));
    let none = probe_sources_at_least(Some("99.3"));
    remember_required_manifest(&min);
    let selected = probe_all_sources();
    running.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = worker.join().unwrap();
    assert_eq!(first.unwrap().unwrap().manifest.version, "99.1");
    assert_eq!(in_memory.unwrap().unwrap().manifest.version, "99.2");
    assert!(none.unwrap().is_none());
    assert_eq!(required_manifest().unwrap().version, "99.2");
    assert_eq!(selected.unwrap().unwrap().manifest.version, "99.2");
}

#[test]
fn published_http_base_is_understood_by_the_client_without_network_io() {
    let _env = crate::test_env::TestEnv::new("update-protocol");
    let base = parse_http_base("http://example.invalid:48768/updates/").unwrap();
    assert_eq!(base.connect_host, "example.invalid");
    assert_eq!(base.port, 48768);
    assert_eq!(base.prefix, "/updates");
    assert!(parse_http_base("https://example.invalid").is_err());
    assert!(parse_http_base("http://example.invalid:0").is_err());
    let source = include_str!("../../../../scripts/publish.ps1");
    let guard = source
        .find("Assert-CellanUpdateUrl $UpdateUrl")
        .expect("check the client scheme");
    assert!(guard < source.find("$keyDir =").unwrap());
}
