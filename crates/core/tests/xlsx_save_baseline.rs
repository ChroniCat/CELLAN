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
fn worksheet_comment_across_zip_refill_keeps_the_entire_grid() {
    use std::{fs::File, io::Write as _};
    use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("blank.xlsx");
    xlsx::save_atomic(&base, &Workbook::new_blank()).unwrap();
    let mut archive = ZipArchive::new(File::open(base).unwrap()).unwrap();
    let padding = "Inventory. ".repeat(110);
    let row = |r: usize, len: usize| {
        let head = format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>"#);
        let tail = "</t></is></c></row>";
        format!("{head}{}{tail}", &padding[..len - head.len() - tail.len()])
    };
    // Hold the sheet length constant. The first ZIP block ends inside the
    // comment in the last case. All three sheets use the large-sheet reader.
    for (marker, shift) in [("</row>", 128), ("rowend", 0), ("</row>", 0)] {
        let mut data = format!(r#"<worksheet xmlns="{NS}"><sheetData>"#);
        for r in 1..64 {
            data.push_str(&row(r, 1024));
        }
        let comment = r#"<row r="65"><!-- A row ends with the literal "#;
        data.push_str(&row(64, 65_538 - shift - data.len() - comment.len()));
        data.push_str(comment);
        data.push_str(marker);
        data.push_str(r#" in this example --><c r="A65"><v>7</v></c></row>"#);
        data.push_str(&row(66, 1024 + shift));
        for r in 67..1026 {
            data.push_str(&row(r, 1024));
        }
        data.push_str(r#"<row r="1026"><c r="A1026"><v>9</v></c></row></sheetData></worksheet>"#);
        assert_eq!(data.len(), 1_048_702);
        roxmltree::Document::parse(&data).unwrap();
        for method in [CompressionMethod::Stored, CompressionMethod::Deflated] {
            let path = dir.path().join(format!("grid-{method:?}-{shift}-{}.xlsx", marker == "rowend"));
            let mut out = ZipWriter::new(File::create(&path).unwrap());
            for index in 0..archive.len() {
                let entry = archive.by_index(index).unwrap();
                if entry.name().unwrap() == PART {
                    out.start_file(PART, SimpleFileOptions::default().compression_method(method)).unwrap();
                    out.write_all(data.as_bytes()).unwrap();
                } else {
                    out.raw_copy_file(entry).unwrap();
                }
            }
            drop(out.finish().unwrap());
            let control = std::sync::Arc::new(xlsx::LoadControl::new());
            let (book, diag) = xlsx::load_diag_with_control(&path, Some(control)).unwrap();
            assert!(diag.is_complete() && !book.load_incomplete, "{path:?} {:?}", diag.problems);
            assert_eq!(book.sheet(0).len(), 1026);
            assert_eq!(book.sheet(0).value(64, 0), Value::Number(7.));
            assert_eq!(book.sheet(0).value(1025, 0), Value::Number(9.));
        }
    }
}

#[test]
fn mixed_si_end_space_preserves_indices_and_recalc() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Text("East".into()), formula: None });
    let sheet = format!(
        r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1" t="s"><v>1</v></c><c r="B1"><f>IF(A1="East",112,779)</f><v>112</v></c></row></sheetData></worksheet>"#
    );
    for (i, (first, rest)) in [("", ""), (" ", " "), (" ", ""), ("\t\r\n", "")].into_iter().enumerate() {
        let path = dir.path().join(format!("strings-{i}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let sst = format!(
            r#"<sst xmlns="{NS}"><si><t>West</t></si{first}><si><t>East</t></si{rest}><si><t>South</t></si{rest}></sst>"#
        );
        append_entry(&path, "xl/sharedStrings.xml", sst.as_bytes()).unwrap();
        append_entry(&path, PART, sheet.as_bytes()).unwrap();
        let (mut book, diag) = xlsx::load_diag(&path).unwrap();
        assert!(diag.is_complete() && !book.load_incomplete);
        assert_eq!(book.sheet(0).value(0, 1), Value::Number(112.));
        sheetcore::formula::recalc_all_force(&mut book);
        assert_eq!(book.sheet(0).value(0, 0), Value::Text("East".into()), "{sst}");
        assert_eq!(book.sheet(0).value(0, 1), Value::Number(112.), "{sst}");
    }
}

#[test]
fn shared_string_scopes_and_text_instructions_preserve_indices_and_amounts() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Text("East".into()), formula: None });
    let sheet = format!(
        r#"<worksheet xmlns="{NS}"><sheetData><row r="1">
        <c r="A1" t="s"><v>1</v></c><c r="B1"><f>IF(A1="East",112,779)</f><v>112</v></c>
        <c r="C1" t="s"><v>2</v></c><c r="D1" t="inlineStr"><is><t>A<?sample </row> ?>B<![CDATA[</row>]]></t></is></c>
        </row></sheetData></worksheet>"#
    );
    for (i, middle) in [
        r#"<si><t>East</t><v:si></v:si><v:si/></si>"#.to_owned(),
        r#"<v:si><v:t>South</v:t></v:si><s:si><s:t>East</s:t></s:si >"#.to_owned(),
        format!(r#"<si xmlns="urn:other"><t>West</t></si><a:si xmlns:a="{NS}"><a:t>E<?sample </a:si> ?>a<![CDATA[st]]></a:t><v:t>Other</v:t></a:si>"#),
    ].into_iter().enumerate() {
        let path = dir.path().join(format!("scope-{i}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let sst = format!(
            r#"<sst xmlns="{NS}" xmlns:s="{NS}" xmlns:v="urn:other"
            xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v">
            <si><t>West</t></si >{middle}<si><t>South</t></si></sst>"#
        );
        append_entry(&path, "xl/sharedStrings.xml", sst.as_bytes()).unwrap();
        append_entry(&path, PART, sheet.as_bytes()).unwrap();
        let check = || {
            let (mut book, diag) = xlsx::load_diag(&path).unwrap();
            assert!(diag.is_complete() && !book.load_incomplete, "{middle}");
            assert_eq!(book.sheet(0).value(0, 1), Value::Number(112.));
            sheetcore::formula::recalc_all_force(&mut book);
            assert_eq!(book.sheet(0).value(0, 0), Value::Text("East".into()), "{middle}");
            assert_eq!(book.sheet(0).value(0, 1), Value::Number(112.));
            assert_eq!(book.sheet(0).value(0, 2), Value::Text("South".into()));
            assert_eq!(book.sheet(0).value(0, 3), Value::Text("AB</row>".into()));
            let previews = sheetcore::backup::vault::preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
            assert_eq!(previews[0].rows[0], ["East", "112", "South", "AB</row>"], "{middle}");
            book
        };
        let mut book = check();
        book.sheets[0].set(1, 0, number(42.));
        save(&path, &mut book);
        assert_eq!(check().sheet(0).value(1, 0), Value::Number(42.));
    }
}

#[test]
fn delta_mixed_row_end_space_writes_each_row_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    for r in 0..3 {
        seed.sheets[0].set(r, 0, number(f64::from((r + 1) * 11)));
    }
    for (i, close) in ["</row>", "</row >", "</row\t>", "</row\r\n>"].into_iter().enumerate() {
        let path = dir.path().join(format!("rows-{i}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let original = xml(&path, PART).replacen("</row>", close, 1);
        append_entry(&path, PART, original.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.sheet(0).value(1, 0), Value::Number(22.));
        book.sheets[0].set(1, 1, number(9.));
        let saved = dir.path().join(format!("out-{i}.xlsx"));
        let receipt = xlsx::save_atomic_with_receipt(&saved, &book).unwrap();
        assert!(receipt.used_cell_delta);

        // A cell lookup can hide duplicate rows. A sequential reader needs
        // both cells in the same second row, exactly once and in order.
        let raw = xml(&saved, PART);
        let doc = roxmltree::Document::parse(&raw).unwrap();
        let rows: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name((NS, "row")))
            .collect();
        let row_numbers: Vec<_> = rows.iter().map(|r| r.attribute("r").unwrap()).collect();
        assert_eq!(row_numbers, ["1", "2", "3"], "{raw}");
        let cells: Vec<_> = rows[1]
            .children()
            .filter(|n| n.has_tag_name((NS, "c")))
            .map(|c| {
                let value = c.children().find(|n| n.has_tag_name((NS, "v"))).unwrap();
                (c.attribute("r").unwrap(), value.text().unwrap().parse::<f64>().unwrap())
            })
            .collect();
        assert_eq!(cells, [("A2", 22.), ("B2", 9.)]);
        let back = xlsx::load(&saved).unwrap();
        assert_eq!(back.sheet(0).value(1, 0), Value::Number(22.));
        assert_eq!(back.sheet(0).value(1, 1), Value::Number(9.));
    }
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
fn expansion_uses_the_dimension_namespace_and_keeps_it_on_validation_resave() {
    let dir = tempfile::tempdir().unwrap();
    for (i, (rows, dim)) in [
        (128, format!(r#"<a:dimension xmlns:a="{NS}" ref="A1:A128"/>"#)),
        (32_768, r#"<q:dimension ref="A1:A32768"></q:dimension>"#.to_owned()),
    ].into_iter().enumerate() {
        let path = dir.path().join(format!("bounds-{i}.xlsx"));
        drop(grid(&path, rows, "<!-- example <sheetData/> -->"));
        let shadow = r#"<q:dimension xmlns:q="urn:other" ref="Y8"/>"#;
        let raw = xml(&path, PART)
            .replacen("<worksheet ", &format!(
                r#"<worksheet xmlns:q="{NS}" xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v" "#
            ), 1)
            .replace(&format!(r#"<dimension ref="A1:A{rows}"/>"#), &format!("{shadow}{dim}"));
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        book.sheets[0].set(32_999, 25, number(438.));
        let (receipt, _) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
        assert!(receipt.used_cell_delta);
        receipt.adopt_document(&mut book, &path, true);
        let check = || {
            let raw = xml(&path, PART);
            assert!(raw.contains(shadow) && raw.contains("<!-- example <sheetData/> -->"));
            let doc = roxmltree::Document::parse(&raw).unwrap();
            let dims: Vec<_> = doc.root_element().children()
                .filter(|e| e.has_tag_name((NS, "dimension")))
                .map(|e| e.attribute("ref").unwrap()).collect();
            assert_eq!(dims, ["A1:Z33000"]);
        };
        check();
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        check();
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).value(32_999, 25), Value::Number(438.));
        assert_eq!(back.sheet(0).len(), rows as usize + 1);
        assert_eq!(back.sheet(0).dv.len(), 1);
    }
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
        // M0 still refuses to reconstruct opaque metadata when the user
        // also edits it. A verified raw restore can keep an untouched part.
        let mut edited = book.clone();
        put_note(&mut edited.sheets[1], "edited");
        let message = format!("{:#}", xlsx::save_atomic(&path, &edited).unwrap_err());
        assert!(
            message.contains("Report") && message.contains(cause),
            "{variant}: {message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), prior_save);
        assert_eq!(book.sheet(1).value(0, 0), Value::Number(77.));
        save(&path, &mut book);
        assert_eq!(read_part_file(&path, part).unwrap(), raw, "{variant}");
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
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
        // A worksheet extension and unmodified drawing can now return as
        // originals. Keep the refusal control for a simultaneous note edit.
        if kind != "drawing-attribute" {
            save(&path, &mut book);
            let back = xlsx::load(&path).unwrap();
            assert_eq!(back.sheet(1).value(0, 0), Value::Number(77.));
            assert_eq!(back.sheet(1).pictures.len(), 1);
            let pic = &back.sheet(1).pictures[0];
            assert_eq!(pic.rect, (1, 1, 4, 3));
            assert_eq!(pic.name, "LazyPic");
            assert_eq!(back.read_picture_bytes(pic).as_ref(), Some(&png));
            if kind == "sheet-extension" {
                let part = &sheet_targets(&path).unwrap()["Report"];
                assert_eq!(xml(&path, part).matches(EXT).count(), 1);
            } else if kind != "normal" {
                let key = sheetcore::model::CellRef::new(3, 2);
                assert_eq!(back.sheet(1).notes.get(&key).unwrap().text, kind);
            }
        } else {
            let message = format!("{:#}", xlsx::save_atomic(&path, &book).unwrap_err());
            assert!(
                message.contains("Report") && message.contains("图片"),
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

// XML name and text boundaries shared by the reader and the save paths.
#[test]
fn dimension_after_stream_decline_preserves_foreign_scope() {
    let dir = tempfile::tempdir().unwrap();
    for (i, close) in ["</sheetData>", "</sheetData >"].iter().enumerate() {
        let path = dir.path().join(format!("dim-{i}.xlsx"));
        drop(grid(&path, 128, ""));
        let raw = xml(&path, PART)
            .replacen("<worksheet ", r#"<worksheet xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v" "#, 1)
            .replacen("<dimension ", r#"<v:dimension ref="Y8"/><dimension "#, 1)
            .replace("</sheetData>", close);
        roxmltree::Document::parse(&raw).unwrap();
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        book.sheets[0].set(32_999, 25, number(438.));
        let (receipt, _) = xlsx::save_snapshot_with_receipt(&path, book.clone()).unwrap();
        eprintln!("case {i} used_cell_delta={}", receipt.used_cell_delta);
        receipt.adopt_document(&mut book, &path, true);
        let inspect = || {
            let data = xml(&path, PART);
            let doc = roxmltree::Document::parse(&data).unwrap();
            let dims: Vec<_> = doc
                .root_element()
                .children()
                .filter(|n| n.has_tag_name("dimension"))
                .map(|n| {
                    (
                        n.tag_name().namespace().unwrap_or_default().to_owned(),
                        n.attribute("ref").unwrap().to_owned(),
                    )
                })
                .collect();
            let reread = xlsx::load(&path).unwrap();
            assert_eq!(reread.sheet(0).value(32_999, 25), Value::Number(438.));
            dims
        };
        let first = inspect();
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        let second = inspect();
        let expected = vec![
            ("urn:other".to_owned(), "Y8".to_owned()),
            (NS.to_owned(), "A1:Z33000".to_owned()),
        ];
        assert_eq!((&first, &second), (&expected, &expected), "case {i}");
        assert_eq!(xlsx::load(&path).unwrap().sheet(0).dv.len(), 1);
    }
}

#[test]
fn row_alias_and_local_height_survive_a_cell_edit() {
    let dir = tempfile::tempdir().unwrap();
    for p in ["", "q:"] {
        let path = dir.path().join(format!("alias-{}.xlsx", p.len()));
        drop(grid(&path, 128, ""));
        let raw = xml(&path, PART)
            .replacen("<worksheet ", &format!(r#"<worksheet xmlns:q="{NS}" "#), 1)
            .replacen(
                r#"<row r="1">"#,
                &format!(r#"<{p}row r="1" ht="17" customHeight="1">"#),
                1,
            )
            .replacen("</row>", &format!("</{p}row >"), 1);
        roxmltree::Document::parse(&raw).unwrap();
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.sheet(0).value(0, 0), Value::Number(1.));
        book.sheets[0].set(0, 0, number(500.));
        save(&path, &mut book);
        let data = xml(&path, PART);
        let doc = roxmltree::Document::parse(&data).unwrap();
        let rows: Vec<_> = doc
            .descendants()
            .filter(|n| n.has_tag_name((NS, "row")))
            .collect();
        assert_eq!(rows.len(), 128);
        assert_eq!(
            rows[0].attribute("ht").and_then(|v| v.parse::<f64>().ok()),
            Some(17.)
        );
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).value(0, 0), Value::Number(500.));
        assert_eq!(back.sheet(0).value(127, 0), Value::Number(128.));
    }
}

#[test]
fn grid_local_alias_and_shadowed_row_keep_native_cell_uris_on_resave() {
    let dir = tempfile::tempdir().unwrap();
    for case in 0..3 {
        let path = dir.path().join(format!("native-{case}.xlsx"));
        drop(grid(&path, 128, ""));
        let mut raw = xml(&path, PART);
        let first = r#"<row r="1"><c r="A1"><v>1</v></c></row>"#;
        match case {
            0 => {
                raw = raw
                    .replacen("<sheetData>", &format!(r#"<sheetData xmlns:q="{NS}">"#), 1)
                    .replacen(first, r#"<q:row r="1" ht="17" customHeight="1"><c r="A1"><v>1</v></c></q:row >"#, 1);
            }
            1 => {
                raw = raw
                    .replacen("<worksheet ", &format!(r#"<worksheet xmlns:q="{NS}" "#), 1)
                    .replacen(first, r#"<q:row xmlns="urn:other" r="1" ht="17" customHeight="1"><q:c r="A1"><q:v>1</q:v></q:c></q:row >"#, 1);
            }
            _ => {
                // Both the grid and its children need a non-default prefix.
                // A newly added row must also use the grid's native namespace.
                raw = raw
                    .replacen("<sheetData>", &format!(r#"<q:sheetData xmlns:q="{NS}" xmlns="urn:other">"#), 1)
                    .replacen("</sheetData>", "</q:sheetData>", 1)
                    .replacen(first, r#"<row r="1" ht="17" customHeight="1"><c r="A1"><v>1</v></c></row>"#, 1)
                    .replace("<row ", "<q:row ").replace("</row>", "</q:row>")
                    .replace("<c ", "<q:c ").replace("</c>", "</q:c>")
                    .replace("<v>", "<q:v>").replace("</v>", "</q:v>");
            }
        }
        roxmltree::Document::parse(&raw).unwrap();
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        assert!(!book.load_incomplete);
        assert_eq!(book.sheet(0).value(0, 0), Value::Number(1.));
        for (round, amount) in [500., 617.].into_iter().enumerate() {
            book.sheets[0].set(0, 0, number(amount));
            if round == 1 {
                book.sheets[0].set(128, 0, number(129.));
            }
            save(&path, &mut book);
            let data = xml(&path, PART);
            let doc = roxmltree::Document::parse(&data).unwrap();
            let native = doc.root_element().children()
                .find(|n| n.has_tag_name((NS, "sheetData"))).unwrap();
            let rows: Vec<_> = native.children().filter(|n| n.has_tag_name((NS, "row"))).collect();
            assert_eq!(rows.len(), 128 + round);
            assert_eq!(rows[0].attribute("ht").and_then(|x| x.parse::<f64>().ok()), Some(17.));
            for (idx, row) in rows.iter().enumerate() {
                let cell = row.children().find(|n| n.has_tag_name((NS, "c"))).unwrap();
                assert_eq!(cell.attribute("r").unwrap(), format!("A{}", idx + 1));
                let v = cell.children().find(|n| n.has_tag_name((NS, "v"))).unwrap();
                let expected = if idx == 0 { amount } else { (idx + 1) as f64 };
                assert_eq!(v.text().unwrap().parse::<f64>().unwrap(), expected);
            }
            let back = xlsx::load(&path).unwrap();
            assert!(!back.load_incomplete);
            assert_eq!(back.sheet(0).value(0, 0), Value::Number(amount));
            assert_eq!(back.sheet(0).value(127 + round as u32, 0), Value::Number(128. + round as f64));
        }
    }
}

#[test]
fn foreign_grid_and_row_remain_inert_across_buffered_and_streamed_edits() {
    let dir = tempfile::tempdir().unwrap();
    let alien = r#"<v:sheetData><v:row r="8"><v:c r="Y8"><v:v>908</v:v></v:c></v:row></v:sheetData>"#;
    let other = r#"<row xmlns="urn:other" r="3"><c r="Y3"><v>903</v></c></row>"#;
    for streamed in [false, true] {
        let path = dir.path().join(format!("foreign-{streamed}.xlsx"));
        drop(grid(&path, 128, ""));
        let mut raw = xml(&path, PART)
            .replacen("<worksheet ", r#"<worksheet xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v" "#, 1)
            .replacen("<sheetData>", &format!("{alien}<sheetData>"), 1)
            .replacen("</row>", &format!("</row>{other}"), 1);
        if streamed {
            raw = raw.replacen("</worksheet>", &format!("<!--{}--></worksheet>", "p".repeat(1 << 20)), 1);
        }
        roxmltree::Document::parse(&raw).unwrap();
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let check = |book: &Workbook, amount: f64| {
            assert!(!book.load_incomplete);
            assert_eq!(book.sheet(0).len(), 128);
            assert_eq!(book.sheet(0).value(2, 0), Value::Number(amount));
            assert_eq!(book.sheet(0).value(2, 24), Value::Empty);
            assert_eq!(book.sheet(0).value(7, 24), Value::Empty);
            let previews = sheetcore::backup::vault::preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
            assert_eq!(previews.len(), 1);
            let first = &previews[0];
            assert_eq!(first.name, book.sheet(0).name);
            assert_eq!(first.start_row, 1);
            assert_eq!(first.headers, ["A"]);
            assert_eq!(first.rows.len(), 6);
            assert_eq!(first.rows[0], ["1"]);
            assert_eq!(first.rows[2][0], amount.to_string());
            assert_eq!(first.rows[5], ["6"]);
        };
        let mut book = xlsx::load(&path).unwrap();
        check(&book, 3.);
        book.sheets[0].set(2, 0, number(512.));
        save(&path, &mut book);
        let data = xml(&path, PART);
        let doc = roxmltree::Document::parse(&data).unwrap();
        let root = doc.root_element();
        assert_eq!(root.children().filter(|n| n.has_tag_name((NS, "sheetData"))).count(), 1);
        let native = root.children().find(|n| n.has_tag_name((NS, "sheetData"))).unwrap();
        let decoy = root.children().find(|n| n.has_tag_name(("urn:other", "sheetData"))).unwrap();
        assert_eq!(&data[decoy.range()], alien);
        let row = native.children().find(|n| n.has_tag_name(("urn:other", "row"))).unwrap();
        assert_eq!(&data[row.range()], other);
        let r3 = native.children().find(|n| n.has_tag_name((NS, "row")) && n.attribute("r") == Some("3")).unwrap();
        let a3 = r3.children().find(|n| n.has_tag_name((NS, "c")) && n.attribute("r") == Some("A3")).unwrap();
        let value = a3.children().find(|n| n.has_tag_name((NS, "v"))).unwrap();
        assert_eq!(value.text().unwrap().parse::<f64>().unwrap(), 512.);
        check(&xlsx::load(&path).unwrap(), 512.);
    }
}

#[test]
fn validation_precedes_an_aliased_native_sparkline_container() {
    use sheetcore::sparkline::Sparkline;
    let dir = tempfile::tempdir().unwrap();
    for (i, ext) in ["<extLst/>".to_owned(), format!(r#"<a:extLst xmlns:a="{NS}"/>"#)]
        .iter()
        .enumerate()
    {
        let path = dir.path().join(format!("spark-order-{i}.xlsx"));
        drop(grid(&path, 128, ""));
        let raw = xml(&path, PART).replace("</worksheet>", &format!("{ext}</worksheet>"));
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        book.sheets[0].sparklines.push(Sparkline {
            c: 2,
            rect: (0, 0, 1, 0),
            ..Default::default()
        });
        book.sheets[0].sparklines_dirty = true;
        save(&path, &mut book);
        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.sheet(0).sparklines.len(), 1);
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        let data = xml(&path, PART);
        let doc = roxmltree::Document::parse(&data).unwrap();
        let names: Vec<_> = doc
            .root_element()
            .children()
            .filter(|n| n.has_tag_name((NS, "dataValidations")) || n.has_tag_name((NS, "extLst")))
            .map(|n| n.tag_name().name())
            .collect();
        assert_eq!(names, ["dataValidations", "extLst"], "case {i}");
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).sparklines.len(), 1);
        assert_eq!(back.sheet(0).dv.len(), 1);
    }
}

#[test]
fn validation_keeps_quoted_root_attribute_on_clean_shell() {
    let dir = tempfile::tempdir().unwrap();
    for (i, marker) in ["A&gt;B", "A>B"].iter().enumerate() {
        let path = dir.path().join(format!("shell-{i}.xlsx"));
        drop(grid(&path, 32_768, ""));
        let raw = xml(&path, PART)
            .replacen("<worksheet ", &format!(r#"<worksheet xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v" v:marker="{marker}" "#), 1)
            .replace("</worksheet>", "<extLst/></worksheet>");
        roxmltree::Document::parse(&raw).unwrap();
        assert!(raw.len() > 1024 * 1024);
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        add_validation(&mut book.sheets[0]);
        save(&path, &mut book);
        let data = xml(&path, PART);
        let doc = roxmltree::Document::parse(&data).unwrap();
        assert_eq!(doc.root_element().attribute(("urn:other", "marker")), Some("A>B"));
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheet(0).dv.len(), 1);
        assert_eq!(back.sheet(0).value(32_767, 0), Value::Number(32_768.));
    }
}

#[test]
fn sparkline_anchor_character_data_survives_adding_another() {
    use sheetcore::sparkline::{Sparkline, groups_xml};
    let dir = tempfile::tempdir().unwrap();
    for (i, spelling) in ["C1", "<![CDATA[C1]]>", "C<!--note-->1"].iter().enumerate() {
        let path = dir.path().join(format!("spark-text-{i}.xlsx"));
        let seed = grid(&path, 128, "");
        let spec = |c| Sparkline {
            c,
            rect: (0, 0, 1, 0),
            ..Default::default()
        };
        let group = groups_xml(&[spec(2)], &seed.sheet(0).name);
        assert!(group.contains("<xm:sqref>C1</xm:sqref>"));
        let group = group.replace(
            "<xm:sqref>C1</xm:sqref>",
            &format!("<xm:sqref>{spelling}</xm:sqref>"),
        );
        let raw = xml(&path, PART).replace("</worksheet>", &format!("<extLst>{group}</extLst></worksheet>"));
        roxmltree::Document::parse(&raw).unwrap();
        append_entry(&path, PART, raw.as_bytes()).unwrap();
        let mut book = xlsx::load(&path).unwrap();
        let coords = |b: &Workbook| {
            b.sheet(0)
                .sparklines
                .iter()
                .map(|sp| (sp.r, sp.c))
                .collect::<Vec<_>>()
        };
        let start = coords(&book);
        book.sheets[0].sparklines.push(spec(3));
        book.sheets[0].sparklines_dirty = true;
        save(&path, &mut book);
        let back = xlsx::load(&path).unwrap();
        let data = xml(&path, PART);
        let doc = roxmltree::Document::parse(&data).unwrap();
        let cells: Vec<String> = doc
            .descendants()
            .filter(|n| n.has_tag_name(("http://schemas.microsoft.com/office/excel/2006/main", "sqref")))
            .map(|n| {
                n.children()
                    .filter(|x| x.is_text())
                    .filter_map(|x| x.text())
                    .collect::<String>()
            })
            .collect();
        eprintln!(
            "case {i} before={start:?} stored={cells:?} after={:?}",
            coords(&back)
        );
        assert_eq!(cells, ["C1", "D1"]);
        assert_eq!(start, [(0, 2)]);
        assert_eq!(coords(&back), [(0, 2), (0, 3)]);
    }
}

fn picture_advance(duplicate_row: bool, embed_alias: &str) {
    use sheetcore::pic::{Picture, PicturePlacement};
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0,
        144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0, 3, 1, 1, 0, 24, 221,
        141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    const DRAW: &str = "xl/drawings/drawing1.xml";
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const XDR: &str = "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("src.xlsx");
    let changed = dir.path().join("dst.xlsx");
    let mut book = Workbook::new_blank();
    let part = sheetcore::pic_write::memory_part(PNG, "png");
    book.sheets[0].pictures.push(Picture {
        name: "image".into(),
        rect: (1, 2, 5, 6),
        off: [25, 75, 0, 0],
        placement: PicturePlacement::OneCell {
            width_emu: 960_000,
            height_emu: 840_000,
        },
        part: part.clone(),
        data: Some(std::sync::Arc::new(PNG.to_vec())),
        ext: "png".into(),
        ..Default::default()
    });
    book.sheets[0].pictures_dirty = true;
    xlsx::save(&path, &book).unwrap();
    let raw = xml(&path, DRAW);
    let rid = sheetcore::pic::parse_drawing(&raw)[0].5.clone();
    let other = if duplicate_row { "<v:row>8</v:row>" } else { "" };
    let edit = raw
        .replacen("<xdr:wsDr ", r#"<xdr:wsDr xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v" "#, 1)
        .replacen("<xdr:row>1</xdr:row>", &format!(r#"{other}<local:row xmlns:local="{XDR}">1</local:row>"#), 1)
        .replacen(&format!(r#"r:embed="{rid}""#), &format!(r#"xmlns:{embed_alias}="{REL}" {embed_alias}:embed="{rid}""#), 1);
    let doc = roxmltree::Document::parse(&edit).unwrap();
    assert!(
        doc.descendants()
            .any(|n| n.attribute((REL, "embed")) == Some(rid.as_str()))
    );
    assert!(edit.contains("<local:row "));
    append_entry(&path, DRAW, edit.as_bytes()).unwrap();
    let mut loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheet(0).pictures.len(), 1, "alias={embed_alias}");
    let pic = &mut loaded.sheets[0].pictures[0];
    let original = pic.rect.0;
    pic.rect.0 = 4;
    pic.rect.1 = 7;
    pic.off = [125, 275, 0, 0];
    loaded.sheets[0].pictures_dirty = true;
    loaded.dirty = true;
    xlsx::save(&changed, &loaded).unwrap();
    let result = xml(&changed, DRAW);
    let doc = roxmltree::Document::parse(&result).unwrap();
    let row = doc.descendants().find(|n| n.has_tag_name((XDR, "row"))).unwrap();
    assert_eq!(row.text(), Some("4"));
    if duplicate_row {
        assert!(result.contains(other));
    }
    assert_eq!(read_part_file(&changed, &part).unwrap().as_slice(), PNG);
    let back = xlsx::load(&changed).unwrap();
    assert_eq!(back.sheet(0).pictures.len(), 1);
    let pic = &back.sheet(0).pictures[0];
    assert_eq!((original, pic.rect.0, pic.rect.1), (1, 4, 7));
}

#[test]
fn picture_native_row_keeps_preceding_ignorable_row() {
    picture_advance(false, "k");
    picture_advance(true, "k");
}

#[test]
fn picture_relationship_prefix_may_itself_be_embed() {
    picture_advance(false, "k");
    picture_advance(false, "embed");
}

#[test]
fn chart_relationship_prefix_may_itself_be_id() {
    use sheetcore::charts::{ChartKind, ChartPlacement};
    const DRAW: &str = "xl/drawings/drawing1.xml";
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let dir = tempfile::tempdir().unwrap();
    for alias in ["k", "id"] {
        let source = dir.path().join(format!("chart-{alias}.xlsx"));
        let locked = dir.path().join(format!("chart-{alias}-locked.xlsx"));
        let mut seed = Workbook::new_blank();
        let mut chart = sheetcore::chart_write::chart_from_selection(
            seed.sheet(0),
            &seed.sheet(0).name,
            (0, 0, 2, 1),
            "Sales",
            ChartKind::Column,
        );
        chart.placement = ChartPlacement::default_free();
        chart.lock_aspect = false;
        seed.sheets[0].charts.push(chart);
        seed.sheets[0].charts_dirty = true;
        xlsx::save(&source, &seed).unwrap();
        let raw = xml(&source, DRAW);
        let edit = raw.replacen(" r:id=", &format!(r#" xmlns:{alias}="{REL}" {alias}:id="#), 1);
        assert_ne!(edit, raw);
        let doc = roxmltree::Document::parse(&edit).unwrap();
        assert!(doc.descendants().any(|n| n.attribute((REL, "id")).is_some()));
        append_entry(&source, DRAW, edit.as_bytes()).unwrap();
        let mut book = xlsx::load(&source).unwrap();
        assert_eq!(book.sheet(0).charts.len(), 1, "alias={alias}");
        assert!(!book.sheet(0).charts[0].lock_aspect);
        book.sheets[0].charts[0].lock_aspect = true;
        book.sheets[0].charts_dirty = true;
        book.dirty = true;
        xlsx::save(&locked, &book).unwrap();
        assert!(xlsx::load(&locked).unwrap().sheet(0).charts[0].lock_aspect);
    }
}

#[test]
fn vault_preview_keeps_native_sst_indices_aliases_and_inline_runs() {
    use sheetcore::backup::vault::preview_ooxml_file;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Text("East".into()), formula: None });
    let path = dir.path().join("sales.xlsx");
    xlsx::save_atomic(&path, &seed).unwrap();
    // The preview list must use the same workbook parent as the target map.
    let wb = xml(&path, "xl/workbook.xml");
    let at = wb.rfind("</workbook>").unwrap();
    let ext = r#"<v:info xmlns:v="urn:other"><sheet name="Other"/></v:info>"#;
    let wb = format!("{}{ext}{}", &wb[..at], &wb[at..]);
    append_entry(&path, "xl/workbook.xml", wb.as_bytes()).unwrap();
    // An ignored wrapper cannot promote its native-looking descendants. Local
    // bindings on the grid, cell, si and r are inherited only within that element.
    let sheet = format!(
        r#"<x:worksheet xmlns:x="{NS}" xmlns="urn:other">
        <box><x:sheetData/></box>
        <x:sheetData xmlns:g="{NS}"><g:row r="4">
        <g:c r="C4" t="s"><g:v>1</g:v></g:c>
        <g:c r="D4" t="inlineStr" xmlns:a="{NS}"><a:is>
          <a:r><a:t>A</a:t></a:r><a:rPh><a:t>phonetic</a:t></a:rPh>
          <a:r xmlns:g="urn:other"><g:t>wrong</g:t><a:t>B</a:t></a:r>
        </a:is></g:c><g:c r="E4"><g:v>17</g:v></g:c>
        </g:row></x:sheetData></x:worksheet>"#
    );
    let sst = format!(
        r#"<x:sst xmlns:x="{NS}"><x:si/><x:si xmlns:b="{NS}">
        <b:r xmlns:c="{NS}"><c:t>North</c:t></b:r><b:rPh><b:t>phonetic</b:t></b:rPh>
        </x:si></x:sst>"#
    );
    append_entry(&path, PART, sheet.as_bytes()).unwrap();
    append_entry(&path, "xl/sharedStrings.xml", sst.as_bytes()).unwrap();
    let views = preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].name, seed.sheet(0).name);
    assert_eq!(views[0].start_row, 4);
    assert_eq!(views[0].headers, ["C", "D", "E"]);
    assert_eq!(views[0].rows[0], ["North", "AB", "17"]);
}

#[test]
fn vault_preview_keeps_split_chinese_text_in_legacy_and_strict_parts() {
    use sheetcore::backup::vault::preview_ooxml_file;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Text("华北".into()), formula: None });
    // Start the first Chinese character at byte 65535. Both streams refill
    // inside the character even though there is no worksheet/SST-sized buffer.
    let split = |prefix: &str, head: &str, tail: &str| {
        let padding = "x".repeat(65535 - prefix.len() - 7 - head.len());
        let result = format!("{prefix}<!--{padding}-->{head}{tail}");
        assert_eq!(&result[65535..], tail);
        result
    };
    for (index, namespace) in ["", "http://purl.oclc.org/ooxml/spreadsheetml/main"].into_iter().enumerate() {
        let path = dir.path().join(format!("split-{index}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let sheet = split(
            &format!(r#"<worksheet xmlns="{namespace}" xmlns:v="urn:other">
                <v:sheetData/><v:box><v:box><sheetData><row r="9"><c r="K9"><v>9</v></c></row></sheetData></v:box></v:box>
                <sheetData><v:row/><row r="4"><c r="A4" t="s"><v>1</v></c><c r="B4" t="inlineStr"><is>"#),
            "<r><t>",
            r#"税&amp;额</t></r><rPh><t>注音</t></rPh><r><t>合<![CDATA[计]]></t></r></is></c></row></sheetData></worksheet>"#,
        );
        let sst = split(
            &format!(r#"<sst xmlns="{namespace}" xmlns:v="urn:other"><si/><v:si/>
                <v:si><v:si><si><t>华南</t></si></v:si></v:si><si>"#),
            "<t>",
            r#"华<?sample </si> ?><![CDATA[北]]></t></si></sst>"#,
        );
        append_entry(&path, PART, sheet.as_bytes()).unwrap();
        append_entry(&path, "xl/sharedStrings.xml", sst.as_bytes()).unwrap();
        let views = preview_ooxml_file(&path, None, 6, 5).unwrap().unwrap();
        assert_eq!(views[0].start_row, 4);
        assert_eq!(views[0].headers, ["A", "B"]);
        assert_eq!(views[0].rows[0], ["华北", "税&额合计"]);
    }
}

#[test]
fn vault_preview_defers_utf16_parts_to_the_workbook_loader() {
    use sheetcore::backup::vault::preview_ooxml_file;
    let dir = tempfile::tempdir().unwrap();
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Text("原值".into()), formula: None });
    let sheet = format!(r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#);
    let sst = format!(r#"<sst xmlns="{NS}"><si><t>原值</t></si></sst>"#);
    for wide_sst in [false, true] {
        let path = dir.path().join(format!("utf16-{wide_sst}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let le: Vec<u8> = [0xff, 0xfe].into_iter().chain(sheet.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let be: Vec<u8> = [0xfe, 0xff].into_iter().chain(sst.encode_utf16().flat_map(u16::to_be_bytes)).collect();
        append_entry(&path, PART, if wide_sst { sheet.as_bytes() } else { &le }).unwrap();
        append_entry(&path, "xl/sharedStrings.xml", if wide_sst { &be } else { sst.as_bytes() }).unwrap();
        assert!(preview_ooxml_file(&path, None, 6, 5).unwrap().is_none());
        let loaded = xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheet(0).value(0, 0), Value::Text("原值".into()));
    }
}

mod metadata_scope {
    use roxmltree::{Document, Node};
    use sheetcore::{Cell, CellRef, Value, Workbook, fixups, formula, patch, xlsx};
    use std::path::Path;

    const META: &str = "xl/metadata.xml";
    const SHEET: &str = "xl/worksheets/sheet1.xml";
    const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const XDA: &str = "http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray";
    const EXTRA: &str = "urn:cellan:fixture:vendor";
    const RICH: &str = "XLRICHVALUE";
    const DYN: &str = "XLDAPR";

    fn xml(path: &Path, part: &str) -> String {
        String::from_utf8(fixups::read_part_file(path, part).unwrap()).unwrap()
    }

    // Deliberately independent of the library's metadata parser and xml_scope.
    fn attr<'a>(node: Node<'a, '_>, key: &str) -> Option<&'a str> {
        node.attributes().find(|a| a.namespace().is_none() && a.name() == key).map(|a| a.value())
    }

    fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Node<'a, 'i> {
        node.children().find(|n| n.has_tag_name((MAIN, name))).unwrap()
    }

    fn set_height(wb: &mut Workbook, count: u32) {
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(f64::from(count)), formula: None });
    }

    fn enter_series(wb: &mut Workbook) {
        wb.sheets[0].set_with_dynamic_declaration(0, 0, Cell {
            value: Value::Empty, formula: Some("=SEQUENCE(B1,1,10,5)".into()),
        }, true);
    }

    fn check_state(wb: &Workbook, rows: u32, rich: bool, stage: &str, faults: &mut Vec<String>) {
        let s = &wb.sheets[0];
        let key = CellRef::new(0, 0);
        let declared = s.is_declared_dynamic_formula(0, 0);
        let shape = s.spill_shapes.get(&key).copied();
        let fixed = s.arrays.iter().find(|(k, _)| *k == key).map(|(_, a)| *a);
        let values: Vec<_> = (0..4).map(|r| s.value(r, 0)).collect();
        let expected: Vec<_> = (0..4).map(|r| {
            if r < rows { Value::Number(10.0 + 5.0 * f64::from(r)) } else { Value::Empty }
        }).collect();
        if s.value(0, 1) != Value::Number(f64::from(rows)) || values != expected {
            faults.push(format!("{stage}: source or A1:A4, expected {expected:?}"));
        }
        if !declared || shape != Some((rows, 1)) || fixed.is_some() {
            faults.push(format!("{stage}: expected a live {rows}x1 spill and no fixed array"));
        }
        if rich && s.value(0, 5) != Value::Error(formula::ErrKind::Calc) {
            faults.push(format!("{stage}: rich value F1 is no longer #CALC!"));
        }
    }

    fn check_parts(path: &Path, rows: u32, rich: bool, shadow: Option<bool>, stage: &str,
                   faults: &mut Vec<String>) {
        let grid = xml(path, SHEET);
        let meta = xml(path, META);
        let worksheet = Document::parse(&grid).unwrap();
        let metadata = Document::parse(&meta).unwrap();
        let root = metadata.root_element();
        assert!(root.has_tag_name((MAIN, "metadata")));
        let types: Vec<_> = child(root, "metadataTypes").children()
            .filter(|n| n.has_tag_name((MAIN, "metadataType"))).collect();
        let slots: Vec<_> = types.iter().map(|n| attr(*n, "name").unwrap()).collect();
        let fake = types[0].attribute((EXTRA, "name"));
        let cells = child(worksheet.root_element(), "sheetData");
        let find_cell = |addr: &str| cells.children().filter(|n| n.has_tag_name((MAIN, "row")))
            .flat_map(|r| r.children())
            .find(|n| n.has_tag_name((MAIN, "c")) && attr(*n, "r") == Some(addr)).unwrap();
        let chain = |cell: Node<'_, '_>, index_key: &str, table: &str| -> Option<(&str, usize)> {
            let idx = attr(cell, index_key)?.parse::<usize>().ok()?.checked_sub(1)?;
            let entry = root.children().find(|n| n.has_tag_name((MAIN, table)))?
                .children().filter(|n| n.has_tag_name((MAIN, "bk"))).nth(idx)?;
            let record = entry.children().find(|n| n.has_tag_name((MAIN, "rc")))?;
            let t = attr(record, "t")?.parse::<usize>().ok()?.checked_sub(1)?;
            let v = attr(record, "v")?.parse::<usize>().ok()?;
            Some((*slots.get(t)?, v))
        };
        let anchor = find_cell("A1");
        let formula = child(anchor, "f");
        let cm = attr(anchor, "cm");
        let reference = attr(formula, "ref");
        let linked = chain(anchor, "cm", "cellMetadata");
        let dynamic = linked.is_some_and(|(name, v)| name == DYN && root.children()
            .filter(|n| n.has_tag_name((MAIN, "futureMetadata")) && attr(*n, "name") == Some(DYN))
            .flat_map(|n| n.children().filter(|n| n.has_tag_name((MAIN, "bk")))).nth(v)
            .is_some_and(|bk| bk.descendants().any(|p| p.has_tag_name((XDA, "dynamicArrayProperties"))
                && matches!(attr(p, "fDynamic"), Some("1" | "true")))));
        let vm = rich.then(|| chain(find_cell("F1"), "vm", "valueMetadata")).flatten();
        let expected: &[&str] = if rich { &[RICH, DYN] } else { &[DYN] };
        if slots != expected || fake != shadow.map(|_| if rich { DYN } else { RICH }) {
            faults.push(format!("{stage}: native metadata types or extension changed"));
        }
        if !dynamic || attr(formula, "t") != Some("array") || reference != Some(format!("A1:A{rows}").as_str()) {
            faults.push(format!("{stage}: broken cm={cm:?} or formula ref={reference:?}"));
        }
        if rich && !matches!(vm, Some((RICH, 0))) {
            faults.push(format!("{stage}: F1.vm no longer references original rich value"));
        }
    }

    fn roundtrip(rich: bool, shadow_before: Option<bool>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.xlsx");
        let mut wb = Workbook::new_blank();
        set_height(&mut wb, 2);
        if rich {
            // Ask the actual writer for a working XLRICHVALUE package, including its rvData parts.
            wb.sheets[0].set(0, 5, Cell { value: Value::Error(formula::ErrKind::Calc), formula: None });
        } else {
            enter_series(&mut wb);
            formula::recalc_all(&mut wb);
        }
        xlsx::save_atomic(&path, &wb).unwrap();
        let clean = xlsx::load(&path).unwrap();
        let mut faults = Vec::new();
        if rich {
            assert_eq!(clean.sheets[0].value(0, 5), Value::Error(formula::ErrKind::Calc));
        } else {
            check_state(&clean, 2, false, "clean", &mut faults);
            assert!(faults.is_empty(), "{faults:?}");
        }
        let mut meta = xml(&path, META);
        let doc = Document::parse(&meta).unwrap();
        let first = child(child(doc.root_element(), "metadataTypes"), "metadataType");
        let native = if rich { RICH } else { DYN };
        assert_eq!(attr(first, "name"), Some(native));
        if let Some(before) = shadow_before {
            let q = first.attributes().find(|a| a.namespace().is_none() && a.name() == "name").unwrap().range();
            let other = if rich { DYN } else { RICH };
            let insertion = format!(r#" xmlns:vendor="{EXTRA}" vendor:name="{other}" "#);
            meta.insert_str(if before { q.start } else { q.end }, &insertion);
            let verified = Document::parse(&meta).unwrap();
            let kind = child(child(verified.root_element(), "metadataTypes"), "metadataType");
            assert_eq!(attr(kind, "name"), Some(native));
            assert_eq!(kind.attribute((EXTRA, "name")), Some(other));
            patch::append_entry(&path, META, meta.as_bytes()).unwrap();
        }
        let mut live = xlsx::load(&path).unwrap();
        if rich {
            if live.sheets[0].value(0, 5) != Value::Error(formula::ErrKind::Calc) {
                faults.push("input: rich F1 #CALC! not read".to_owned());
            }
            enter_series(&mut live);
        } else {
            check_state(&live, 2, false, "input", &mut faults);
            set_height(&mut live, 3);
        }
        let initial = if rich { 2 } else { 3 };
        formula::recalc_all(&mut live);
        check_state(&live, initial, rich, "before-save", &mut faults);
        xlsx::save_atomic_with_receipt(&path, &live).unwrap();
        check_parts(&path, initial, rich, shadow_before, "first", &mut faults);
        let mut back = xlsx::load(&path).unwrap();
        check_state(&back, initial, rich, "reopen", &mut faults);
        set_height(&mut back, 4);
        formula::recalc_all(&mut back);
        check_state(&back, 4, rich, "after-recalc", &mut faults);
        xlsx::save_atomic_with_receipt(&path, &back).unwrap();
        check_parts(&path, 4, rich, shadow_before, "second", &mut faults);
        check_state(&xlsx::load(&path).unwrap(), 4, rich, "reopen-again", &mut faults);
        assert!(faults.is_empty(), "{faults:#?}");
    }

    #[test]
    fn rich_type_ignores_vendor_array_name_when_creating_spill() {
        roundtrip(true, Some(true));
    }

    #[test]
    fn array_type_ignores_vendor_rich_name_when_resizing_spill() {
        roundtrip(false, Some(true));
    }

    #[test]
    fn clean_and_trailing_vendor_names_keep_array_and_value_slots() {
        for before in [None, Some(false)] {
            for rich in [true, false] {
                roundtrip(rich, before);
            }
        }
    }
}

#[cfg(test)]
#[path = "xml12/package.rs"]
mod xml12_package;

#[cfg(test)]
mod xml12_encoding {
    use super::*;

    // #196
    #[test]
    fn bom_boundary_works_in_stored_and_deflated_sheets() {
        use std::{fs::File, io::Write as _};
        use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};
        let dir = tempfile::tempdir().unwrap();
        let blank = dir.path().join("base.xlsx");
        xlsx::save_atomic(&blank, &Workbook::new_blank()).unwrap();
        let mut archive = ZipArchive::new(File::open(blank).unwrap()).unwrap();
        for rows in [2u32, 22_222] {
            let mut raw = format!(r#"<worksheet xmlns="{NS}"><dimension ref="A1:B{rows}"/><sheetData>"#);
            for r in 1..=rows {
                write!(raw, r#"<row r="{r}"><c r="A{r}" t="n"><v>{}</v></c>"#, r + 100).unwrap();
                if r == 1 {
                    write!(raw, r#"<c r="B1"><f>A1+A{rows}</f><v>{}</v></c>"#, rows + 201).unwrap();
                }
                raw.push_str("</row>");
            }
            raw.push_str("</sheetData></worksheet>");
            if rows > 2 {
                assert!(raw.len() >= 1 << 20);
            }
            let sizes = if rows == 2 {
                vec![1_048_575, 1_048_576, 1_048_577]
            } else {
                vec![raw.len() + 3]
            };
            for size in sizes {
                for marker in ["", "\u{feff}"] {
                    let mut data = format!("{marker}{raw}").into_bytes();
                    data.resize(size, b' ');
                    for method in [CompressionMethod::Stored, CompressionMethod::Deflated] {
                        let path = dir
                            .path()
                            .join(format!("e{rows}-{size}-{}-{method:?}.xlsx", marker.len()));
                        let mut out = ZipWriter::new(File::create_new(&path).unwrap());
                        for index in 0..archive.len() {
                            let part = archive.by_index(index).unwrap();
                            if part.name().unwrap() == PART {
                                out.start_file(PART, SimpleFileOptions::default().compression_method(method))
                                    .unwrap();
                                out.write_all(&data).unwrap();
                            } else {
                                out.raw_copy_file(part).unwrap();
                            }
                        }
                        drop(out.finish().unwrap());
                        let inspect = || {
                            let (mut book, diag) = xlsx::load_diag(&path).unwrap();
                            assert!(
                                diag.is_complete() && !book.load_incomplete,
                                "{path:?} {:?}",
                                diag.problems
                            );
                            assert_eq!(book.sheet(0).value(0, 0), Value::Number(101.));
                            assert_eq!(
                                book.sheet(0).value(rows - 1, 0),
                                Value::Number((rows + 100) as f64)
                            );
                            assert_eq!(book.sheet(0).value(0, 1), Value::Number((rows + 201) as f64));
                            sheetcore::formula::recalc_all_force(&mut book);
                            assert_eq!(book.sheet(0).value(0, 1), Value::Number((rows + 201) as f64));
                            book
                        };
                        let mut book = inspect();
                        book.sheet_mut(0).set(1, 2, number(438.));
                        save(&path, &mut book);
                        assert_eq!(inspect().sheet(0).value(1, 2), Value::Number(438.));
                        assert!(!xml(&path, PART).starts_with("\u{feff}\u{feff}"));
                    }
                }
            }
        }
    }

    // #173
    #[test]
    fn inherited_sst_space_is_visible_to_len_before_and_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("Seed".into()),
                formula: None,
            },
        );
        let keep = r#" xml:space="preserve""#;
        let reset = r#" xml:space="default""#;
        for (i, (root, item, text, val)) in [
            ("", "", keep, " A "),
            (keep, "", "", " A "),
            ("", keep, "", " A "),
            (keep, "", reset, "A"),
            (keep, reset, "", "A"),
            (keep, reset, keep, " A "),
            (keep, "", r#" v:space="default""#, " A "),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("space{i}.xlsx"));
            xlsx::save_atomic(&path, &seed).unwrap();
            let sst = format!(
                r#"<sst xmlns="{NS}" xmlns:v="urn:other"{root}><si{item}><t{text}> A </t></si><si><t> Z </t></si></sst>"#
            );
            let sheet = format!(
                r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f>LEN(A1)</f><v>{}</v></c><c r="C1" t="s"><v>1</v></c></row></sheetData></worksheet>"#,
                val.len()
            );
            append_entry(&path, "xl/sharedStrings.xml", sst.as_bytes()).unwrap();
            append_entry(&path, PART, sheet.as_bytes()).unwrap();
            let check = || {
                let (mut b, diag) = xlsx::load_diag(&path).unwrap();
                assert!(diag.is_complete() && !b.load_incomplete);
                assert_eq!(b.sheet(0).value(0, 0), Value::Text(val.into()), "case {i}");
                let sibling = if root == keep { " Z " } else { "Z" };
                assert_eq!(b.sheet(0).value(0, 2), Value::Text(sibling.into()), "case {i}");
                sheetcore::formula::recalc_all_force(&mut b);
                assert_eq!(b.sheet(0).value(0, 1), Value::Number(val.len() as f64));
                b
            };
            let mut b = check();
            b.sheet_mut(0).set(3, 0, number(42.));
            save(&path, &mut b);
            assert_eq!(check().sheet(0).value(3, 0), Value::Number(42.));
        }
    }
}

#[path = "components13/mod.rs"]
mod components13;
