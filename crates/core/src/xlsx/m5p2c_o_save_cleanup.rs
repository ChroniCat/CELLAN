#![cfg(test)]

use super::*;
#[test]
fn unowned_ancient_files_and_directories_are_never_save_debris() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 3600);
    let pid = std::process::id();
    let mut keep = Vec::new();
    for rest in [
        "archive".to_owned(),
        format!("{pid}-1-copy"),
        format!("{pid}-123"),
        format!("h{}-{pid}-80-11111111", local_host_tag()),
        "h12345678".into(),
        format!("h{}-{pid}-3-unverified", local_host_tag()),
        "hforged-9-1-12345678".into(),
    ] {
        let file = dir.join(format!(".~book.xlsx.saving-{rest}"));
        std::fs::write(&file, b"retain").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        keep.push(file);
    }
    let folder = dir.join(".~cellan-stage-unidentified");
    std::fs::create_dir(&folder).unwrap();
    let marker = folder.join("user-file");
    std::fs::write(&marker, b"retain").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_modified(old)
        .unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::File::options()
            .access_mode(0x100)
            .custom_flags(0x02000000)
            .open(&folder)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    keep.push(marker);
    sweep_stale_saving_files(dir, "book.xlsx", None);
    assert!(
        keep.iter()
            .all(|p| std::fs::read(p).ok().as_deref() == Some(&b"retain"[..])),
        "{keep:?}"
    );
}
