use super::*;
use sheetcore::{model::CellRef, notes::Note};

// This fragment has no relationship, shared-string, style or row reference.
// Its whitespace, attributes, entity spelling and fake native local names matter.
const LOCAL: &str = r#"<extLst><ext uri="{DA32236A-BDD3-423C-8DAF-15532F077A39}"><m:box xmlns:m="urn:components13" m:ref="not-a-cell"  keep='A&#x20;B'><!--keep--><m:sheetData>opaque-137</m:sheetData></m:box></ext></extLst>"#;

fn delete_and_save(p: &Path, w: &mut Workbook) -> UndoStack {
    let old = named_sheet(p, "Report");
    let mut stack = UndoStack::new();
    let tx = WorkbookTx::execute(
        w,
        TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 1 }),
        (1, 0, 0),
    )
    .unwrap();
    stack.push_tx(tx);
    save(p, w);
    assert_eq!(checked_load(p).sheets.len(), 1);
    assert!(
        read_part_file(p, &old).is_none(),
        "the test must actually retire {old}"
    );
    stack
}

fn recover_after_other_receipt(p: &Path, w: &mut Workbook, stack: &mut UndoStack) {
    // Leave the delete at the top of the undo stack. Change a surviving sheet
    // directly as in restored_sheet_notes_follow_only_the_saved_delete_receipt.
    w.sheet_mut(0).set(1, 1, number(93.));
    save(p, w);
    stack.undo_workbook(w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(0).value(1, 1), Value::Number(93.));
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(77.));
    assert_eq!(w.sheet(1).name, "Report");
}

#[test]
fn restore_380_self_contained_raw_extension_is_not_lost_or_duplicated() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("local.xlsx");
    xlsx::save_atomic(&p, &report_seed()).unwrap();
    let sh = named_sheet(&p, "Report");
    replace(&p, &sh, "</worksheet>", &format!("{LOCAL}</worksheet>"));
    let mut w = checked_load(&p);
    let mut history = delete_and_save(&p, &mut w);
    recover_after_other_receipt(&p, &mut w, &mut history);
    for amount in [95., 96.] {
        // No object or worksheet mutation on the restored page.
        w.sheet_mut(0).set(1, 1, number(amount));
        save(&p, &mut w);
        let back = checked_load(&p);
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(amount));
        assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
        let raw = xml(&p, &named_sheet(&p, "Report"));
        assert_eq!(raw.matches(LOCAL).count(), 1);
        let doc = Document::parse(&raw).unwrap();
        child(doc.root_element(), NS, "extLst");
        child(doc.root_element(), NS, "sheetData");
        assert!(!xml(&p, &named_sheet(&p, &back.sheet(0).name)).contains("opaque-137"));
    }
}

fn notes_xml(p: &Path) -> (String, String) {
    let sh = named_sheet(p, "Report");
    let comments = related(p, &sh, "comments", None);
    let vml = sheet_rel(p, &sh, "legacyDrawing", "vmlDrawing");
    check_type(
        p,
        &comments,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml",
    );
    (xml(p, &comments), xml(p, &vml))
}

fn put_two(w: &mut Workbook) {
    let sh = w.sheet_mut(1);
    put_note(sh, "C4 & 18");
    sh.notes.insert(
        CellRef::new(6, 3),
        Note {
            r: 6,
            c: 3,
            author: "Second".into(),
            text: "D7 < 70".into(),
        },
    );
}

fn verify_two(w: &Workbook) {
    let sh = w.sheet(1);
    assert_eq!(sh.notes.len(), 2);
    for (r, c, name, text) in [(3, 2, "Tester", "C4 & 18"), (6, 3, "Second", "D7 < 70")] {
        let note = sh.notes.get(&CellRef::new(r, c)).unwrap();
        assert_eq!((note.r, note.c), (r, c));
        assert_eq!(note.author, name);
        assert_eq!(note.text, text);
    }
}

#[test]
fn restore_380_h16_in_place_lazy_png_and_two_notes_restore_the_actual_parts() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("mixed.xlsx");
    let mut seed = report_seed();
    put_two(&mut seed);
    add_validation(seed.sheet_mut(1));
    let expected = add_image(seed.sheet_mut(1));
    xlsx::save_atomic(&p, &seed).unwrap();
    let notes = notes_xml(&p);
    let mut w = checked_load(&p);
    verify_two(&w);
    assert!(w.sheet(1).pictures[0].data.is_none());
    let mut history = delete_and_save(&p, &mut w);
    recover_after_other_receipt(&p, &mut w, &mut history);
    assert_eq!(w.sheet(1).pictures[0].data.as_deref(), Some(&expected));
    for amount in [93., 94.] {
        w.sheet_mut(0).set(1, 1, number(amount));
        save(&p, &mut w);
        let back = checked_load(&p);
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(amount));
        assert_eq!(back.sheet(1).dv.len(), 1);
        verify_two(&back);
        assert_eq!(notes_xml(&p), notes);
        check_image(&p, "Report", &expected);
        let pic = one(back.sheet(1).pictures.iter(), "hydrated PNG");
        assert_eq!(pic.name, "LazyPic");
        assert_eq!(pic.rect, (1, 1, 4, 3));
        assert_eq!(back.read_picture_bytes(pic).as_ref(), Some(&expected));
    }
    put_note(w.sheet_mut(1), "C4 revised");
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(
        back.sheet(1).notes.get(&CellRef::new(3, 2)).unwrap().text,
        "C4 revised"
    );
    assert_eq!(
        back.sheet(1).notes.get(&CellRef::new(6, 3)).unwrap().text,
        "D7 < 70"
    );
    check_image(&p, "Report", &expected);
}

#[test]
fn restore_380_unchanged_legacy_notes_keep_unused_author_slots_and_vml() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("authors.xlsx");
    let mut seed = report_seed();
    put_two(&mut seed);
    xlsx::save_atomic(&p, &seed).unwrap();
    let comments = related(&p, &named_sheet(&p, "Report"), "comments", None);
    replace(
        &p,
        &comments,
        "<authors>",
        "<authors><author>Retired</author>",
    );
    // Replace in descending order so the original slots stay unambiguous.
    replace(&p, &comments, r#"authorId="1""#, r#"authorId="2""#);
    replace(&p, &comments, r#"authorId="0""#, r#"authorId="1""#);
    replace(&p, &comments, "</comments>", &format!("{LOCAL}</comments>"));
    let original = notes_xml(&p);
    assert!(original.0.contains(LOCAL));
    let mut w = checked_load(&p);
    verify_two(&w);
    let mut history = delete_and_save(&p, &mut w);
    recover_after_other_receipt(&p, &mut w, &mut history);
    for n in [11., 12.] {
        w.sheet_mut(0).set(5, 4, number(n));
        save(&p, &mut w);
        let back = checked_load(&p);
        assert_eq!(back.sheet(0).value(5, 4), Value::Number(n));
        verify_two(&back);
        assert_eq!(
            notes_xml(&p),
            original,
            "no re-encoding or attribution shift"
        );
    }
}

#[test]
fn restore_380_unknown_dependency_and_new_note_refuse_both_outputs_without_consuming_undo() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("unowned.xlsx");
    let copy = d.path().join("unowned-copy.xlsx");
    xlsx::save_atomic(&p, &report_seed()).unwrap();
    let sh = named_sheet(&p, "Report");
    let full = LOCAL.replace(
        "<m:box ",
        &format!(r#"<m:box xmlns:r="{REL}" r:id="rId93" "#),
    );
    replace(&p, &sh, "</worksheet>", &format!("{full}</worksheet>"));
    let linked = format!(
        r#"<Relationships xmlns="{PKG}"><Relationship Id="rId93" Type="urn:components13/sidecar" Target="../parts/report.xml"/></Relationships>"#
    );
    assert!(read_part_file(&p, &rels(&sh)).is_none());
    append_entry(&p, &rels(&sh), linked.as_bytes()).unwrap();
    append_entry(
        &p,
        "xl/parts/report.xml",
        br#"<p:flag xmlns:p="urn:components13" value="93"/>"#,
    )
    .unwrap();
    let unknown = xml(&p, "xl/parts/report.xml");
    let mut w = checked_load(&p);
    let mut history = delete_and_save(&p, &mut w);
    let saved = fs::read(&p).unwrap();
    history.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    // An opaque internal relation can travel unchanged with its verified
    // original. The negative control requests a new note and VML relationship
    // on the very same worksheet.
    let restored = d.path().join("unchanged-copy.xlsx");
    xlsx::save_atomic(&restored, &w).unwrap();
    assert_eq!(fs::read(&p).unwrap(), saved);
    assert_eq!(named_sheet(&restored, "Report"), sh);
    assert_eq!(xml(&restored, &rels(&sh)), linked);
    assert_eq!(xml(&restored, "xl/parts/report.xml"), unknown);
    assert_eq!(xml(&restored, &sh).matches(&full).count(), 1);
    assert_eq!(
        checked_load(&restored).sheet(1).value(0, 0),
        Value::Number(77.)
    );
    put_note(w.sheet_mut(1), "uncommitted");
    for target in [&p, &copy] {
        let msg = format!("{:#}", xlsx::save_atomic(target, &w).unwrap_err());
        assert!(msg.contains("Report"), "{msg}");
        assert_eq!(fs::read(&p).unwrap(), saved);
        assert!(!copy.exists());
        assert!(w.dirty && w.sheet(1).notes_dirty);
        assert_eq!(
            w.sheet(1).notes.get(&CellRef::new(3, 2)).unwrap().text,
            "uncommitted"
        );
    }
    history.redo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheets.len(), 1);
    history.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(1).value(0, 0), Value::Number(77.));
}
