//! Private unit tests for xlsx::restored_sheet. Kept separate from integration tests
//! to use the pre-existing inspection counter and replace-failure hook.
use super::{GRID_CHECKS, Sheet, Workbook};
use crate::{Cell, Value, undo::UndoStack, xlsx};
use std::{fs, path::Path, sync::Arc};

const EXT: &str = r#"<extLst><ext uri="{FC749023-5F95-4C08-995C-FB88426BE94D}"><x:n xmlns:x="urn:test-380">keep-777</x:n></ext></extLst>"#;

fn make(p: &Path) -> Workbook {
    let mut w = Workbook::new_blank();
    let mut sh = Sheet::new("Report");
    sh.set(
        0,
        0,
        Cell {
            value: Value::Number(77.),
            formula: None,
        },
    );
    w.sheets.push(sh);
    xlsx::save_atomic(p, &w).unwrap();
    let part = "xl/worksheets/sheet2.xml";
    let raw = String::from_utf8(crate::fixups::read_part_file(p, part).unwrap()).unwrap();
    assert_eq!(raw.matches("</worksheet>").count(), 1);
    let raw = raw.replace("</worksheet>", &format!("{EXT}</worksheet>"));
    crate::patch::append_entry(p, part, raw.as_bytes()).unwrap();
    xlsx::load(p).unwrap()
}

fn save(p: &Path, w: &mut Workbook) {
    let (receipt, _) = xlsx::save_snapshot_with_receipt(p, w.clone()).unwrap();
    receipt.adopt_document(w, p, true);
}

fn fail_replace(p: &Path, w: &Workbook) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            xlsx::TEST_REPLACE_ERR.with(|c| c.set(None));
        }
    }
    let _reset = Reset;
    let before = fs::read(p).unwrap();
    xlsx::TEST_REPLACE_ERR.with(|c| {
        assert_eq!(c.get(), None);
        c.set(Some((112, 1))); // non-retryable Windows disk-full result at replace
    });
    let result = xlsx::save_snapshot_with_receipt(p, w.clone());
    assert!(result.is_err());
    assert_eq!(
        xlsx::TEST_REPLACE_ERR.with(|c| c.get()),
        None,
        "a refusal earlier than the injected replace is not this failure case"
    );
    assert_eq!(fs::read(p).unwrap(), before);
}

#[test]
fn retained_380_replace_failure_both_directions_preserves_the_last_accepted_proof() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("retry.xlsx");
    let mut w = make(&p);
    let id = w.sheet(1).identity;
    let mut h = UndoStack::new();
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    fail_replace(&p, &w);
    assert!(w.committed_sheet_binding(id).is_some());
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 2);
    save(&p, &mut w);
    assert!(w.committed_sheet_binding(id).is_none());
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);

    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).identity, id);
    w.sheet_mut(1).set(
        3,
        3,
        Cell {
            value: Value::Number(42.),
            formula: None,
        },
    );
    fail_replace(&p, &w);
    assert!(w.committed_sheet_binding(id).is_none());
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);
    assert_eq!(w.sheet(1).value(3, 3), Value::Number(42.));
    save(&p, &mut w);
    let (_, part) = w.committed_sheet_binding(id).unwrap();
    let raw = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    assert_eq!(raw.matches(EXT).count(), 1);
    let back = xlsx::load(&p).unwrap();
    assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
    assert_eq!(back.sheet(1).value(3, 3), Value::Number(42.));
}

#[test]
fn retained_380_clear_history_and_release_last_worker_without_a_third_save() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("lifetime.xlsx");
    let mut w = make(&p);
    let lifetime = Arc::downgrade(&w.sheet(1).source_cells.as_ref().unwrap().origin);
    let prior_worker = w.clone();
    let mut h = UndoStack::new();
    GRID_CHECKS.set(0);
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    assert_eq!(GRID_CHECKS.get(), 0);
    save(&p, &mut w);
    assert_eq!(GRID_CHECKS.get(), 1);
    save(&p, &mut w);
    assert_eq!(
        GRID_CHECKS.get(),
        1,
        "the second save must reuse the previous decision"
    );
    let original = w
        .package_revision
        .sheet_origins
        .retired
        .values()
        .next()
        .unwrap()
        .0
        .archive
        .as_ref()
        .unwrap()
        .path();
    assert!(original.exists());
    h.clear();
    assert!(original.exists());
    assert!(
        lifetime.upgrade().is_some(),
        "concurrent source snapshot still lives"
    );
    drop(prior_worker);
    assert!(
        lifetime.upgrade().is_none(),
        "a live document must not pin a retired baseline"
    );
    assert_eq!(w.sheets.len(), 1);
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);
    assert!(
        !original.exists(),
        "releasing the last snapshot must free the archive"
    );
}

#[test]
fn retained_380_changed_private_archive_cannot_replace_target_or_create_an_unproved_copy() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("verified.xlsx");
    let copy = dir.path().join("copy.xlsx");
    let mut w = make(&p);
    let mut h = UndoStack::new();
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    save(&p, &mut w);
    let prior = fs::read(&p).unwrap();
    let original = w
        .package_revision
        .sheet_origins
        .retired
        .values()
        .next()
        .unwrap()
        .0
        .archive
        .as_ref()
        .unwrap()
        .path();
    let mut bytes = fs::read(&original).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&original, &bytes).unwrap();
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    for destination in [&p, &copy] {
        let e = xlsx::save_snapshot_with_receipt(destination, w.clone())
            .err()
            .expect("unverified archive");
        assert!(format!("{e:#}").contains("原件内容已变化"), "{e:#}");
        assert!(w.dirty);
        assert_eq!(w.sheet(1).value(0, 0), Value::Number(77.));
        assert_eq!(fs::read(&p).unwrap(), prior);
        assert!(!copy.exists());
    }
    bytes[last] ^= 1;
    fs::write(&original, &bytes).unwrap();
    save(&p, &mut w);
    assert_eq!(
        xlsx::load(&p).unwrap().sheet(1).value(0, 0),
        Value::Number(77.)
    );
}

#[test]
fn retained_380_large_sheet_is_not_scanned_at_delete_or_archived_as_a_second_workbook() {
    use std::fmt::Write;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("large.xlsx");
    drop(make(&p));
    let part = "xl/worksheets/sheet2.xml";
    let mut raw = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    let start = raw.find("<sheetData>").unwrap() + "<sheetData>".len();
    let end = raw.find("</sheetData>").unwrap();
    let mut rows = String::new();
    for row in 1..=104_000 {
        write!(
            rows,
            r#"<row r="{row}"><c r="A{row}"><v>{row}</v></c></row>"#
        )
        .unwrap();
    }
    raw.replace_range(start..end, &rows);
    raw = raw.replace(
        r#"<dimension ref="A1"/>"#,
        r#"<dimension ref="A1:A104000"/>"#,
    );
    crate::patch::append_entry(&p, part, raw.as_bytes()).unwrap();
    let mut w = xlsx::load(&p).unwrap();
    assert_eq!(w.sheet(1).len(), 104_000);
    let mut h = UndoStack::new();
    GRID_CHECKS.set(0);
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    assert_eq!(GRID_CHECKS.get(), 0);
    save(&p, &mut w);
    let original = w
        .package_revision
        .sheet_origins
        .retired
        .values()
        .next()
        .unwrap()
        .0
        .archive
        .as_ref()
        .unwrap()
        .path();
    let zip = zip::ZipArchive::new(fs::File::open(&original).unwrap()).unwrap();
    assert_eq!(zip.len(), 1);
    assert!(zip.index_for_name(part).is_some());
    drop(zip);
    save(&p, &mut w);
    assert_eq!(GRID_CHECKS.get(), 1);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    save(&p, &mut w);
    assert_eq!(GRID_CHECKS.get(), 1);
    let re = xlsx::load(&p).unwrap();
    assert_eq!(re.sheet(1).value(103_999, 0), Value::Number(104_000.));
    let body = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    assert_eq!(body.matches(EXT).count(), 1);
}
