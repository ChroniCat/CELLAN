#![cfg(test)]

use super::*;
use crate::{document_tests::book, test_env::TestEnv};
use sheetcore::{
    Value,
    backup::vault::{doc_id_for_path, normalize_doc_path},
    xlsx,
};

fn pair(env: &TestEnv) -> [PathBuf; 2] {
    let paths = [env.path("Caf\u{00e9}.xlsx"), env.path("Cafe\u{0301}.xlsx")];
    for (p, v) in paths.iter().zip([101., 202.]) {
        xlsx::save_atomic(p, &book(v)).unwrap();
    }
    assert_ne!(
        paths[0].canonicalize().unwrap(),
        paths[1].canonicalize().unwrap()
    );
    paths
}

fn capture(v: &Vault, path: &Path, key: DocKey, n: f64) -> SnapshotMeta {
    v.capture_workbook(
        &book(n),
        CaptureWorkbookRequest {
            doc_key: key,
            title: path.file_name().unwrap().to_string_lossy().into_owned(),
            original_path: Some(path.to_owned()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::Manual,
            note: String::new(),
        },
    )
    .unwrap()
    .meta()
    .clone()
}

fn read_version(v: &Vault, doc: &str, snap: &str) -> Value {
    let item = v.materialize_to_temp(doc, snap).unwrap();
    xlsx::load(item.path())
        .unwrap()
        .sheet(0)
        .value(0, 0)
        .clone()
}

#[test]
fn separate_snapshot_owners_survive_a_reopen_and_only_one_rename() {
    let env = TestEnv::new("1617-vault");
    let [a, b] = pair(&env);
    let root = env.path("vault");
    // Old normalized identifiers remain available for finding old catalog entries.
    let legacy = doc_id_for_path(&a);
    assert_eq!(legacy, doc_id_for_path(&b));
    let (ka, ida) = super::super::doc_key_and_id(1, Some(&a));
    let (kb, idb) = super::super::doc_key_and_id(2, Some(&b));
    assert_eq!(ida, legacy);
    assert_ne!(ida, idb);
    let v = Vault::open(root.clone()).unwrap();
    let ma = capture(&v, &a, ka, 111.);
    let mb = capture(&v, &b, kb, 222.);
    assert_eq!(ma.doc_id, ida);
    assert_eq!(mb.doc_id, idb);
    drop(v);
    let v = Vault::open(root).unwrap();
    for (id, n) in [(&ida, 111.), (&idb, 222.)] {
        let items = v.list_snapshots(id).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(read_version(&v, id, &items[0].snap_id), Value::Number(n));
    }
    let c = env.path("Other-e\u{0301}.xlsx");
    fs::rename(&b, &c).unwrap();
    let idc = v.rekey_path(&b, &c, "Other").unwrap().unwrap();
    assert_eq!(idc, super::super::doc_key_and_id(2, Some(&c)).1);
    assert!(v.list_snapshots(&idb).unwrap().is_empty());
    let moved = v.list_snapshots(&idc).unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].original_path.as_deref(), c.to_str());
    assert_eq!(
        read_version(&v, &idc, &moved[0].snap_id),
        Value::Number(222.)
    );
    assert_eq!(read_version(&v, &ida, &ma.snap_id), Value::Number(111.));
}

#[test]
fn unicode_timeline_preserves_each_workbook_and_its_own_due_clock() {
    let env = TestEnv::new("1617-clv");
    let [a, b] = pair(&env);
    let root = env.path("versions");
    timeline::capture(&root, &a).unwrap();
    assert!(!timeline::autosave_due(&root, &a).unwrap());
    assert!(timeline::autosave_due(&root, &b).unwrap());
    assert!(timeline::list(&root, &b).unwrap().is_empty());
    timeline::capture(&root, &b).unwrap();
    for (i, p) in [&a, &b].into_iter().enumerate() {
        let versions = timeline::list(&root, p).unwrap();
        assert_eq!(versions.len(), 1);
        let copy = env.path(&format!("copy-{i}.xlsx"));
        versions[0].export_new(&copy).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), fs::read(p).unwrap());
    }
}

fn restore_request(path: &Path, doc: &str, snap: &str) -> BackupWorkerCmd {
    BackupWorkerCmd::RestoreToCurrentDoc {
        version: RestoreVersion {
            doc_uid: 1,
            wb_epoch: 1,
            doc_gen: 0,
        },
        draft_id: 1,
        save_target: Some(Box::new(xlsx::SaveTarget::capture(path).unwrap())),
        current_title: "fixture".into(),
        current_book: Box::new(xlsx::load(path).unwrap()),
        target_doc_id: doc.to_owned(),
        target_snap_id: snap.to_owned(),
        password: None,
    }
}

#[test]
fn restore_rechecks_the_unicode_owner_before_presave_and_still_accepts_its_own_snapshot() {
    let env = TestEnv::new("1617-restore");
    let [a, b] = pair(&env);
    let root = env.path("vault");
    let v = Vault::open(root.clone()).unwrap();
    let older = capture(&v, &b, super::super::doc_key_and_id(1, Some(&b)).0, 444.);
    let left = fs::read(&a).unwrap();
    let right = fs::read(&b).unwrap();
    let mut approvals = vec![];
    for p in [&a, &b] {
        let cmd = restore_request(p, &older.doc_id, &older.snap_id);
        let result = handle_cmd(
            &root,
            cmd,
            &mut Some(v.clone()),
            &mut AutoRetentionTracker::new_at(Instant::now()),
            &mut None,
            |_, dest| {
                approvals.push(dest);
                p == &b
            },
        );
        assert_eq!(fs::read(&a).unwrap(), left);
        if p == &a {
            assert!(approvals.is_empty());
            assert!(matches!(
                result,
                BackupWorkerResult::RestoreToCurrentReady { result: Err(_), .. }
            ));
            assert_eq!(fs::read(&b).unwrap(), right);
            assert_eq!(v.list_snapshots(&older.doc_id).unwrap().len(), 1);
        } else {
            assert_eq!(approvals, [b.clone()]);
            assert!(matches!(
                result,
                BackupWorkerResult::RestoreToCurrentReady {
                    result: Ok(RestorePayload::ReloadOnDisk { .. }),
                    ..
                }
            ));
            assert_eq!(
                xlsx::load(&b).unwrap().sheet(0).value(0, 0),
                Value::Number(444.)
            );
            let protection = v
                .list_snapshots(&older.doc_id)
                .unwrap()
                .into_iter()
                .find(|m| m.trigger == BackupTrigger::PreRestore)
                .unwrap();
            assert_eq!(protection.original_path.as_deref(), b.to_str());
            assert_eq!(
                read_version(&v, &older.doc_id, &protection.snap_id),
                Value::Number(202.)
            );
        }
    }
}

// Simulate old files produced by an earlier version, including a rekey that
// already erased the distinction between the original spellings.
#[test]
fn legacy_unicode_snapshots_allow_copy_but_never_overwrite_or_follow_the_wrong_rename() {
    let env = TestEnv::new("1617-old");
    let [a, b] = pair(&env);
    let bytes = fs::read(&a).unwrap();
    let root = env.path("vault");
    let v = Vault::open(root.clone()).unwrap();
    let id = doc_id_for_path(&a);
    let original = DocKey::Path(normalize_doc_path(&b));
    let mut prior = vec![];
    for (path, n) in [(&b, 777.), (&a, 888.)] {
        let meta = capture(&v, path, original.clone(), n);
        assert_eq!(meta.doc_id, id);
        let folder = root.join("snapshots").join(&id);
        let file = folder.join(format!("{}.snap", meta.snap_id));
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        data["meta"]
            .as_object_mut()
            .unwrap()
            .remove("path_spelling_recorded");
        let raw = serde_json::to_vec(&data).unwrap();
        fs::write(&file, &raw).unwrap();
        let index = folder.join(".meta-index.json");
        if index.exists() {
            fs::remove_file(index).unwrap();
        }
        prior.push((meta.snap_id, n, file, raw));
    }
    drop(v);
    let v = Vault::open(root.clone()).unwrap();
    // The pre-split normalized catalog may still carry an NFD display path.
    timeline::capture(&crate::version_history::storage_root().unwrap(), &a).unwrap();
    let (rows, clv) = load_doc_snaps_with_legacy(&v, &id, Some(&b));
    assert_eq!(rows.iter().filter(|row| row.is_legacy_clv).count(), 1);
    assert_eq!(clv.len(), 1);
    let out = env.path("old-export.xlsx");
    clv[0].2.export_new(&out).unwrap();
    assert_eq!(fs::read(out).unwrap(), bytes);
    for (snap, n, _, _) in &prior {
        assert_eq!(read_version(&v, &id, snap), Value::Number(*n));
        let cmd = restore_request(&a, &id, snap);
        let mut asked = false;
        let result = handle_cmd(
            &root,
            cmd,
            &mut Some(v.clone()),
            &mut AutoRetentionTracker::new_at(Instant::now()),
            &mut None,
            |_, _| {
                asked = true;
                false
            },
        );
        assert!(matches!(
            result,
            BackupWorkerResult::RestoreToCurrentReady { result: Err(_), .. }
        ));
        assert!(
            !asked,
            "a legacy homograph must not request overwrite permission"
        );
        assert_eq!(fs::read(&a).unwrap(), bytes);
        assert_eq!(
            v.list_snapshots(&id).unwrap().len(),
            2,
            "no pre-restore side effect"
        );
    }
    let fresh = capture(&v, &a, super::super::doc_key_and_id(1, Some(&a)).0, 333.);
    let c = env.path("renamed.xlsx");
    fs::rename(&a, &c).unwrap();
    let new_id = v.rekey_path(&a, &c, "renamed").unwrap().unwrap();
    let moved = v.list_snapshots(&new_id).unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].snap_id, fresh.snap_id);
    assert_eq!(
        read_version(&v, &new_id, &fresh.snap_id),
        Value::Number(333.)
    );
    for (snap, n, file, raw) in prior {
        assert_eq!(fs::read(file).unwrap(), raw);
        assert_eq!(read_version(&v, &id, &snap), Value::Number(n));
    }
}
