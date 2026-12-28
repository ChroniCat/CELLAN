//! Keep worksheet metadata and the grid tied to the same saved package.
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    dv::{DataValidation, DvKind, DvOp},
    fixups::read_part_file,
    patch::{append_entry, sheet_targets},
    undo::UndoStack,
    xlsx,
};
use std::{fmt::Write, path::Path};

const PART: &str = "xl/worksheets/sheet1.xml";
const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn xml(path: &Path, part: &str) -> String {
    String::from_utf8(read_part_file(path, part).unwrap()).unwrap()
}

fn save(path: &Path, book: &mut Workbook) {
    let (receipt, _) = xlsx::save_snapshot_with_receipt(path, book.clone()).unwrap();
    receipt.adopt_document(book, path, true);
}

fn add_validation(sheet: &mut Sheet) {
    sheet.dv.push(DataValidation {
        ranges: vec![(1, 1, 1, 1)],
        kind: DvKind::Whole,
        op: DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    sheet.dv_dirty = true;
}

fn grid(path: &Path, rows: u32, before: &str) -> Workbook {
    grid_in(path, rows, before, &Workbook::new_blank())
}

fn grid_in(path: &Path, rows: u32, before: &str, seed: &Workbook) -> Workbook {
    xlsx::save_atomic(path, seed).unwrap();
    let mut sheet = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="{NS}"><dimension ref="A1:A{rows}"/><sheetViews><sheetView workbookViewId="0" tabSelected="1"/></sheetViews>{before}<sheetData>"#
    );
    for r in 1..=rows {
        write!(sheet, r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#).unwrap();
    }
    sheet.push_str("</sheetData></worksheet>");
    append_entry(path, PART, sheet.as_bytes()).unwrap();
    let book = xlsx::load(path).unwrap();
    assert_eq!(book.sheet(0).len(), rows as usize);
    assert!(!book.load_incomplete);
    book
}

#[test]
fn validation_save_uses_the_real_grid_after_a_sheet_data_comment() {
    let dir = tempfile::tempdir().unwrap();
    let example = "<!-- blank <sheetData/> marker -->";
    let samples = [
        (300, example),
        (26_000, ""),
        (26_000, "<!-- ordinary worksheet comment -->"),
        (26_000, example),
    ];
    for (i, (n, before)) in samples.into_iter().enumerate() {
        let path = dir.path().join(format!("comment-{i}.xlsx"));
        let mut book = grid(&path, n, before);
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        let raw = xml(&path, PART);
        let doc = roxmltree::Document::parse(&raw).unwrap();
        let mut grids = doc
            .root_element()
            .children()
            .filter(|e| e.has_tag_name((NS, "sheetData")));
        let data = grids.next().unwrap();
        assert!(grids.next().is_none());
        let total: u64 = data
            .descendants()
            .filter(|e| e.has_tag_name((NS, "v")))
            .map(|v| v.text().unwrap().parse::<u64>().unwrap())
            .sum();
        assert_eq!(
            total,
            u64::from(n) * u64::from(n + 1) / 2,
            "rows={n} {before}"
        );
        assert!(raw.contains(before));
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).len(), n as usize);
        assert_eq!(back.sheet(0).value(0, 0), Value::Number(1.));
        assert_eq!(back.sheet(0).value(n - 1, 0), Value::Number(f64::from(n)));
        assert_eq!(back.sheet(0).dv.len(), 1);
    }
}

#[test]
fn validation_after_expansion_keeps_the_latest_dimension_without_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("expand.xlsx");
    let mut book = grid(&path, 32_768, "");
    book.sheets[0].set(32_999, 25, number(438.));
    save(&path, &mut book);
    let check = || {
        let raw = xml(&path, PART);
        let doc = roxmltree::Document::parse(&raw).unwrap();
        let root = doc.root_element();
        let dim = root
            .children()
            .find(|e| e.has_tag_name((NS, "dimension")))
            .unwrap();
        assert_eq!(dim.attribute("ref"), Some("A1:Z33000"));
        let cell = root
            .descendants()
            .find(|e| e.has_tag_name((NS, "c")) && e.attribute("r") == Some("Z33000"))
            .unwrap();
        assert_eq!(cell.first_element_child().unwrap().text(), Some("438"));
    };
    check();
    add_validation(&mut book.sheets[0]);
    save(&path, &mut book);
    check();
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).value(32_999, 25), Value::Number(438.));
    assert_eq!(back.sheet(0).dv.len(), 1);
}

#[test]
fn validation_after_switching_tabs_keeps_the_selected_view_of_the_saved_package() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("active.xlsx");
    let mut seed = Workbook::new_blank();
    seed.sheets.push(Sheet::new("Other"));
    let mut book = grid_in(&path, 26_000, "", &seed);
    for active in [1, 0] {
        book.sync_active_sheet_for_save(active);
        save(&path, &mut book);
        for repeat in [false, true] {
            if repeat {
                if active == 1 {
                    add_validation(&mut book.sheets[0]);
                } else {
                    book.sheets[0].dv.clear();
                    book.sheets[0].dv_dirty = true;
                }
                save(&path, &mut book);
            }
            let targets = sheet_targets(&path).unwrap();
            for (i, sheet) in book.sheets.iter().enumerate() {
                let raw = xml(&path, &targets[&sheet.name]);
                let doc = roxmltree::Document::parse(&raw).unwrap();
                let view = doc
                    .descendants()
                    .find(|e| e.has_tag_name((NS, "sheetView")))
                    .unwrap();
                let selected = matches!(view.attribute("tabSelected"), Some("1" | "true"));
                assert_eq!(
                    selected,
                    i == active,
                    "sheet {i} active {active}, DV={repeat}"
                );
            }
            let back = xlsx::load(&path).unwrap();
            assert_eq!(back.effective_active_sheet(), active);
            assert_eq!(back.sheet(0).value(25_999, 0), Value::Number(26_000.));
            assert_eq!(back.sheet(0).dv.len(), book.sheet(0).dv.len());
        }
    }
}

#[test]
fn undo_sheet_delete_after_saving_rebuilds_the_restored_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let names = ["Data", "Report", "End"];
    let mut seed = Workbook::default();
    for (i, name) in names.iter().enumerate() {
        let mut sheet = Sheet::new(*name);
        sheet.set(1, 2, number(217. + i as f64));
        sheet.set(
            2,
            0,
            Cell {
                value: Value::Text("target".into()),
                formula: None,
            },
        );
        sheet.set(5, 1, number(10.));
        seed.sheets.push(sheet);
    }
    for index in 0..names.len() {
        for mode in ["skip", "same", "other", "none"] {
            let path = dir.path().join(format!("delete-{index}-{mode}.xlsx"));
            xlsx::save_atomic(&path, &seed).unwrap();
            let mut book = xlsx::load(&path).unwrap();
            let mut history = UndoStack::new();
            assert!(history.delete_sheet(&mut book, index, (index, 0, 0)));
            if mode != "skip" {
                save(&path, &mut book);
                let deleted = xlsx::load(&path).unwrap();
                assert_eq!(deleted.sheets.len(), 2);
                assert!(!deleted.sheets.iter().any(|s| s.name == names[index]));
            }
            history.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
            let edit = match mode {
                "same" => Some(index),
                "other" => Some((index + 1) % 3),
                _ => None,
            };
            if let Some(i) = edit {
                book.sheets[i].set(0, 0, number(11.));
            }
            assert_eq!(
                book.sheet(index).value(1, 2),
                Value::Number(217. + index as f64)
            );
            save(&path, &mut book);
            let back = xlsx::load(&path).unwrap();
            assert_eq!(back.sheets.len(), 3);
            for (i, sheet) in back.sheets.iter().enumerate() {
                assert_eq!(sheet.name, names[i]);
                assert_eq!(
                    sheet.value(1, 2),
                    Value::Number(217. + i as f64),
                    "{index} {mode}"
                );
                assert_eq!(sheet.value(2, 0), Value::Text("target".into()));
                assert_eq!(sheet.value(5, 1), Value::Number(10.));
                assert_eq!(
                    sheet.value(0, 0),
                    if edit == Some(i) {
                        Value::Number(11.)
                    } else {
                        Value::Empty
                    }
                );
            }
        }
    }
}

#[test]
fn repeated_delete_save_undo_rebinds_formula_and_metadata_even_if_the_part_name_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeat.xlsx");
    let mut seed = Workbook::new_blank();
    let mut report = Sheet::new("Report");
    report.set(0, 0, number(21.));
    report.set(
        0,
        1,
        Cell {
            value: Value::Number(42.),
            formula: Some("=A1*2".into()),
        },
    );
    report.freeze = Some((1, 0));
    report.merges.push((3, 0, 3, 1));
    add_validation(&mut report);
    seed.sheets.push(report);
    xlsx::save_atomic(&path, &seed).unwrap();
    let mut book = xlsx::load(&path).unwrap();
    let mut history = UndoStack::new();
    let mut generated = None;
    for pass in 0..2 {
        if pass == 0 {
            assert!(history.delete_sheet(&mut book, 1, (1, 0, 0)));
        } else {
            history.redo_workbook(&mut book, |_, _, _, _| true).unwrap();
        }
        save(&path, &mut book);
        assert!(!sheet_targets(&path).unwrap().contains_key("Report"));
        history.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        let sheet = book.sheet(1);
        assert_eq!(sheet.value(0, 0), Value::Number(21.));
        let (receipt, worker) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
        assert_eq!(worker.sheet(1).edited, sheet.edited);
        assert_eq!(worker.sheet(1).source_part, sheet.source_part);
        receipt.adopt_document(&mut book, &path, true);
        let target = sheet_targets(&path).unwrap()["Report"].clone();
        assert_eq!(book.sheet(1).source_part.as_ref(), Some(&target));
        if let Some(previous) = generated.replace(target.clone()) {
            assert_eq!(target, previous);
        }
        let raw = xml(&path, &target);
        let doc = roxmltree::Document::parse(&raw).unwrap();
        let f = doc
            .descendants()
            .find(|n| n.has_tag_name((NS, "f")))
            .unwrap();
        assert_eq!(f.text(), Some("A1*2"));
        let back = xlsx::load(&path).unwrap();
        let sheet = back.sheet(1);
        assert_eq!(sheet.value(0, 0), Value::Number(21.));
        assert_eq!(sheet.value(0, 1), Value::Number(42.));
        assert_eq!(sheet.freeze, Some((1, 0)));
        assert_eq!(sheet.dv.len(), 1);
        assert_eq!(
            sheet.merges.iter().copied().collect::<Vec<_>>(),
            vec![(3, 0, 3, 1)]
        );
    }
}

const EXT: &str = r#"<extLst><ext uri="{E68363D7-AA91-4C75-8A92-58481E7CA794}"><m:record xmlns:m="urn:sheetcore:test" code="keep-1819">opaque-one</m:record></ext></extLst>"#;

fn put_note(sheet: &mut Sheet, text: &str) {
    sheet.notes.insert(
        sheetcore::model::CellRef::new(3, 2),
        sheetcore::notes::Note {
            r: 3,
            c: 2,
            author: "Tester".into(),
            text: text.into(),
        },
    );
    sheet.notes_dirty = true;
}

fn report_seed() -> Workbook {
    let mut seed = Workbook::new_blank();
    let mut report = Sheet::new("Report");
    report.set(0, 0, number(77.));
    seed.sheets.push(report);
    seed
}

#[test]
fn restored_sheet_notes_follow_only_the_saved_delete_receipt() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["before", "after", "saved", "saved-edited", "removed"] {
        let path = dir.path().join(format!("note-{mode}.xlsx"));
        let mut seed = report_seed();
        if matches!(mode, "saved" | "saved-edited" | "removed") {
            put_note(&mut seed.sheets[1], "saved");
        }
        xlsx::save_atomic(&path, &seed).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        if mode == "before" {
            put_note(&mut book.sheets[1], "before");
        }
        let mut undo = UndoStack::new();
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        save(&path, &mut book);
        // A subsequent receipt for another sheet must retain the deletion proof.
        book.sheets[0].set(1, 1, number(9.));
        save(&path, &mut book);
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        if matches!(mode, "after" | "saved-edited") {
            put_note(&mut book.sheets[1], mode);
        } else if mode == "removed" {
            book.sheets[1].notes.clear();
            book.sheets[1].notes_dirty = true;
        }
        save(&path, &mut book);
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(9.));
        assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
        let key = sheetcore::model::CellRef::new(3, 2);
        if mode == "removed" {
            assert!(back.sheet(1).notes.is_empty());
        } else {
            let note = back.sheet(1).notes.get(&key).unwrap();
            assert_eq!(note.author, "Tester");
            assert_eq!(note.text, mode);
        }
        put_note(&mut book.sheets[1], "later");
        save(&path, &mut book);
        assert_eq!(
            xlsx::load(&path)
                .unwrap()
                .sheet(1)
                .notes
                .get(&key)
                .unwrap()
                .text,
            "later"
        );
    }
}

#[test]
fn unproven_missing_sheet_never_bypasses_note_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proof.xlsx");
    xlsx::save_atomic(&path, &report_seed()).unwrap();
    let mut book = xlsx::load(&path).unwrap();
    // Same part, identical bytes, but an independent load of the original package.
    let mut other = xlsx::load(&path).unwrap();
    let mut undo = UndoStack::new();
    assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
    save(&path, &mut book);
    let old = std::fs::read(&path).unwrap();
    undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
    let mut foreign = other.sheets.pop().unwrap();
    foreign.identity = book.sheets[1].identity;
    let original = std::mem::replace(&mut book.sheets[1], foreign);
    for with_note in [false, true] {
        if with_note {
            put_note(&mut book.sheets[1], "wrong session");
        }
        let message = format!("{:#}", xlsx::save_atomic(&path, &book).unwrap_err());
        assert!(message.contains("Report"), "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), old);
    }
    book.sheets[1] = original;
    put_note(&mut book.sheets[1], "correct session");
    save(&path, &mut book);
    assert_eq!(xlsx::load(&path).unwrap().sheet(1).notes.len(), 1);
}

#[test]
fn restored_opaque_content_refuses_replacement_and_keeps_user_edits() {
    let dir = tempfile::tempdir().unwrap();
    for (kind, expected) in [("ext", "extLst"), ("attribute", "属性")] {
        let path = dir.path().join(format!("unknown-{kind}.xlsx"));
        let mut book = report_seed();
        xlsx::save_atomic(&path, &book).unwrap();
        let part = &sheet_targets(&path).unwrap()["Report"];
        let raw = xml(&path, part);
        let raw = if kind == "ext" {
            raw.replace("</worksheet>", &format!("{EXT}</worksheet>"))
        } else {
            raw.replace(
                "<worksheet ",
                r#"<worksheet xmlns:m="urn:sheetcore:test" m:custom="opaque-one" "#,
            )
        };
        assert!(raw.contains("opaque-one"));
        append_entry(&path, part, raw.as_bytes()).unwrap();
        book = xlsx::load(&path).unwrap();
        assert!(!book.load_incomplete);
        let mut undo = UndoStack::new();
        // Without an intervening save the original XML still exists.
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        save(&path, &mut book);
        assert!(xml(&path, part).contains("opaque-one"));
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        save(&path, &mut book);
        let old = std::fs::read(&path).unwrap();
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        book.sheets[0].set(1, 1, number(15.));
        put_note(&mut book.sheets[1], "unsaved");
        let copy = dir.path().join(format!("copy-{kind}.xlsx"));
        for target in [&path, &copy] {
            let message = format!("{:#}", xlsx::save_atomic(target, &book).unwrap_err());
            assert!(
                message.contains("Report") && message.contains(expected),
                "{message}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), old);
            assert!(!copy.exists());
            assert!(book.dirty);
            assert_eq!(book.sheet(1).value(0, 0), Value::Number(77.));
            assert!(book.sheet(1).notes_dirty);
            assert_eq!(book.sheet(0).value(1, 1), Value::Number(15.));
        }
        // Refusal must leave the previous ordinary undo/redo operation available.
        undo.redo_workbook(&mut book, |_, _, _, _| true).unwrap();
        save(&path, &mut book);
        assert_eq!(
            xlsx::load(&path).unwrap().sheet(0).value(1, 1),
            Value::Number(15.)
        );
    }
}

#[test]
fn validation_splice_preserves_extension_and_spaced_grid_with_and_without_edits() {
    let dir = tempfile::tempdir().unwrap();
    let marker = "<!-- blank <sheetData/> marker -->";
    for edit in [false, true] {
        let path = dir.path().join(format!("extras-{edit}.xlsx"));
        drop(grid(&path, 26_000, marker));
        let raw = xml(&path, PART)
            .replace("<sheetData>", "<sheetData \t >\n")
            .replace("</sheetData>", "\n</sheetData  >")
            .replace("</worksheet>", &format!("{EXT}</worksheet>"));
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        if edit {
            book.sheets[0].set(123, 0, number(7788.));
        }
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        let raw = xml(&path, PART);
        assert!(raw.contains(marker) && raw.contains(EXT));
        let back = xlsx::load(&path).unwrap();
        assert_eq!(
            back.sheet(0).value(123, 0),
            Value::Number(if edit { 7788. } else { 124. })
        );
        assert_eq!(back.sheet(0).len(), 26_000);
        assert_eq!(back.sheet(0).dv.len(), 1);
    }
}

#[test]
fn restored_chart_requires_its_source_even_when_the_series_was_loaded() {
    use sheetcore::charts::{Chart, ChartKind, Series};
    let dir = tempfile::tempdir().unwrap();
    for with_ext in [false, true] {
        let path = dir.path().join(format!("chart-{with_ext}.xlsx"));
        let mut book = report_seed();
        let sheet = &mut book.sheets[1];
        for (r, c, text) in [(0, 1, "Sales"), (1, 0, "Apr"), (2, 0, "May")] {
            sheet.set(
                r,
                c,
                Cell {
                    value: Value::Text(text.into()),
                    formula: None,
                },
            );
        }
        sheet.set(1, 1, number(18.));
        sheet.set(2, 1, number(28.));
        sheet.charts.push(Chart {
            kind: ChartKind::Column,
            title: "Q2".into(),
            anchor: (1, 4, 16, 12),
            series: vec![Series {
                name: "Sales".into(),
                cats: vec!["Apr".into(), "May".into()],
                vals: vec![18., 28.],
                name_ref: "'Report'!$B$1".into(),
                cat_ref: "'Report'!$A$2:$A$3".into(),
                val_ref: "'Report'!$B$2:$B$3".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        sheet.charts_dirty = true;
        xlsx::save_atomic(&path, &book).unwrap();
        if with_ext {
            let part = &sheet_targets(&path).unwrap()["Report"];
            let raw = xml(&path, part).replace("</worksheet>", &format!("{EXT}</worksheet>"));
            append_entry(&path, part, raw.as_bytes()).unwrap();
        }
        let mut book = xlsx::load(&path).unwrap();
        assert!(!book.load_incomplete);
        assert_eq!(book.sheet(1).charts.len(), 1);
        let mut undo = UndoStack::new();
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        save(&path, &mut book);
        let last = std::fs::read(&path).unwrap();
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        let message = format!("{:#}", xlsx::save_atomic(&path, &book).unwrap_err());
        let subject = if with_ext { "extLst" } else { "图表" };
        assert!(
            message.contains("Report") && message.contains(subject),
            "{message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), last);
        assert_eq!(book.sheet(1).charts.len(), 1);
        assert_eq!(book.sheet(1).value(2, 1), Value::Number(28.));
    }
}

#[test]
fn restored_note_and_validation_must_roundtrip_before_rebuilding() {
    let dir = tempfile::tempdir().unwrap();
    for variant in [
        "utf16",
        "attribute",
        "size",
        "rgb",
        "shape",
        "prompt",
        "height",
        "width",
    ] {
        let path = dir.path().join(format!("note-{variant}.xlsx"));
        let mut seed = report_seed();
        if !matches!(variant, "prompt" | "height" | "width") {
            put_note(&mut seed.sheets[1], "stored");
        }
        xlsx::save_atomic(&path, &seed).unwrap();
        let part = match variant {
            "prompt" | "height" | "width" => "xl/worksheets/sheet2.xml",
            "shape" => "xl/drawings/vmlDrawing1.vml",
            _ => "xl/comments1.xml",
        };
        let prior = xml(&path, part);
        let raw = match variant {
            "utf16" => [0xff, 0xfe].into_iter().chain(
                prior.replace("UTF-8", "UTF-16").encode_utf16().flat_map(u16::to_le_bytes)
            ).collect::<Vec<u8>>(),
            "attribute" => prior.replace("<comment ", r#"<comment xmlns:m="urn:m" m:custom="keep" "#).into_bytes(),
            "size" => prior.replace(r#"<sz val="9"/>"#, r#"<sz val="18"/>"#).into_bytes(),
            "rgb" => prior.replace(r#"<color indexed="81"/>"#, r#"<color rgb="FF0000FF"/>"#).into_bytes(),
            "shape" => prior.replace("width:108pt", "width:216pt").into_bytes(),
            "height" => prior.replace(r#"defaultRowHeight="15""#, r#"defaultRowHeight="24""#).into_bytes(),
            "width" => prior.replace(r#"defaultRowHeight="15""#, r#"defaultRowHeight="15" defaultColWidth="17""#).into_bytes(),
            "prompt" => prior.replace("<printOptions ", r#"<dataValidations count="1"><dataValidation showInputMessage="1" prompt="Enter amount" sqref="B2"/></dataValidations><printOptions "#).into_bytes(),
            _ => unreachable!(),
        };
        assert_ne!(raw, prior.as_bytes(), "{variant}");
        append_entry(&path, part, &raw).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        assert!(!book.load_incomplete, "{variant}");
        let mut undo = UndoStack::new();
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        save(&path, &mut book);
        let prior_save = std::fs::read(&path).unwrap();
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        let cause = match variant {
            "prompt" => "数据验证",
            "height" => "行高",
            "width" => "列宽",
            _ => "批注",
        };
        let message = format!("{:#}", xlsx::save_atomic(&path, &book).unwrap_err());
        assert!(
            message.contains("Report") && message.contains(cause),
            "{variant}: {message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), prior_save);
        assert_eq!(book.sheet(1).value(0, 0), Value::Number(77.));
    }
}

#[test]
fn restored_native_picture_requires_an_exact_drawing_and_media_match() {
    use sheetcore::pic::Picture;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    // A complete synthetic 1×1 PNG, including the encoded pixel.
    let png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    for kind in [
        "normal",
        "before",
        "after",
        "stored",
        "stored-edited",
        "drawing-attribute",
        "sheet-extension",
    ] {
        let path = dir.path().join(format!("picture-{kind}.xlsx"));
        let mut seed = report_seed();
        seed.sheets[1].pictures.push(Picture {
            rect: (1, 1, 4, 3),
            part: sheetcore::pic_write::memory_part(&png, "png"),
            data: Some(Arc::new(png.clone())),
            ext: "png".into(),
            name: "LazyPic".into(),
            ..Default::default()
        });
        seed.sheets[1].pictures_dirty = true;
        if kind.starts_with("stored") {
            put_note(&mut seed.sheets[1], "stored");
        }
        xlsx::save_atomic(&path, &seed).unwrap();
        if matches!(kind, "drawing-attribute" | "sheet-extension") {
            let (part, before, after) = if kind == "drawing-attribute" {
                (
                    "xl/drawings/drawing1.xml",
                    "<xdr:pic>",
                    r#"<xdr:pic xmlns:m="urn:m" m:custom="keep">"#.to_owned(),
                )
            } else {
                (
                    "xl/worksheets/sheet2.xml",
                    "</worksheet>",
                    format!("{EXT}</worksheet>"),
                )
            };
            let source = xml(&path, part);
            assert!(source.contains(before));
            append_entry(&path, part, source.replace(before, &after).as_bytes()).unwrap();
        }
        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.sheet(1).pictures.len(), 1);
        assert!(book.sheet(1).pictures[0].data.is_none());
        if kind == "before" {
            put_note(&mut book.sheets[1], kind);
        }
        let mut undo = UndoStack::new();
        assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
        save(&path, &mut book);
        let last = std::fs::read(&path).unwrap();
        undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        assert_eq!(book.sheet(1).pictures[0].data.as_deref(), Some(&png));
        if matches!(kind, "after" | "stored-edited" | "drawing-attribute") {
            put_note(&mut book.sheets[1], kind);
        }
        if matches!(
            kind,
            "normal" | "before" | "after" | "stored" | "stored-edited"
        ) {
            save(&path, &mut book);
            let back = xlsx::load(&path).unwrap();
            assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
            assert_eq!(back.sheet(1).pictures.len(), 1);
            let pic = &back.sheet(1).pictures[0];
            assert_eq!(pic.rect, (1, 1, 4, 3));
            assert_eq!(pic.name, "LazyPic");
            assert_eq!(back.read_picture_bytes(pic).as_ref(), Some(&png));
            if kind != "normal" {
                let key = sheetcore::model::CellRef::new(3, 2);
                assert_eq!(back.sheet(1).notes.get(&key).unwrap().text, kind);
            }
        } else {
            let message = format!("{:#}", xlsx::save_atomic(&path, &book).unwrap_err());
            let what = if kind == "drawing-attribute" {
                "图片"
            } else {
                "extLst"
            };
            assert!(
                message.contains("Report") && message.contains(what),
                "{message}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), last);
        }
    }
}

#[test]
fn restored_sheet_binds_a_save_that_finished_after_the_delete() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["unchanged", "other", "same", "note", "undo-while-saving"] {
        let path = dir.path().join(format!("interleaved-{mode}.xlsx"));
        let mut seed = report_seed();
        if mode == "note" {
            put_note(&mut seed.sheets[1], "saved");
        }
        xlsx::save_atomic(&path, &seed).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        if mode == "same" {
            book.sheets[1].set(0, 0, number(82.));
        } else if mode == "other" {
            book.sheets[0].set(1, 3, number(97.));
        }
        let mut undo = UndoStack::new();
        if mode == "undo-while-saving" {
            assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
            let (receipt, _) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
            undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
            receipt.adopt_document(&mut book, &path, true);
        } else {
            let (receipt, _) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
            assert!(undo.delete_sheet(&mut book, 1, (1, 0, 0)));
            receipt.adopt_document(&mut book, &path, true);
            save(&path, &mut book);
            undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        }
        assert_eq!(xlsx::load(&path).unwrap().sheets.len(), 1);
        if mode == "note" {
            put_note(&mut book.sheets[1], "changed");
        }
        save(&path, &mut book);
        let back = xlsx::load(&path).unwrap();
        assert_eq!(
            back.sheet(1).value(0, 0),
            Value::Number(if mode == "same" { 82. } else { 77. })
        );
        if mode == "other" {
            assert_eq!(back.sheet(0).value(1, 3), Value::Number(97.));
        } else if mode == "note" {
            let key = sheetcore::model::CellRef::new(3, 2);
            assert_eq!(back.sheet(1).notes.get(&key).unwrap().text, "changed");
        }
    }
}
