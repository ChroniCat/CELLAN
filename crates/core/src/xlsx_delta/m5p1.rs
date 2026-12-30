//! Numbers with more digits than a double carries keep their text when other cells are edited.
#![cfg(test)]

use super::*;
use crate::xlsx::{load_diag, save, save_atomic_with_receipt};
use std::fmt::Write as _;

const PART: &str = "xl/worksheets/sheet1.xml";
const ROWS: u32 = 60_000;
/// Far beyond the part of the sheet that a look at its start covers.
const LONG: [(u32, &str); 4] = [
    (59_000, "9007199254740993"),
    (59_001, "-12345678901234567890"),
    (59_002, "9.007199254740993E15"),
    (59_003, "0.12345678901234567891"),
];

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn large_sheet(path: &Path) -> String {
    save(path, &Workbook::new_blank()).unwrap();
    let mut xml = String::with_capacity(6 * 1024 * 1024);
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<dimension ref=\"A1:B60000\"/><sheetData>",
    );
    for r in 1..=ROWS {
        write!(xml, "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c>").unwrap();
        match LONG.iter().find(|(row, _)| *row == r) {
            Some((_, text)) => write!(xml, "<c r=\"B{r}\" t=\"n\"><v>{text}</v></c></row>").unwrap(),
            None => write!(xml, "<c r=\"B{r}\"><v>{}</v></c></row>", r * 2).unwrap(),
        }
    }
    xml.push_str("</sheetData></worksheet>");
    assert!(xml.len() >= 4 * 1024 * 1024);
    crate::fixups::write_parts(path, &[(PART.to_owned(), xml.clone().into_bytes())]).unwrap();
    xml
}

fn sheet_xml(path: &Path) -> String {
    String::from_utf8(crate::fixups::read_part_file(path, PART).unwrap()).unwrap()
}

fn rows_from(xml: &str, row: u32) -> &str {
    let start = xml.find(&format!("<row r=\"{row}\">")).unwrap();
    &xml[start..xml.find("</sheetData>").unwrap()]
}

#[test]
fn m5p1_228_one_edited_cell_leaves_far_long_numbers_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.xlsx");
    let before = large_sheet(&source);

    let (mut wb, diag) = load_diag(&source).unwrap();
    assert!(diag.is_complete());
    wb.sheets[0].set(0, 0, num(77.0));

    let manual = dir.path().join("manual.xlsx");
    std::fs::copy(&source, &manual).unwrap();
    let (mut at_manual, _) = load_diag(&manual).unwrap();
    at_manual.sheets[0].set(0, 0, num(77.0));
    let receipt = save_atomic_with_receipt(&manual, &at_manual).unwrap();
    let saved = sheet_xml(&manual);
    assert!(saved.contains("<c r=\"A1\"><v>77</v></c>"));
    for (row, text) in LONG {
        assert!(saved.contains(&format!("<c r=\"B{row}\" t=\"n\"><v>{text}</v></c>")), "{row} {text}");
    }
    assert!(rows_from(&saved, 2) == rows_from(&before, 2), "an unedited row was written anew");

    // The same workbook goes on being edited and saved after the first save.
    receipt.adopt_document(&mut at_manual, &manual, true);
    at_manual.sheets[0].set(1, 0, num(78.0));
    save_atomic_with_receipt(&manual, &at_manual).unwrap();
    assert!(rows_from(&sheet_xml(&manual), 3) == rows_from(&before, 3), "second save");

    // Autosave has fewer threads and another route.
    let auto = dir.path().join("auto.xlsx");
    let target = crate::xlsx::SaveTarget::for_workbook(&wb, &auto).unwrap();
    crate::xlsx::save_autosave_snapshot_to_target(&target, wb).unwrap();
    assert!(rows_from(&sheet_xml(&auto), 2) == rows_from(&before, 2), "autosave");
}

#[test]
fn m5p1_228_filling_many_rows_leaves_long_numbers_below_them_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fill.xlsx");
    large_sheet(&path);
    let (mut wb, _) = load_diag(&path).unwrap();
    for row in 0..30_000 {
        wb.sheets[0].set(row, 0, num(f64::from(row) + 0.5));
    }
    save_atomic_with_receipt(&path, &wb).unwrap();
    let saved = sheet_xml(&path);
    assert!(saved.contains("<c r=\"A30000\"><v>29999.5</v></c>"));
    for (row, text) in LONG {
        assert!(saved.contains(&format!("<v>{text}</v>")), "{row} {text}");
    }
}

#[test]
fn m5p1_228_ordinary_large_sheets_still_take_the_parallel_route() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.xlsx");
    let xml = large_sheet(&path);
    // Doubles as Excel writes them, with up to 17 digits, lose nothing.
    let mut plain = xml;
    for (row, text) in LONG {
        plain = plain.replace(
            &format!("<c r=\"B{row}\" t=\"n\"><v>{text}</v></c>"),
            &format!("<c r=\"B{row}\"><v>0.10000000000000001</v></c>"),
        );
    }
    crate::fixups::write_parts(&path, &[(PART.to_owned(), plain.into_bytes())]).unwrap();
    let (mut wb, _) = load_diag(&path).unwrap();
    wb.sheets[0].set(0, 0, num(77.0));
    let mut zip = ZipArchive::new(File::open(&path).unwrap()).unwrap();
    let size = zip.by_name(PART).unwrap().size();
    assert_eq!(
        can_parallel_rewrite_sparse_clean_sheet(&mut zip, PART, size, &wb.sheets[0], false).unwrap(),
        crate::xlsx::save_parallelism(2) >= 4
    );
}

#[test]
fn m5p1_228_a_single_fraction_below_the_integer_limit_cannot_be_rounded_away() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fraction.xlsx");
    let mut xml = large_sheet(&path);
    for (row, text) in LONG {
        let n = if row == 59_000 { "9007199254740990.5" } else { "120" };
        xml = xml.replace(
            &format!("<c r=\"B{row}\" t=\"n\"><v>{text}</v></c>"),
            &format!("<c r=\"B{row}\"><v>{n}</v></c>"),
        );
    }
    crate::fixups::write_parts(&path, &[(PART.to_owned(), xml.into_bytes())]).unwrap();
    for count in [1, 30_000] {
        let (mut wb, _) = load_diag(&path).unwrap();
        for r in 0..count {
            wb.sheets[0].set(r, 0, num(f64::from(r) + 0.5));
        }
        save_atomic_with_receipt(&path, &wb).unwrap();
        let saved = sheet_xml(&path);
        assert!(saved.contains("<c r=\"B59000\"><v>9007199254740990.5</v></c>"), "{count}");
    }
}
