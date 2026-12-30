#![cfg(test)]

use super::*;
#[test]
fn startup_cleanup_retains_hand_named_files_and_live_installers() {
    let env = crate::test_env::TestEnv::new("startup-cleanup");
    let exe = env.path("CELLAN.exe");
    let pid = std::process::id();
    let copies = vec![
        "CELLAN.exe.known-good.old".to_owned(),
        ".CELLAN.exe.notes.new".into(),
        ".CELLAN.exe.jan.prev.old".into(),
        "CELLAN.exe.old".into(),
        "CELLAN.exe.prev".into(),
        "CELLAN.exe.2025.old".into(),
        "CELLAN.exe.123.backup.old".into(),
        format!(".CELLAN.exe.{pid}.new"),
        format!("CELLAN.exe.{pid}.old"),
    ];
    for name in &copies {
        std::fs::write(env.path(name), b"user").unwrap();
    }
    cleanup_old_exe_for_target(&exe, pid);
    for name in &copies {
        assert!(env.path(name).is_file(), "{name}");
    }
    assert!(!has_any_old_exe(&exe));
    std::fs::write(&exe, b"previous").unwrap();
    let staged = env.path("new-program.exe");
    std::fs::write(&staged, b"new").unwrap();
    install_to_target(&staged, &exe).unwrap();
    assert_eq!(std::fs::read(&exe).unwrap(), b"new");
    let backup = std::fs::read_dir(exe.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| std::fs::read(p).ok().as_deref() == Some(b"previous".as_slice()))
        .unwrap();
    std::fs::write(&backup, b"replaced after installation").unwrap();
    cleanup_old_exe_for_target(&exe, pid);
    assert_eq!(
        std::fs::read(backup).unwrap(),
        b"replaced after installation"
    );
    for name in &copies {
        assert_eq!(std::fs::read(env.path(name)).unwrap(), b"user");
    }
}
