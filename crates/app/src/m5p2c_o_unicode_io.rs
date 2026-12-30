#![cfg(test)]

use crate::{
    document_tests::{app, book},
    single_instance::PATH_LOOKUPS,
    test_env::TestEnv,
};
use sheetcore::{Value, xlsx};
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn pair(env: &TestEnv) -> [std::path::PathBuf; 2] {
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

fn check_value(path: &Path, v: f64) {
    assert_eq!(
        xlsx::load(path).unwrap().sheet(0).value(0, 0),
        Value::Number(v)
    );
}

#[test]
fn actual_files_take_precedence_over_unicode_fallback_in_save_targets() {
    let env = TestEnv::new("1617-save-id");
    let [nfc, nfd] = pair(&env);
    check_value(&nfc, 101.);
    check_value(&nfd, 202.);
    let nested = env.path("nested");
    std::fs::create_dir(&nested).unwrap();
    for (p, q) in [(&nfc, &nfd), (&nfd, &nfc)] {
        assert!(xlsx::same_file(
            p,
            &nested.join("..").join(p.file_name().unwrap())
        ));
        assert!(!xlsx::same_file(p, q));
    }
    // Keep the documented missing-file fallback when no file identity was obtained.
    assert!(xlsx::same_file(
        &env.path("none-\u{00e9}.xlsx"),
        &env.path("none-e\u{0301}.xlsx")
    ));
}

#[test]
fn open_any_then_save_either_actual_unicode_file_preserves_the_other_tab_and_disk() {
    let env = TestEnv::new("1617-open-both");
    env.sc("SC_AUTO_SHARE", "0");
    let paths = pair(&env);
    let mut a = app();
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.app.prefs.name_onboarded = true;
    let mut uids = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        PATH_LOOKUPS.with(|n| n.set(0));
        crate::doc_io::open::open_any(&mut *a, p.clone());
        assert_eq!(
            PATH_LOOKUPS.with(|n| n.get()),
            0,
            "no foreground canonicalization on dispatch"
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while a.tasks.busy || a.tasks.open_rx.is_some() {
            assert!(Instant::now() < deadline, "{}", a.status);
            a.poll_open();
            thread::sleep(Duration::from_millis(5));
        }
        a.poll_open();
        assert_eq!(a.wb.path.as_ref(), Some(p), "{}", a.status);
        assert_eq!(a.workspace.tabs.len(), i + 1);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number([101., 202.][i]));
        uids.push(a.doc_uid);
    }
    assert_ne!(uids[0], uids[1]);
    for (i, v) in [(1usize, 404.), (0, 303.)] {
        let p = &paths[i];
        let other = &paths[1 - i];
        let protected = std::fs::read(other).unwrap();
        crate::doc_io::open::open_any(&mut *a, p.clone());
        assert_eq!(a.doc_uid, uids[i]);
        assert_eq!(a.workspace.tabs.len(), 2);
        assert_eq!(a.wb.path.as_ref(), Some(p));
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.begin_edit(Some(format!("{v}")));
        assert!(a.commit_edit(None));
        assert!(a.wb.dirty);
        PATH_LOOKUPS.with(|n| n.set(0));
        a.save(false);
        assert_eq!(
            PATH_LOOKUPS.with(|n| n.get()),
            0,
            "save validation belongs to the worker"
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while a.has_pending_save() {
            assert!(Instant::now() < deadline, "{}", a.status);
            a.poll_save();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!a.wb.dirty, "{}", a.status);
        assert_eq!(a.wb.path.as_ref(), Some(p));
        check_value(p, v);
        env.retain_xlsx(["o1617-nfc", "o1617-nfd"][i], p);
        assert_eq!(std::fs::read(other).unwrap(), protected);
    }
    for (i, p) in paths.iter().enumerate() {
        crate::doc_io::open::open_any(&mut *a, p.clone());
        assert_eq!(a.doc_uid, uids[i]);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number([303., 404.][i]));
    }
}
