#![cfg(test)]
use super::*;

#[cfg(windows)]
#[test]
fn m5p2c_828_readable_store_write_failure_warns_once_and_recovers() {
    let env = crate::test_env::TestEnv::new("m5p2c_store_write_failure");
    let dir = env.profile().join("CELLAN");
    std::fs::create_dir_all(&dir).unwrap();
    for name in [WATERMARKS_FILE, TRUST_FILE] {
        let p = dir.join(name);
        assert_eq!(p, audit_path(name));
        let _ = take_store_problem_notice();
        std::fs::write(&p, b"{}").unwrap();
        let old = std::fs::metadata(&p).unwrap().permissions();
        let mut ro = old.clone();
        ro.set_readonly(true);
        std::fs::set_permissions(&p, ro).unwrap();
        let save = || {
            let _guard = AuditStoreLockGuard::lock_for_file(&p);
            if name == WATERMARKS_FILE {
                let mut wm = WatermarkStore::load_at(&p);
                assert!(!wm.unwritable);
                wm.save();
                WATERMARK_STORE_CACHE.lock().unwrap().is_some()
            } else {
                let mut trust = TrustStore::load();
                assert!(!trust.unwritable);
                trust.save();
                TRUST_STORE_CACHE.get().unwrap().lock().unwrap().is_some()
            }
        };
        let cached = [save(), save()];
        std::fs::set_permissions(&p, old).unwrap();
        assert_eq!(cached, [false, false]);
        assert_eq!(std::fs::read(&p).unwrap(), b"{}");
        let warning = take_store_problem_notice().expect("failed audit write not reported");
        assert_eq!(warning.matches("未能更新").count(), 1);
        assert!(take_store_problem_notice().is_none());
        assert!(save());
        assert_ne!(std::fs::read(&p).unwrap(), b"{}");
        assert!(take_store_problem_notice().is_none());
    }
}
