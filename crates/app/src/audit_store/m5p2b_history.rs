#![cfg(test)]
#![cfg(windows)]
use super::*;

#[test]
fn m5p2b_827_author_badge_ui_does_not_block_on_an_external_store_lock() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let env = crate::test_env::TestEnv::new("audit-badge-nonblocking");
    let dir = env.profile().join("CELLAN");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(TRUST_FILE);
    assert_eq!(audit_path(TRUST_FILE), path);
    std::fs::write(&path, b"{}").unwrap();
    let held = cross_process_lock::FileLock::acquire(&dir.join(STORE_LOCK_FILE), 0).unwrap();
    let author = AuditAuthor {
        display_name: "Synthetic".into(),
        os_user: "test".into(),
        machine: "test".into(),
        pubkey_hex: "ab".repeat(64),
    };
    assert_eq!(
        poll_author_badge(&author, Some(&author.pubkey_hex)),
        Some(AuthorTrustBadge::SelfDevice)
    );
    let (tx, rx) = mpsc::channel();
    let copy = author.clone();
    let ui = std::thread::spawn(move || {
        let result = poll_author_badge(&copy, None);
        let _ = tx.send(result);
    });
    let cold = rx.recv_timeout(Duration::from_secs(1));
    drop(held);
    ui.join().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while poll_author_badge(&author, None).is_none() {
        assert!(
            Instant::now() < end,
            "load should settle after the external lock releases"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        cold.ok(),
        Some(None),
        "unavailable trust data must appear as loading"
    );
    assert_eq!(
        poll_author_badge(&author, None),
        Some(AuthorTrustBadge::FirstSeen)
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"{}");

    // Simulate an external session changing the file. Move the synthetic cache
    // stamp back rather than sleeping through the refresh interval.
    let json = serde_json::json!({
        "by_identity":{"name:synthetic":[{"pubkey_hex":author.pubkey_hex.clone()}]}
    });
    let external = serde_json::to_vec(&json).unwrap();
    std::fs::write(&path, &external).unwrap();
    {
        let mut cache = TRUST_STORE_CACHE.get().unwrap().lock().unwrap();
        let entry = cache.as_mut().unwrap();
        assert_eq!(entry.path, path);
        entry.checked_at = Instant::now() - Duration::from_secs(2);
    }
    let end = Instant::now() + Duration::from_secs(5);
    while poll_author_badge(&author, None) != Some(AuthorTrustBadge::KnownTrusted) {
        assert!(
            Instant::now() < end,
            "external store update should become visible"
        );
        std::thread::yield_now();
    }
    let changed = AuditAuthor {
        pubkey_hex: "cd".repeat(64),
        ..author
    };
    assert_eq!(
        poll_author_badge(&changed, None),
        Some(AuthorTrustBadge::KeyChanged)
    );
    assert_eq!(std::fs::read(&path).unwrap(), external);
}
