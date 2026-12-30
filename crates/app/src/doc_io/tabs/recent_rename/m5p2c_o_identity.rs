#![cfg(test)]

use super::*;
use crate::{
    document_tests::{app, book},
    single_instance::PATH_LOOKUPS,
    test_env::TestEnv,
};
use sheetcore::{Value, xlsx};

#[test]
fn m5p2c_1617_recent_rename_moves_only_the_requested_unicode_file() {
    let env = TestEnv::new("1617-recent-pair");
    let active = env.path("Caf\u{00e9}.xlsx");
    let closed = env.path("Cafe\u{0301}.xlsx");
    let renamed = env.path("renamed.xlsx");
    xlsx::save_atomic(&active, &book(101.)).unwrap();
    xlsx::save_atomic(&closed, &book(202.)).unwrap();
    let unchanged = std::fs::read(&active).unwrap();
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.wb = xlsx::load(&active).unwrap();
    a.wb.path = Some(active.clone());
    recent::touch(&closed);
    PATH_LOOKUPS.with(|n| n.set(0));
    assert_eq!(owner(&*a, &active), Some(a.doc_uid));
    let form = Form {
        path: closed.clone(),
        draft: "renamed".to_owned(),
        owner: owner(&*a, &closed),
        ..Default::default()
    };
    assert_eq!(PATH_LOOKUPS.with(|n| n.get()), 0);
    assert_eq!(form.owner, None, "the selected file has no tab");
    let _ = form.original.set(Ok(identity(&closed).unwrap()));
    let protected = protected_paths(&*a, form.owner);
    assert!(protected.contains(&active));
    let checked = check(&closed, renamed.clone(), protected, true).unwrap();
    assert_eq!(
        form.commit(&mut *a, &checked).unwrap(),
        Some((closed.clone(), renamed.clone()))
    );
    assert!(!closed.exists());
    assert_eq!(a.wb.path.as_ref(), Some(&active));
    assert_eq!(std::fs::read(&active).unwrap(), unchanged);
    assert_eq!(
        xlsx::load(&renamed).unwrap().sheet(0).value(0, 0),
        Value::Number(202.)
    );
}

#[test]
fn m5p2c_1617_recent_rename_rejects_replaced_list_entry_before_commit() {
    let env = TestEnv::new("1617-recent-stale");
    let other = env.path("Caf\u{00e9}.xlsx");
    let closed = env.path("Cafe\u{0301}.xlsx");
    let renamed = env.path("renamed.xlsx");
    xlsx::save_atomic(&other, &book(101.)).unwrap();
    xlsx::save_atomic(&closed, &book(202.)).unwrap();
    let mut a = app();
    recent::touch(&closed);
    let form = Form {
        path: closed.clone(),
        draft: "renamed".to_owned(),
        owner: owner(&*a, &closed),
        ..Default::default()
    };
    let _ = form.original.set(Ok(identity(&closed).unwrap()));
    let checked = check(
        &closed,
        renamed.clone(),
        protected_paths(&*a, form.owner),
        true,
    )
    .unwrap();
    recent::forget(&closed);
    recent::touch(&other);
    assert!(recent::load().contains(&other));
    assert!(!recent::load().contains(&closed));
    assert_eq!(form.commit(&mut *a, &checked), Err(changed()));
    assert!(!renamed.exists());
    assert_eq!(
        xlsx::load(&closed).unwrap().sheet(0).value(0, 0),
        Value::Number(202.)
    );
    assert_eq!(
        xlsx::load(&other).unwrap().sheet(0).value(0, 0),
        Value::Number(101.)
    );
}

#[test]
fn m5p2c_1617_tab_rename_leaves_the_other_real_file_pinned_and_in_place() {
    use crate::open_positions;
    for composed_first in [true, false] {
        let env = TestEnv::new("1617-tab-pair");
        env.sc("SC_AUTO_SHARE", "0");
        let nfc = env.path("Caf\u{00e9}.xlsx");
        let nfd = env.path("Cafe\u{0301}.xlsx");
        let (active, other) = if composed_first {
            (nfc, nfd)
        } else {
            (nfd, nfc)
        };
        let new = env.path("renamed.xlsx");
        let mut a = app();
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        for (p, v, sel) in [(&active, 101., (12, 1)), (&other, 202., (34, 2))] {
            xlsx::save_atomic(p, &book(v)).unwrap();
            let mut wb = xlsx::load(p).unwrap();
            wb.path = Some(p.clone());
            let position = open_positions::capture_from_doc(
                &wb,
                0,
                sel,
                egui::Vec2::ZERO,
                &Default::default(),
                false,
            )
            .unwrap();
            open_positions::save_position(position);
        }
        a.wb = xlsx::load(&active).unwrap();
        a.wb.path = Some(active.clone());
        recent::touch(&other);
        assert!(recent::toggle_pin(&other));
        let uid = a.doc_uid;
        assert!(
            super::super::rename_tab_by_uid(&mut *a, uid, "renamed").is_ok(),
            "{}",
            a.status
        );
        assert_eq!(a.wb.path.as_ref(), Some(&new));
        assert!(!active.exists());
        assert_eq!(
            xlsx::load(&new).unwrap().sheet(0).value(0, 0),
            Value::Number(101.)
        );
        assert_eq!(
            xlsx::load(&other).unwrap().sheet(0).value(0, 0),
            Value::Number(202.)
        );
        let list = recent::load();
        assert!(
            list.contains(&other),
            "the other file is still pinned: {list:?}"
        );
        assert!(list.contains(&new));
        assert!(recent::is_pinned(&other));
        assert!(!recent::is_pinned(&new));
        assert!(open_positions::lookup(&active).is_none());
        assert_eq!(open_positions::lookup(&new).unwrap().sel, (12, 1));
        assert_eq!(open_positions::lookup(&other).unwrap().sel, (34, 2));
    }
}
