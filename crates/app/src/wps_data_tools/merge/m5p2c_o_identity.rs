#![cfg(test)]

use super::*;
use crate::{
    document_tests::{app, book},
    single_instance::PATH_LOOKUPS,
    test_env::TestEnv,
};
use sheetcore::{Value, xlsx};

#[test]
fn m5p2c_1617_lookup_disambiguates_disk_and_unsaved_unicode_sources() {
    let env = TestEnv::new("1617-lookup-pair");
    let active = env.path("Caf\u{00e9}.xlsx");
    let other = env.path("Cafe\u{0301}.xlsx");
    xlsx::save_atomic(&active, &book(101.)).unwrap();
    xlsx::save_atomic(&other, &book(202.)).unwrap();
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.wb = book(33.);
    crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
        &mut *a,
        book(303.),
    );
    a.wb.path = Some(active.clone());
    a.wb.dirty = true;
    assert!(a.other_source(active.clone()).is_err());
    let current = a.other_source(other.clone());
    a.switch_tab(0);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(33.));
    PATH_LOOKUPS.with(|n| n.set(0));
    let chosen = a.other_source(other.clone()).unwrap();
    let parked = a.other_source(active.clone()).unwrap();
    assert_eq!(PATH_LOOKUPS.with(|n| n.get()), 0);
    let load =
        |source| load_other_source(source, &SplitControl::default(), &a.data_tool_asker()).unwrap();
    let incoming = load(chosen);
    assert_eq!(incoming.path, other);
    assert_eq!(incoming.book.sheet(0).value(0, 0), Value::Number(202.));
    assert!(!incoming.from_open_tab);
    let unsaved = load(parked);
    assert!(unsaved.from_open_tab);
    assert_eq!(unsaved.book.sheet(0).value(0, 0), Value::Number(303.));
    assert!(matches!(current,Ok(OtherSource::Disk(p)) if p == other));
    assert_eq!(
        xlsx::load(&active).unwrap().sheet(0).value(0, 0),
        Value::Number(101.)
    );
}

#[test]
fn m5p2c_1617_merge_and_reload_preserve_two_unicode_files_and_generations() {
    let env = TestEnv::new("1617-merge-pair");
    let active = env.path("Caf\u{00e9}.xlsx");
    let other = env.path("Cafe\u{0301}.xlsx");
    xlsx::save_atomic(&active, &book(101.)).unwrap();
    xlsx::save_atomic(&other, &book(202.)).unwrap();
    let a = app();
    let load = |path: &Path| {
        load_other_source(
            OtherSource::Disk(path.to_owned()),
            &SplitControl::default(),
            &a.data_tool_asker(),
        )
        .unwrap()
    };
    let mut p = MergePanel::new("current".into(), None, &[]);
    p.install_loaded_file(load(&active));
    let first = p.reload_generation(&active).unwrap();
    p.install_loaded_file(load(&other));
    assert_eq!(p.external_files.len(), 2);
    assert_eq!(p.reload_generation(&active), Some(first));
    let second = p.reload_generation(&other).unwrap();
    assert_ne!(second, first);
    xlsx::save_atomic(&other, &book(404.)).unwrap();
    p.install_loaded_file(load(&other));
    assert_eq!(p.external_files.len(), 2);
    assert_eq!(p.reload_generation(&active), Some(first));
    assert_ne!(p.reload_generation(&other).unwrap(), second);
    for (entry, (path, value)) in p
        .external_files
        .iter()
        .zip([(&active, 101.), (&other, 404.)])
    {
        assert_eq!(&entry.path, path);
        assert_eq!(entry.book.sheet(0).value(0, 0), Value::Number(value));
    }
}

#[test]
fn m5p2c_1617_folder_merge_preserves_actual_paths_and_matches_only_the_exact_open_tab() {
    let env = TestEnv::new("1617-merge-folder");
    let folder = env.path("incoming");
    std::fs::create_dir(&folder).unwrap();
    let active = folder.join("Caf\u{00e9}.xlsx");
    let other = folder.join("Cafe\u{0301}.xlsx");
    xlsx::save_atomic(&active, &book(101.)).unwrap();
    xlsx::save_atomic(&other, &book(202.)).unwrap();
    let a = app();
    let scan = |current| {
        let mut p = MergePanel::new("current".into(), None, &[]);
        p.add_folder(
            folder.clone(),
            vec![OpenTabBook {
                path: active.clone(),
                book: Box::new(book(303.)),
                recalc: false,
            }],
            current,
            a.data_tool_asker(),
        );
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while p.loading.is_some() {
            assert!(std::time::Instant::now() < until);
            p.poll_loading();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        p
    };
    let p = scan(None);
    assert_eq!(p.external_files.len(), 2, "{:?}", p.file_warnings);
    for (path, value, open) in [(&active, 303., true), (&other, 202., false)] {
        let entry = p.external_files.iter().find(|e| &e.path == path).unwrap();
        assert_eq!(entry.from_open_tab, open);
        assert_eq!(entry.book.sheet(0).value(0, 0), Value::Number(value));
    }
    let p = scan(Some(active.clone()));
    assert_eq!(p.external_files.len(), 1, "{:?}", p.file_warnings);
    assert_eq!(p.external_files[0].path, other);
    assert!(!p.external_files[0].from_open_tab);
    assert_eq!(
        p.external_files[0].book.sheet(0).value(0, 0),
        Value::Number(202.)
    );
}
