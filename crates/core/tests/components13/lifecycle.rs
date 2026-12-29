//! Package ownership across delayed commit, reattachment and repeated saves.
use super::*;
use sheetcore::tx::CellWrite;

const TAIL: &str = r#"<extLst><ext uri="{4784CC68-09F0-4011-BC19-AC5955AD8CF3}"><m:payload xmlns:m="urn:cellan-test-380"  keep='A&#x20;B'><!--literal--><m:sheetData>amount-777</m:sheetData></m:payload></ext></extLst>"#;
const APRIL: &str = "April & Co";

fn seeded(p: &Path) -> Workbook {
    xlsx::save_atomic(p, &report_seed()).unwrap();
    let old = named_sheet(p, "Report");
    replace(p, &old, "</worksheet>", &format!("{TAIL}</worksheet>"));
    let w = checked_load(p);
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(77.));
    w
}

fn push(w: &mut Workbook, h: &mut UndoStack, op: TxIntent) {
    let tx = WorkbookTx::execute(w, op, (1, 0, 0)).unwrap();
    assert!(h.push_tx(tx) > 0);
}

fn remove(w: &mut Workbook) -> UndoStack {
    let mut h = UndoStack::new();
    push(
        w,
        &mut h,
        TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 1 }),
    );
    h
}

fn recover_edit_and_rename(w: &mut Workbook, h: &mut UndoStack, id: u64) {
    h.undo_workbook(w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).identity, id);
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(77.));
    push(
        w,
        h,
        TxIntent::from_cell_batch(
            1,
            vec![
                CellWrite::cell(0, 0, number(81.)),
                CellWrite::cell(3, 3, number(42.)),
            ],
        ),
    );
    push(
        w,
        h,
        TxIntent::from_sheet_tab(SheetTabIntent::Rename {
            index: 1,
            name: APRIL.into(),
        }),
    );
}

fn confirm_edited(p: &Path, name: &str) {
    let re = checked_load(p);
    assert_eq!(re.sheets.len(), 2);
    assert_eq!(re.sheet(1).name, name);
    assert_eq!(re.sheet(1).value(0, 0), Value::Number(81.));
    assert_eq!(re.sheet(1).value(3, 3), Value::Number(42.));
    let raw = xml(p, &named_sheet(p, name));
    let parsed = Document::parse(&raw).unwrap();
    child(parsed.root_element(), NS, "sheetData");
    let ext = child(parsed.root_element(), NS, "extLst");
    assert_eq!(
        &raw[ext.range()],
        TAIL,
        "do not reinterpret or reserialize the extension"
    );
    assert_eq!(raw.matches(TAIL).count(), 1);
    assert!(!xml(p, &named_sheet(p, &re.sheet(0).name)).contains("amount-777"));
}

#[test]
fn retained_380_two_delete_receipts_then_edit_and_rename_preserve_raw_extension() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("two-receipts.xlsx");
    let mut w = seeded(&p);
    let id = w.sheet(1).identity;
    let old = named_sheet(&p, "Report");
    let mut h = remove(&mut w);
    for _ in 0..2 {
        // Deliberately request a second real core receipt with no new undo entry.
        save(&p, &mut w);
        assert_eq!(checked_load(&p).sheets.len(), 1);
        assert!(read_part_file(&p, &old).is_none());
        assert!(w.committed_sheet_binding(id).is_none());
    }
    recover_edit_and_rename(&mut w, &mut h, id);
    save(&p, &mut w);
    confirm_edited(&p, APRIL);
    let restored_part = named_sheet(&p, APRIL);
    assert_eq!(
        w.committed_sheet_binding(id),
        Some((APRIL, restored_part.as_str()))
    );
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(
        w.sheet(1).name,
        "Report",
        "undo must target just the rename"
    );
    save(&p, &mut w);
    confirm_edited(&p, "Report");
}

#[test]
fn retained_380_deletion_receipt_arriving_after_undo_and_edits_uses_exact_predecessor() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("interleaved.xlsx");
    let mut w = seeded(&p);
    let id = w.sheet(1).identity;
    let mut h = remove(&mut w);
    let (receipt, _) = xlsx::save_snapshot_with_receipt(&p, w.clone()).unwrap();
    assert_eq!(checked_load(&p).sheets.len(), 1);
    recover_edit_and_rename(&mut w, &mut h, id);
    // The job already changed the disk. The live version no longer matches.
    receipt.adopt_document(&mut w, &p, false);
    assert!(w.dirty);
    assert_eq!(w.sheet(1).name, APRIL);
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(81.));
    assert!(w.committed_sheet_binding(id).is_none());
    save(&p, &mut w);
    confirm_edited(&p, APRIL);
}

#[test]
fn retained_380_shared_media_keeps_surviving_drawing_and_two_distinct_owners() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("media.xlsx");
    let mut seed = report_seed();
    let keep = seed.sheet(0).name.clone();
    let png = add_image(seed.sheet_mut(0));
    seed.sheet_mut(0).pictures[0].name = "KeepOnly".into();
    assert_eq!(add_image(seed.sheet_mut(1)), png);
    xlsx::save_atomic(&p, &seed).unwrap();
    let first = drawing(&p, &keep);
    let second = drawing(&p, "Report");
    assert_ne!(first, second);
    let shared = related(&p, &first, "image", None);
    assert_eq!(related(&p, &second, "image", None), shared);
    let kept_drawing = xml(&p, &first);
    let kept_rels = xml(&p, &rels(&first));
    let returning = xml(&p, &second);
    let check_kept = || {
        check_image(&p, &keep, &png);
        assert_eq!(drawing(&p, &keep), first);
        assert_eq!(xml(&p, &first), kept_drawing);
        assert_eq!(xml(&p, &rels(&first)), kept_rels);
        assert_eq!(related(&p, &first, "image", None), shared);
    };
    let mut w = checked_load(&p);
    let id = w.sheet(1).identity;
    let mut h = remove(&mut w);
    for _ in 0..2 {
        save(&p, &mut w);
        assert_eq!(checked_load(&p).sheets.len(), 1);
        check_kept();
    }
    recover_edit_and_rename(&mut w, &mut h, id);
    save(&p, &mut w);
    check_kept();
    check_image(&p, APRIL, &png);
    let restored = drawing(&p, APRIL);
    assert_ne!(
        restored, first,
        "the media part is shared, the drawings are not"
    );
    assert_eq!(related(&p, &restored, "image", None), shared);
    assert_eq!(xml(&p, &restored), returning);
    let back = checked_load(&p);
    assert_eq!(back.sheet(0).pictures[0].name, "KeepOnly");
    assert_eq!(back.sheet(1).pictures[0].name, "LazyPic");
    assert_eq!(back.sheet(1).value(3, 3), Value::Number(42.));
}

fn valid_zip_comment_copy(input: &Path, comment: &str) -> Vec<u8> {
    let mut input = zip::ZipArchive::new(fs::File::open(input).unwrap()).unwrap();
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    out.set_comment(comment).unwrap();
    for i in 0..input.len() {
        out.raw_copy_file(input.by_index(i).unwrap()).unwrap();
    }
    out.finish().unwrap().into_inner()
}

#[test]
fn retained_380_changed_copy_destination_must_not_consume_restore_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("source.xlsx");
    let out = dir.path().join("copy.xlsx");
    let mut w = seeded(&p);
    let id = w.sheet(1).identity;
    let mut h = remove(&mut w);
    save(&p, &mut w);
    let on_disk = fs::read(&p).unwrap();
    recover_edit_and_rename(&mut w, &mut h, id);
    let before = valid_zip_comment_copy(&p, "One");
    let after = valid_zip_comment_copy(&p, "Two");
    assert_eq!(before.len(), after.len());
    assert_ne!(before, after);
    fs::write(&out, &before).unwrap();
    let stale = xlsx::SaveTarget::capture(&out).unwrap();
    fs::write(&out, &after).unwrap();
    assert_eq!(checked_load(&out).sheets.len(), 1);
    assert!(xlsx::save_snapshot_to_target(&stale, w.clone()).is_err());
    assert_eq!(fs::read(&out).unwrap(), after);
    assert_eq!(fs::read(&p).unwrap(), on_disk);
    assert!(w.dirty);
    assert_eq!(w.sheet(1).name, APRIL);
    assert_eq!(w.sheet(1).value(3, 3), Value::Number(42.));
    // Same path and model as the failure, now explicitly bound to the new destination.
    let fresh = xlsx::SaveTarget::capture(&out).unwrap();
    let (receipt, _) = xlsx::save_snapshot_to_target(&fresh, w.clone()).unwrap();
    receipt.adopt_document(&mut w, &out, true);
    assert_eq!(fs::read(&p).unwrap(), on_disk);
    confirm_edited(&out, APRIL);
}
