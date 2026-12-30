#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;

#[test]
fn stable_keys_survive_duplicate_names_and_preserve_unknown_future_ids() {
    let env = TestEnv::new("preset-store-keys");
    let folder = env.root();
    let path = folder.join(PREFS);
    let original = br#"{"hidden":["future-id","blank","1","Monthly Budget"]}"#;
    std::fs::write(&path, original).unwrap();
    let keys: BTreeSet<_> = templates::ALL.iter().filter_map(|t| t.preset_id).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "monthly-budget",
            "expense-claim",
            "sales-summary",
            "project-schedule",
            "attendance-sheet",
            "inventory-ledger"
        ])
    );
    assert_eq!(templates::ALL[0].preset_id, None);
    let loaded = read(folder).unwrap();
    assert!(!loaded.can_restore());
    assert!(templates::ALL.iter().all(|t| loaded.allows(t)));
    for bad in [
        "",
        "blank",
        "1",
        "Monthly Budget",
        "月度收支预算表",
        "../月报.xlsx",
        "future-id",
    ] {
        assert!(!loaded.permits(PresetCommand::Remove(bad)));
        assert!(update(folder, PresetCommand::Remove(bad)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    for key in keys {
        let remove = PresetCommand::Remove(key);
        assert!(loaded.permits(remove));
        let view = update(folder, remove).unwrap();
        assert!(!view.permits(remove));
        assert!(view.permits(PresetCommand::Restore));
        let disk = read(folder).unwrap();
        for t in &templates::ALL {
            assert_eq!(disk.allows(t), t.preset_id != Some(key));
        }
        update(folder, PresetCommand::Restore).unwrap();
        assert!(
            templates::ALL
                .iter()
                .all(|tpl| read(folder).unwrap().allows(tpl))
        );
        assert_eq!(
            Settings::load(folder).unwrap().hidden,
            BTreeSet::from(["future-id", "blank", "1", "Monthly Budget"].map(str::to_owned))
        );
    }
}

#[test]
fn bad_or_locked_preferences_keep_previous_bytes_and_never_publish_a_partial_set() {
    let env = TestEnv::new("preset-store-refusals");
    let folder = env.root();
    let path = folder.join(PREFS);
    let command = PresetCommand::Remove("monthly-budget");
    for data in [
        b"{bad".to_vec(),
        br#"{"unknown":true,"hidden":[]}"#.to_vec(),
        vec![b' '; MAX_BYTES as usize + 1],
    ] {
        std::fs::write(&path, &data).unwrap();
        assert!(read(folder).is_err());
        assert!(update(folder, command).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
    std::fs::write(&path, br#"{"hidden":["expense-claim"]}"#).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let competing = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(folder.join(".presets.lock"))
        .unwrap();
    competing.try_lock().unwrap();
    assert!(update(folder, command).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    drop(competing);

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 允许读取，拒绝替换。写出暂存文件后发布失败也必须保持原配置。
        let in_use = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let files = || {
            std::fs::read_dir(folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<BTreeSet<_>>()
        };
        let before = files();
        assert!(read(folder).is_ok());
        assert!(update(folder, command).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(files(), before);
        drop(in_use);
    }
    let merged = update(folder, command).unwrap();
    assert!(!merged.allows(&templates::ALL[3]));
    assert!(!merged.allows(&templates::ALL[4]));
    assert!(merged.allows(&templates::ALL[0]));
}
