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

fn set_number(w: &mut Workbook, r: u32, c: u32, v: f64) {
    w.sheet_mut(1).set(r, c, Cell { value: Value::Number(v), formula: None });
    w.dirty = true;
}

#[test]
fn retained_380_deleted_before_receipt_uses_saved_baseline_but_keeps_later_edits() {
    for (i, next) in [Some(88.), Some(99.), Some(77.), None].into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(format!("arriving-{i}.xlsx"));
        let mut w = make(&p);
        let id = w.sheet(1).identity;
        let mut h = UndoStack::new();
        set_number(&mut w, 0, 0, 88.);
        let snapshot = w.clone();
        if let Some(n) = next {
            if n != 88. { set_number(&mut w, 0, 0, n); }
        } else {
            w.sheet_mut(1).remove(0, 0);
        }
        assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
        let (prior, _) = xlsx::save_snapshot_with_receipt(&p, snapshot).unwrap();
        assert_eq!(xlsx::load(&p).unwrap().sheet(1).value(0, 0), Value::Number(88.));
        prior.adopt_document(&mut w, &p, false);
        drop(prior);
        assert_eq!(w.sheets.len(), 1);
        save(&p, &mut w);
        save(&p, &mut w);
        assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);
        h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
        let expected = next.map_or(Value::Empty, Value::Number);
        assert_eq!(w.sheet(1).identity, id);
        assert_eq!(w.sheet(1).value(0, 0), expected);
        set_number(&mut w, 2, 1, 123.);
        save(&p, &mut w);
        let (_, part) = w.committed_sheet_binding(id).unwrap();
        let raw = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
        assert_eq!(raw.matches(EXT).count(), 1);
        let back = xlsx::load(&p).unwrap();
        assert_eq!(back.sheet(1).value(0, 0), expected);
        assert_eq!(back.sheet(1).value(2, 1), Value::Number(123.));
    }
}

#[test]
fn retained_380_history_drop_releases_delayed_source_even_after_deleted_save() {
    for save_deleted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pending-release.xlsx");
        let mut w = make(&p);
        let mut h = UndoStack::new();
        let id = w.sheet(1).identity;
        let source = Arc::downgrade(&w.sheet(1).source_cells.as_ref().unwrap().origin);
        set_number(&mut w, 0, 0, 88.);
        let (prior, _) = xlsx::save_snapshot_with_receipt(&p, w.clone()).unwrap();
        let written = Arc::downgrade(&prior.sheets[&id].source_cells.as_ref().unwrap().store);
        assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
        prior.adopt_document(&mut w, &p, false);
        drop(prior);
        if save_deleted { save(&p, &mut w); }
        assert!(source.upgrade().is_some());
        assert!(written.upgrade().is_some());
        h.clear();
        assert!(source.upgrade().is_none(), "the receipt must not own its predecessor");
        assert!(written.upgrade().is_none(), "the retired source follows the last undo snapshot");
    }
}

#[test]
fn retained_380_delayed_receipt_then_immediate_undo_redo_does_not_resurrect_stale_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("pending-redo.xlsx");
    let mut w = make(&p);
    let mut h = UndoStack::new();
    let id = w.sheet(1).identity;
    set_number(&mut w, 0, 0, 88.);
    let (receipt, _) = xlsx::save_snapshot_with_receipt(&p, w.clone()).unwrap();
    set_number(&mut w, 0, 0, 99.);
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    receipt.adopt_document(&mut w, &p, false);
    drop(receipt);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(99.));
    h.redo_workbook(&mut w, |_, _, _, _| true).unwrap();
    save(&p, &mut w);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(99.));
    fail_replace(&p, &w);
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);
    save(&p, &mut w);
    let (_, part) = w.committed_sheet_binding(id).unwrap();
    let raw = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    assert_eq!(raw.matches(EXT).count(), 1);
    assert_eq!(xlsx::load(&p).unwrap().sheet(1).value(0, 0), Value::Number(99.));
}

#[test]
fn retained_380_delayed_group_delete_rebases_only_the_matched_sheet_sources() {
    use crate::tx::{SheetTabIntent, TxIntent, WorkbookTx};
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("delayed-group.xlsx");
    let mut w = make(&p);
    let mut peer = Sheet::new("Peer");
    peer.set(0, 0, Cell { value: Value::Number(31.), formula: None });
    w.sheets.push(peer);
    save(&p, &mut w);
    let id = w.sheet(1).identity;
    let mut other = xlsx::load(&p).unwrap().sheets.remove(1);
    other.identity = id;
    let original = other.source_cells.as_ref().unwrap().trusted_signatures();
    let mut h = UndoStack::new();
    set_number(&mut w, 0, 0, 88.);
    let (receipt, _) = xlsx::save_snapshot_with_receipt(&p, w.clone()).unwrap();
    set_number(&mut w, 1, 1, 44.);
    let op = TxIntent::from_sheet_tab(SheetTabIntent::DeleteMany { indices: vec![1, 2] });
    let tx = WorkbookTx::execute(&mut w, op, (1, 0, 0)).unwrap();
    assert!(h.push_tx(tx) > 0);
    receipt.adopt_document(&mut w, &p, false);
    drop(receipt);
    save(&p, &mut w);
    assert_eq!(w.sheets.len(), 1);
    w.package_revision.sheet_origins.adopt_restored_source(&mut other);
    assert_eq!(other.source_cells.as_ref().unwrap().trusted_signatures(), original);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheets.len(), 3);
    assert_eq!(w.sheet(1).identity, id);
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(88.));
    assert_eq!(w.sheet(1).value(1, 1), Value::Number(44.));
    assert_eq!(w.sheet(2).value(0, 0), Value::Number(31.));
    save(&p, &mut w);
    let (_, part) = w.committed_sheet_binding(id).unwrap();
    let raw = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    assert_eq!(raw.matches(EXT).count(), 1);
    let back = xlsx::load(&p).unwrap();
    assert_eq!(back.sheet(1).value(0, 0), Value::Number(88.));
    assert_eq!(back.sheet(1).value(1, 1), Value::Number(44.));
    assert_eq!(back.sheet(2).value(0, 0), Value::Number(31.));
}

#[test]
fn retained_380_redelete_while_the_restored_sheet_is_being_saved() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("returning.xlsx");
    let mut w = make(&p);
    let id = w.sheet(1).identity;
    let mut h = UndoStack::new();
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    save(&p, &mut w);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    set_number(&mut w, 0, 0, 88.);
    let snapshot = w.clone();
    set_number(&mut w, 0, 0, 99.);
    assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
    let (receipt, _) = xlsx::save_snapshot_with_receipt(&p, snapshot).unwrap();
    receipt.adopt_document(&mut w, &p, false);
    drop(receipt);
    save(&p, &mut w);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(99.));
    save(&p, &mut w);
    let (_, part) = w.committed_sheet_binding(id).unwrap();
    let xml = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
    assert_eq!(xml.matches(EXT).count(), 1);
    assert_eq!(xlsx::load(&p).unwrap().sheet(1).value(0, 0), Value::Number(99.));
}

#[test]
fn retained_380_late_receipt_acknowledges_only_the_notes_it_actually_wrote() {
    let dir = tempfile::tempdir().unwrap();
    for later in [false, true] {
        let p = dir.path().join(format!("before-notes-{later}.xlsx"));
        let mut w = make(&p);
        let mut h = UndoStack::new();
        let id = w.sheet(1).identity;
        let key = crate::CellRef::new(1, 1);
        let write_note = |w: &mut Workbook, value: &str| {
            let sh = w.sheet_mut(1);
            sh.notes.insert(key, crate::notes::Note {
                r: 1, c: 1, author: "QC".into(), text: value.into(),
            });
            sh.notes_dirty = true;
            w.dirty = true;
        };
        write_note(&mut w, "written");
        let (prior, _) = xlsx::save_snapshot_with_receipt(&p, w.clone()).unwrap();
        assert_eq!(xlsx::load(&p).unwrap().sheet(1).notes.get(&key).unwrap().text, "written");
        if later {
            write_note(&mut w, "later");
        }
        assert!(h.delete_sheet(&mut w, 1, (1, 0, 0)));
        prior.adopt_document(&mut w, &p, false);
        drop(prior);
        save(&p, &mut w);
        let deleted = fs::read(&p).unwrap();
        h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
        assert_eq!(w.sheet(1).notes_dirty, later);
        if later {
            let err = xlsx::save_atomic(&p, &w).unwrap_err();
            assert!(format!("{err:#}").contains("Report"));
            assert_eq!(fs::read(&p).unwrap(), deleted);
            assert_eq!(w.sheet(1).notes.get(&key).unwrap().text, "later");
        } else {
            save(&p, &mut w);
            let (_, part) = w.committed_sheet_binding(id).unwrap();
            let xml = String::from_utf8(crate::fixups::read_part_file(&p, part).unwrap()).unwrap();
            assert_eq!(xml.matches(EXT).count(), 1);
            let back = xlsx::load(&p).unwrap();
            assert_eq!(back.sheet(1).notes.get(&key).unwrap().text, "written");
            assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
        }
    }
}
