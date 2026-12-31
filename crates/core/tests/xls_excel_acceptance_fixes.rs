//! Regressions for `.xls` files that Excel refused to open, or opened with other numbers:
//! sheet protection, array formulas, the string index and rich text of WPS files, Chinese
//! built-in date formats and the custom format limit. The expected bytes and values were
//! checked against files written by Excel itself.

use sheetcore::formula::{recalc_all, recalc_all_force};
use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::style::CellStyle;
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::{Sheet, cfb, xls_write, xlsx};
use std::io::Write;
use std::path::{Path, PathBuf};

const LEDGER: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
const FORMULA: u16 = 0x0006;
const FORMAT: u16 = 0x041E;
const XF: u16 = 0x00E0;
const SST: u16 = 0x00FC;
const EXTSST: u16 = 0x00FF;
const ARRAY: u16 = 0x0221;
const STRING: u16 = 0x0207;
const ROW: u16 = 0x0208;
const INDEX: u16 = 0x020B;
const DBCELL: u16 = 0x00D7;
const BOF: u16 = 0x0809;
const SHEET_PROTECTION: u16 = 0x0867;

/// A private folder, removed when the test ends.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(name: &str) -> Dir {
    let dir = std::env::temp_dir().join(format!("cellan-xls-accept-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Dir(dir)
}

fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn formula(text: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(text.into()) }
}

fn stream(path: &Path) -> Vec<u8> {
    cfb::read_workbook_stream_file(path).unwrap()
}

fn store(path: &Path, bytes: &[u8]) {
    ::cfb::open_rw(path).unwrap().create_stream("/Workbook").unwrap().write_all(bytes).unwrap();
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

/// `(offset, tag, body)` of every record.
fn records(bytes: &[u8]) -> Vec<(usize, u16, &[u8])> {
    let (mut at, mut out) = (0, Vec::new());
    while at + 4 <= bytes.len() {
        let end = at + 4 + usize::from(word(bytes, at + 2));
        out.push((at, word(bytes, at), &bytes[at + 4..end]));
        at = end;
    }
    out
}

fn bodies(path: &Path, tag: u16) -> Vec<Vec<u8>> {
    let bytes = stream(path);
    records(&bytes).into_iter().filter(|r| r.1 == tag).map(|r| r.2.to_vec()).collect()
}

/// Rows 1–5, columns A–D hold `row * column`.
fn grid(sheet: &mut Sheet) {
    for r in 0..5u32 {
        for c in 0..4u32 {
            sheet.set(r, c, num(f64::from((r + 1) * (c + 1))));
        }
    }
}

fn number(wb: &Workbook, r: u32, c: u32) -> f64 {
    match wb.sheets[0].value(r, c) {
        Value::Number(n) => n,
        other => panic!("({r}, {c}) = {other:?}"),
    }
}

/// The formula cell and the `ARRAY` record right behind it, if any.
fn stored_formula(path: &Path, row: u16, col: u16) -> (Vec<u8>, Option<Vec<u8>>) {
    let bytes = stream(path);
    let all = records(&bytes);
    let at = all
        .iter()
        .position(|r| r.1 == FORMULA && (word(r.2, 0), word(r.2, 2)) == (row, col))
        .expect("formula cell");
    let array = all.get(at + 1).filter(|r| r.1 == ARRAY).map(|r| r.2.to_vec());
    (all[at].2[22..].to_vec(), array)
}

#[test]
fn protected_sheet_sets_the_reserved_byte_excel_requires() {
    let dir = dir("protect");
    let path = dir.0.join("p.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, num(1.0));
    wb.sheets[0].protection = Some(Default::default());
    xls_write::write(&path, &wb).unwrap();
    let records = bodies(&path, SHEET_PROTECTION);
    assert!(!records.is_empty(), "SHEETPROTECTION must be written");
    for body in records {
        assert_eq!((word(&body, 12), body[14]), (2, 1), "{body:02x?}");
    }
    assert!(xlsx::load(&path).unwrap().sheets[0].protection.is_some());
}

#[test]
fn formulas_that_work_on_whole_ranges_are_stored_as_arrays() {
    let dir = dir("array-new");
    let path = dir.0.join("a.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let sheet = wb.sheets[0].name.clone();
    wb.names.push(("数量".into(), None, format!("'{sheet}'!$B$1:$B$5")));
    wb.names.push(("单价".into(), None, format!("'{sheet}'!$C$1:$C$5")));
    let arrays = [
        ("SUM(B1:B5*C1:C5)", 330.0),
        ("SUM(IF(A1:A5=2,C1:C5))", 6.0),
        ("INDEX(C1:C5,MATCH(1,(A1:A5=2)*(B1:B5=4),0))", 6.0),
        ("SUM(单价*数量)", 330.0),
        ("SUM(CHOOSE(2,A1:A5,B1:B5)*2)", 60.0),
        ("SUM(IF(TRUE,A1:A5,B1:B5)*2)", 30.0),
    ];
    let ordinary = [("SUMPRODUCT(B1:B5*C1:C5)", 330.0), ("SUM(A1:A5)*2", 30.0), ("A2*B2", 8.0)];
    for (r, (text, _)) in arrays.iter().chain(&ordinary).enumerate() {
        wb.sheets[0].set(r as u32, 6, formula(text));
    }
    recalc_all(&mut wb);
    assert!(xls_write::compatibility_warnings(&wb).is_empty());
    xls_write::write(&path, &wb).unwrap();

    let mut back = xlsx::load(&path).unwrap();
    recalc_all(&mut back);
    for (r, (text, value)) in arrays.iter().chain(&ordinary).enumerate() {
        assert_eq!(number(&wb, r as u32, 6), *value, "{text}");
        assert_eq!(number(&back, r as u32, 6), *value, "{text} after reopening");
        let (tokens, array) = stored_formula(&path, r as u16, 6);
        assert_eq!(array.is_some(), r < arrays.len(), "{text}");
        if array.is_some() {
            assert_eq!(tokens, [1, r as u8, 0, 6, 0], "{text}: FORMULA must point at its ARRAY");
        }
    }
    // Excel reduces array-class CHOOSE branches to one cell, so they are written as references.
    let choose = stored_formula(&path, 4, 6).1.unwrap();
    assert_eq!(choose[14..].iter().filter(|&&b| b == 0x25).count(), 2, "{choose:02x?}");
}

#[test]
fn array_ranges_keep_every_cell_when_converted_to_xls() {
    let dir = dir("array-range");
    let path = dir.0.join("r.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    wb.sheets[0].set(0, 6, formula("A1:A3*10"));
    wb.sheets[0].arrays.push((CellRef::new(0, 6), (0, 6, 2, 6)));
    recalc_all(&mut wb);
    xls_write::write(&path, &wb).unwrap();

    let array = stored_formula(&path, 0, 6).1.expect("ARRAY record");
    assert_eq!((word(&array, 0), word(&array, 2), array[4], array[5]), (0, 2, 6, 6));
    for r in 1..3u16 {
        let (tokens, array) = stored_formula(&path, r, 6);
        assert_eq!((tokens, array), (vec![1, 0, 0, 6, 0], None));
    }
    // The reopened file stays editable: values, styles and new rows all save again.
    let mut back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].arrays, wb.sheets[0].arrays);
    back.sheets[0].set(1, 0, num(7.0));
    back.sheets[0].set(9, 0, num(1.0));
    let bold = CellStyle { bold: true, ..back.styles.get(0).clone() };
    let bold = back.styles.intern(bold);
    back.sheets[0].set_style(9, 0, bold);
    recalc_all(&mut back);
    xlsx::save_atomic(&path, &back).unwrap();
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].arrays, wb.sheets[0].arrays);
    assert_eq!((0..3).map(|r| number(&back, r, 6)).collect::<Vec<_>>(), [10.0, 70.0, 30.0]);
    assert!(back.styles.get(back.sheets[0].style_of(9, 0)).bold);
}

/// A defined name keeps the original container in use; array ranges must not block it.
#[test]
fn array_ranges_do_not_block_edits_that_keep_the_original_container() {
    let dir = dir("array-range-name");
    let path = dir.0.join("n.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let sheet = wb.sheets[0].name.clone();
    wb.names.push(("数量".into(), None, format!("'{sheet}'!$B$1:$B$5")));
    wb.sheets[0].set(0, 6, formula("A1:A3*10"));
    wb.sheets[0].arrays.push((CellRef::new(0, 6), (0, 6, 2, 6)));
    recalc_all(&mut wb);
    xls_write::write(&path, &wb).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    wb.sheets[0].set(1, 0, num(7.0));
    recalc_all(&mut wb);
    assert_eq!(number(&wb, 1, 6), 70.0);
    assert!(xlsx::will_preserve_biff8_container(&wb, &path));
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut back = xlsx::load(&path).unwrap();
    recalc_all_force(&mut back);
    assert_eq!((number(&back, 1, 0), number(&back, 1, 6)), (7.0, 70.0));
    assert_eq!(back.sheets[0].arrays, wb.sheets[0].arrays);
}

/// Excel 2003 files rely on `=A:A*2` reading its own row; such a cell must stay ordinary.
#[test]
fn a_formula_showing_its_single_cell_result_is_not_turned_into_an_array() {
    let dir = dir("array-legacy");
    let path = dir.0.join("l.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let cell = |text: &str, n: f64| Cell { value: Value::Number(n), formula: Some(text.into()) };
    wb.sheets[0].set(2, 6, cell("A1:A5*2", 6.0));
    wb.sheets[0].set(2, 7, cell("SUM(B1:B5*C1:C5)", 54.0));
    xls_write::write(&path, &wb).unwrap();
    assert!(bodies(&path, ARRAY).is_empty());
    let back = xlsx::load(&path).unwrap();
    assert_eq!((number(&back, 2, 6), number(&back, 2, 7)), (6.0, 54.0));
}

#[test]
fn array_formulas_survive_edits_of_an_original_wps_file() {
    let dir = dir("array-inplace");
    let path = dir.0.join("w.xls");
    std::fs::copy(LEDGER, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    let row = wb.sheets[0].used_bounds().unwrap().2 + 3;
    for i in 0..3u32 {
        wb.sheets[0].set(row + i, 0, num(f64::from(i + 1)));
        wb.sheets[0].set(row + i, 1, num(10.0));
    }
    let text = format!("SUM(A{0}:A{1}*B{0}:B{1})", row + 1, row + 3);
    wb.sheets[0].set(row, 3, formula(&text));
    recalc_all(&mut wb);
    assert!(xlsx::will_preserve_biff8_container(&wb, &path));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert!(stored_formula(&path, row as u16, 3).1.is_some());

    // The saved array does not block later work: other cells, moved rows, and its own cell.
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(number(&wb, row, 3), 60.0);
    wb.sheets[0].set(row, 0, num(5.0));
    recalc_all_force(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    recalc_all_force(&mut wb);
    assert_eq!(number(&wb, row, 3), 100.0);

    // Rows inserted in the same save may bring array formulas of their own.
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: row - 1, n: 1 });
    let text = format!("SUM(A{0}:A{1}*B{0}:B{1})", row + 2, row + 4);
    wb.sheets[0].set(row - 1, 3, formula(&text));
    recalc_all(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    assert!(stored_formula(&path, row as u16 - 1, 3).1.is_some());
    let mut wb = xlsx::load(&path).unwrap();
    recalc_all_force(&mut wb);
    assert_eq!(number(&wb, row + 1, 3), 100.0);

    wb.sheets[0].arrays.clear();
    wb.sheets[0].set(row - 1, 3, num(8.0));
    wb.sheets[0].set(row + 1, 3, num(8.0));
    xlsx::save_atomic(&path, &wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    assert_eq!(number(&wb, row + 1, 3), 8.0);
    assert!(wb.sheets[0].arrays.is_empty() && bodies(&path, ARRAY).is_empty());
}

/// First string position of every `EXTSST` bucket must hit the `SST` block.
fn string_index_is_valid(bytes: &[u8]) -> bool {
    let all = records(bytes);
    let sst = all.iter().find(|r| r.1 == SST).unwrap().0;
    let ext = all.iter().find(|r| r.1 == EXTSST).unwrap();
    let first = u32::from_le_bytes(ext.2[2..6].try_into().unwrap()) as usize;
    first == sst + 12
}

#[test]
fn numbers_can_be_saved_into_a_file_whose_string_index_is_wrong() {
    let dir = dir("extsst");
    let path = dir.0.join("s.xls");
    std::fs::copy(LEDGER, &path).unwrap();
    let mut bytes = stream(&path);
    assert!(string_index_is_valid(&bytes));
    let ext = records(&bytes).into_iter().find(|r| r.1 == EXTSST).unwrap().0;
    let wrong = u32::from_le_bytes(bytes[ext + 6..ext + 10].try_into().unwrap()) + 5000;
    bytes[ext + 6..ext + 10].copy_from_slice(&wrong.to_le_bytes());
    store(&path, &bytes);
    assert!(!string_index_is_valid(&stream(&path)));

    let mut wb = xlsx::load(&path).unwrap();
    let row = wb.sheets[0].used_bounds().unwrap().2 + 1;
    wb.sheets[0].set(row, 1, num(4321.5));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(number(&xlsx::load(&path).unwrap(), row, 1), 4321.5);
    assert!(string_index_is_valid(&stream(&path)), "saving repairs the index");
}

#[test]
fn a_cell_with_mixed_fonts_can_be_typed_over_in_an_original_wps_file() {
    for replacement in ["number", "text", "same text"] {
        let dir = dir(&format!("rich-{}", replacement.replace(' ', "-")));
        let path = dir.0.join("r.xls");
        std::fs::copy(LEDGER, &path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        let (&(r, c), _) = wb.sheets[0].rich.iter().next().expect("fixture has a rich cell");
        let value = match replacement {
            "number" => Value::Number(12.5),
            "text" => Value::Text("改写".into()),
            _ => Value::Text(wb.sheets[0].value(r, c).display().as_str().into()),
        };
        wb.sheets[0].set(r, c, Cell { value: value.clone(), formula: None });
        let mut runs = wb.sheets[0].rich.remove(&(r, c)).unwrap_or_default();
        wb.sheets[0].rich_dirty = true;
        assert!(xlsx::will_preserve_biff8_container(&wb, &path));
        xlsx::save_atomic(&path, &wb).unwrap();
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].value(r, c), value, "{replacement}");
        assert!(back.sheets[0].rich.is_empty(), "{replacement} keeps no old fonts");

        // New mixed fonts cannot be written in place, and the user must be told so.
        runs.push(sheetcore::richtext::RichRun::plain("新"));
        wb.sheets[0].rich.insert((r, c), runs);
        assert!(!xlsx::will_preserve_biff8_container(&wb, &path));
    }
}

#[test]
fn chinese_built_in_formats_without_a_format_record_are_displayed() {
    let expected = [
        (57u16, 45678.0, "2025年1月"),
        (31, 45678.0, "2025年1月21日"),
        (58, 45678.0, "1月21日"),
        (32, 0.654320, "15时42分"),
        (33, 0.654320, "15时42分13秒"),
        (40, -9876.5, "-9,876.50"),
    ];
    let dir = dir("formats");
    let path = dir.0.join("f.xls");
    for (id, value, shown) in expected {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, num(value));
        let style = CellStyle { format: "0.000\"x\"".into(), ..wb.styles.get(0).clone() };
        let style = wb.styles.intern(style);
        wb.sheets[0].set_style(0, 0, style);
        xls_write::write(&path, &wb).unwrap();
        // Excel stores these formats as a bare number: point the style at it.
        let mut bytes = stream(&path);
        let custom = records(&bytes)
            .into_iter()
            .find(|r| r.1 == FORMAT && word(r.2, 0) >= 164)
            .map(|r| word(r.2, 0))
            .unwrap();
        let styles: Vec<usize> = records(&bytes)
            .into_iter()
            .filter(|r| r.1 == XF && word(r.2, 2) == custom)
            .map(|r| r.0 + 6)
            .collect();
        for at in styles {
            bytes[at..at + 2].copy_from_slice(&id.to_le_bytes());
        }
        store(&path, &bytes);
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.display_cell(0, 0, 0), shown, "format id {id}");
        xls_write::write(&path, &back).unwrap();
        assert_eq!(xlsx::load(&path).unwrap().display_cell(0, 0, 0), shown, "{id} saved again");
    }
}

fn add_formats(wb: &mut Workbook, count: u32) {
    for i in 0..count {
        let style = CellStyle { format: format!("0.00\"单位{i}\""), ..wb.styles.get(0).clone() };
        let style = wb.styles.intern(style);
        wb.sheets[0].set(500 + i, 0, num(1.0));
        wb.sheets[0].set_style(500 + i, 0, style);
    }
}

#[test]
fn more_custom_formats_than_excel_can_open_are_refused() {
    let dir = dir("format-limit");
    let path = dir.0.join("n.xls");
    let save_new = |count| {
        let mut wb = Workbook::new_blank();
        add_formats(&mut wb, count);
        xls_write::write(&path, &wb)
    };
    save_new(206).unwrap();
    assert_eq!(xlsx::load(&path).unwrap().display_cell(0, 705, 0), "1.00单位205");
    assert!(format!("{:#}", save_new(207).unwrap_err()).contains("206"));

    // Same limit when an original file is edited in place, and the file stays untouched.
    let path = dir.0.join("o.xls");
    std::fs::copy(LEDGER, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    add_formats(&mut wb, 207);
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(LEDGER).unwrap());
}

/// CELLAN writes no row index, and names, notes and list validation make it save such a file in
/// place. Every ordinary edit has to work there as well.
#[test]
fn files_written_by_cellan_with_names_or_notes_stay_editable() {
    let dir = dir("no-index");
    let path = dir.0.join("n.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let sheet = wb.sheets[0].name.clone();
    wb.names.push(("数量".into(), None, format!("'{sheet}'!$B$1:$B$5")));
    wb.sheets[0].set(6, 1, formula("SUM(数量)"));
    recalc_all(&mut wb);
    xls_write::write(&path, &wb).unwrap();
    const INDEX: u16 = 0x020B;
    assert!(bodies(&path, INDEX).is_empty(), "the case under test");

    type Edit = fn(&mut Workbook);
    let edits: [(&str, Edit); 7] = [
        ("number", |wb| wb.sheets[0].set(0, 1, num(1234567.891))),
        ("text", |wb| wb.sheets[0].set(1, 0, Cell { value: Value::text("改成文字"), formula: None })),
        ("new row", |wb| {
            wb.sheets[0].set(9, 0, Cell { value: Value::text("追加行"), formula: None });
            wb.sheets[0].set(9, 1, num(77.0));
        }),
        ("formula", |wb| wb.sheets[0].set(10, 1, formula("SUM(B1:B2)+SUM(数量)"))),
        ("bold", |wb| {
            let mut style = wb.styles.get(0).clone();
            style.bold = true;
            let id = wb.styles.intern(style);
            wb.sheets[0].set_style(2, 1, id);
        }),
        ("insert row", |wb| apply_structural_wb(wb, 0, &Structural::InsertRows { at: 2, n: 1 })),
        ("clear", |wb| wb.sheets[0].set(5, 1, Cell { value: Value::Empty, formula: None })),
    ];
    for (what, edit) in edits {
        let mut wb = xlsx::load(&path).unwrap();
        edit(&mut wb);
        recalc_all_force(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{what}: {e:#}"));
        let mut back = xlsx::load(&path).unwrap();
        recalc_all_force(&mut back); // Totals of untouched formulas are left to the next opening.
        assert_eq!(back.names.len(), 1, "{what}");
        for r in 0..13 {
            for c in 0..4 {
                let shown = |wb: &Workbook| wb.sheets[0].value(r, c).display();
                assert_eq!(shown(&wb), shown(&back), "{what}: ({r}, {c})");
            }
        }
    }
    let back = xlsx::load(&path).unwrap();
    assert!(back.styles.get(back.sheets[0].style_of(3, 1)).bold, "bold moved down with its row");
}

/// Formulas as Excel 2003–2019 and WPS store them, with the `@` current Excel shows for them.
const ONE_CELL: [(&str, f64); 5] = [
    ("=@B:B*2", 4.0),
    ("=VLOOKUP(@A:A,A1:C5,3,FALSE)", 6.0),
    ("=SUM(@B1:B5*@C1:C5)", 54.0),
    ("=IF(@A1:A5>1,@数量,0)", 8.0),
    ("=@INDEX(A1:C5,0,2)", 10.0),
];

fn one_cell_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let sheet = wb.sheets[0].name.clone();
    wb.names.push(("数量".into(), None, format!("'{sheet}'!$B$1:$B$5")));
    for (r, (text, _)) in ONE_CELL.iter().enumerate() {
        wb.sheets[0].set(r as u32, 5, formula(text));
    }
    recalc_all(&mut wb);
    wb
}

fn check_one_cell(wb: &Workbook, when: &str) {
    for (r, (text, value)) in ONE_CELL.iter().enumerate() {
        let r = r as u32;
        let cell = wb.sheets[0].get(r, 5).unwrap();
        let shown = cell.formula.as_deref().unwrap().replace('$', "");
        let shown = ["A", "B"].iter().fold(shown, |text, col| {
            text.replace(&format!("{col}1:{col}65536"), &format!("{col}:{col}"))
                .replace(&format!("{col}1:{col}1048576"), &format!("{col}:{col}"))
        });
        assert_eq!(shown.trim_start_matches('='), text.trim_start_matches('='), "{when}");
        assert_eq!(number(wb, r, 5), *value, "{when}: {text}");
    }
    assert!(wb.sheets[0].spilled.is_empty(), "{when}");
}

#[test]
fn single_cell_formulas_keep_their_numbers_when_recalculated() {
    let dir = dir("one-cell");
    for ext in ["xls", "xlsx"] {
        let path = dir.0.join(format!("o.{ext}"));
        xlsx::save_atomic(&path, &one_cell_workbook()).unwrap();
        if ext == "xls" {
            for r in 0..ONE_CELL.len() as u16 {
                assert!(stored_formula(&path, r, 5).1.is_none(), "an ordinary record: {r}");
            }
        } else {
            let file = std::fs::File::open(&path).unwrap();
            let mut zip = zip::ZipArchive::new(file).unwrap();
            let sheet = zip.by_name("xl/worksheets/sheet1.xml").unwrap();
            let xml = std::io::read_to_string(sheet).unwrap();
            assert!(!xml.contains('@') && !xml.contains("SINGLE") && !xml.contains("t=\"array\""), "{xml}");
        }
        // Open, recalculate everything, edit, save: twice, so that the saved file is an input too.
        for round in 0..2 {
            let mut wb = xlsx::load(&path).unwrap();
            check_one_cell(&wb, &format!("{ext} opened, round {round}"));
            recalc_all_force(&mut wb);
            check_one_cell(&wb, &format!("{ext} recalculated, round {round}"));
            wb.sheets[0].set(8, 0, num(f64::from(round)));
            recalc_all(&mut wb);
            xlsx::save_atomic(&path, &wb).unwrap();
        }
    }
}

/// Before array records were written, CELLAN stored `=SUM(B1:B5*C1:C5)` as an ordinary formula
/// with the right total. The total tells it apart from a formula reduced to one cell.
#[test]
fn whole_range_totals_of_older_cellan_files_are_kept() {
    let dir = dir("older-cellan");
    for ext in ["xls", "xlsx"] {
        let path = dir.0.join(format!("c.{ext}"));
        let mut wb = Workbook::new_blank();
        grid(&mut wb.sheets[0]);
        let cell = Cell { value: Value::Number(330.0), formula: Some("SUM(@B1:B5*@C1:C5)".into()) };
        wb.sheets[0].set(2, 5, cell);
        xlsx::save_atomic(&path, &wb).unwrap();
        let mut back = xlsx::load(&path).unwrap();
        recalc_all_force(&mut back);
        assert_eq!(number(&back, 2, 5), 330.0, "{ext}");
        let text = back.sheets[0].get(2, 5).unwrap().formula.clone().unwrap();
        assert!(!text.contains('@'), "{ext}: {text}");
    }
}

/// An `@` that Excel would not add by itself is stored as the function `SINGLE` in `.xls`.
#[test]
fn an_explicit_at_sign_can_be_saved_as_xls() {
    let dir = dir("at-sign");
    let path = dir.0.join("a.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let cases = [("SUM(@B1:B5)*2", 4.0), ("@A2+1", 3.0), ("SUM(@A1:A5*B1:B5)", 90.0)];
    for (r, (text, _)) in cases.iter().enumerate() {
        wb.sheets[0].set(r as u32, 5, formula(text));
    }
    recalc_all(&mut wb);
    xls_write::write(&path, &wb).unwrap();
    // The same into a file that is saved in place.
    let original = dir.0.join("w.xls");
    std::fs::copy(LEDGER, &original).unwrap();
    let mut ledger = xlsx::load(&original).unwrap();
    assert!(ledger.biff8_source.is_some());
    let row = ledger.sheets[0].used_bounds().unwrap().2 + 3;
    ledger.sheets[0].set(row, 0, num(5.0));
    ledger.sheets[0].set(row, 1, formula(&format!("SUM(@A{}:A{})*2", row + 1, row + 2)));
    recalc_all(&mut ledger);
    xlsx::save_atomic(&original, &ledger).unwrap();
    assert_eq!(number(&xlsx::load(&original).unwrap(), row, 1), 10.0);

    let mut back = xlsx::load(&path).unwrap();
    recalc_all_force(&mut back);
    for (r, (text, value)) in cases.iter().enumerate() {
        assert_eq!(number(&wb, r as u32, 5), *value, "{text}");
        assert_eq!(number(&back, r as u32, 5), *value, "{text} after reopening");
    }
}

/// The stored result of a formula cell and the text in the `STRING` record behind it.
fn stored_result(path: &Path, sheet: usize, row: u16, col: u16) -> ([u8; 8], Option<String>) {
    let bytes = stream(path);
    let all = records(&bytes);
    let start = all.iter().enumerate().filter(|(_, r)| r.1 == BOF).nth(sheet + 1).unwrap().0;
    let at = all[start..]
        .iter()
        .position(|r| r.1 == FORMULA && (word(r.2, 0), word(r.2, 2)) == (row, col))
        .expect("formula cell")
        + start;
    let text = all.get(at + 1).filter(|r| r.1 == STRING).map(|r| {
        let (body, n) = (&r.2[3..], usize::from(word(r.2, 0)));
        if r.2[2] & 1 == 0 {
            body[..n].iter().map(|&b| char::from(b)).collect()
        } else {
            let units: Vec<u16> = body[..n * 2].chunks_exact(2).map(|u| word(u, 0)).collect();
            String::from_utf16(&units).unwrap()
        }
    });
    (all[at].2[6..14].try_into().unwrap(), text)
}

fn stored_number(path: &Path, sheet: usize, row: u16, col: u16) -> f64 {
    let (bytes, text) = stored_result(path, sheet, row, col);
    assert!(text.is_none() && bytes[6..] != [0xFF, 0xFF], "{bytes:02x?} {text:?}");
    f64::from_le_bytes(bytes)
}

fn is_biff_cell_record(tag: u16) -> bool {
    matches!(
        tag,
        0x0201 // BLANK
            | 0x00BE // MULBLANK
            | 0x027E // RK
            | 0x00BD // MULRK
            | 0x0203 // NUMBER
            | 0x00FD // LABELSST
            | 0x0204 // LABEL
            | 0x00D6 // RSTRING
            | 0x0205 // BOOLERR
            | 0x0006 // FORMULA
    )
}

/// Strictly verify every `INDEX` entry points at a `DBCELL` whose `dbRtrw` and `rgwOff`
/// match real `ROW` and cell record boundaries (never pointing at a `ROW` header or aux record).
fn verify_row_index(bytes: &[u8]) -> Result<usize, String> {
    let all = records(bytes);
    let find = |at: usize| -> Result<(usize, u16, &[u8]), String> {
        all.iter()
            .copied()
            .find(|r| r.0 == at)
            .ok_or_else(|| format!("no record at {at}"))
    };
    let long = |b: &[u8], at: usize| -> Result<usize, String> {
        let slice = b
            .get(at..at + 4)
            .ok_or_else(|| format!("truncated u32 at {at}"))?;
        Ok(u32::from_le_bytes(slice.try_into().unwrap()) as usize)
    };
    let mut blocks = 0;
    for index in all.iter().filter(|r| r.1 == INDEX) {
        if index.2.len() < 16 || (index.2.len() - 16) % 4 != 0 {
            return Err(format!("malformed INDEX body len={}", index.2.len()));
        }
        for entry in index.2[16..].chunks_exact(4) {
            let db_off = long(entry, 0)?;
            let (at, tag, body) = find(db_off)?;
            if tag != DBCELL {
                return Err(format!("INDEX entry {db_off} points to {tag:04x}, expected DBCELL"));
            }
            if body.len() < 4 || (body.len() - 4) % 2 != 0 {
                return Err(format!("malformed DBCELL body len={}", body.len()));
            }
            let db_rtrw = long(body, 0)?;
            // Valid empty 32-row gap block has dbRtrw=0 and no rgwOff entries.
            if db_rtrw == 0 && body.len() == 4 {
                blocks += 1;
                continue;
            }
            if db_rtrw == 0 {
                return Err(format!("DBCELL at {at} has dbRtrw=0 with non-empty rgwOff"));
            }
            let first = at
                .checked_sub(db_rtrw)
                .ok_or_else(|| format!("DBCELL at {at} dbRtrw={db_rtrw} underflows"))?;
            let first_rec = find(first)?;
            if first_rec.1 != ROW {
                return Err(format!(
                    "DBCELL first row target {first} has tag {:04x}, expected ROW",
                    first_rec.1
                ));
            }
            let block_recs: Vec<(usize, u16, &[u8])> = all
                .iter()
                .copied()
                .filter(|&(o, _, _)| o >= first && o < at)
                .collect();
            let row_cnt = block_recs.iter().take_while(|r| r.1 == ROW).count();
            if !(1..=32).contains(&row_cnt) {
                return Err(format!("invalid ROW block count {row_cnt} before DBCELL at {at}"));
            }
            if body.len() != 4 + 2 * row_cnt {
                return Err(format!(
                    "DBCELL at {at} body len {} != 4 + 2*{row_cnt}",
                    body.len()
                ));
            }
            let mut row_ids = Vec::with_capacity(row_cnt);
            let mut row_lens = std::collections::HashMap::<u16, usize>::with_capacity(row_cnt);
            for &(_, _, rbody) in &block_recs[..row_cnt] {
                if rbody.len() < 2 {
                    return Err("truncated ROW record".into());
                }
                let rw = word(rbody, 0);
                row_ids.push(rw);
                row_lens.insert(rw, 0);
            }
            let mut cur_r: Option<u16> = None;
            for &(o, rtag, rbody) in &block_recs[row_cnt..] {
                if rtag == ROW {
                    return Err(format!("interleaved ROW at {o} inside cell block before DBCELL {at}"));
                }
                if is_biff_cell_record(rtag) {
                    if rbody.len() < 2 {
                        return Err(format!("truncated cell record {rtag:04x} at {o}"));
                    }
                    let rw = word(rbody, 0);
                    if !row_lens.contains_key(&rw) {
                        return Err(format!(
                            "cell record {rtag:04x} at {o} belongs to row {rw} not in block {row_ids:?}"
                        ));
                    }
                    cur_r = Some(rw);
                }
                let rw = cur_r.ok_or_else(|| {
                    format!("orphan aux record {rtag:04x} at {o} before first cell in DBCELL {at}")
                })?;
                *row_lens.get_mut(&rw).unwrap() += 4 + rbody.len();
            }

            let actual_rgw: Vec<u16> = body[4..]
                .chunks_exact(2)
                .map(|c| word(c, 0))
                .collect();
            let first_cell_off: usize = block_recs[1..row_cnt]
                .iter()
                .map(|r| 4 + r.2.len())
                .sum();
            let mut expected_rgw = Vec::with_capacity(row_cnt);
            expected_rgw.push(
                u16::try_from(first_cell_off)
                    .map_err(|_| format!("first cell offset overflow: {first_cell_off}"))?,
            );
            for j in 0..row_cnt - 1 {
                let len = row_lens[&row_ids[j]];
                expected_rgw.push(
                    u16::try_from(len).map_err(|_| format!("row {j} cell len overflow: {len}"))?,
                );
            }
            if actual_rgw != expected_rgw {
                return Err(format!(
                    "DBCELL at {at} rgwOff mismatch: actual={actual_rgw:?}, expected={expected_rgw:?}"
                ));
            }

            // Independently walk every rgwOff from end of ROW[0] and forbid landing on ROW / aux headers.
            let mut cell = first + 4 + first_rec.2.len();
            for (j, &off) in actual_rgw.iter().enumerate() {
                cell += usize::from(off);
                let (target_at, target_tag, target_body) = find(cell)?;
                if target_tag == ROW {
                    return Err(format!(
                        "DBCELL at {at} rgwOff[{j}] landed on ROW header at {target_at}"
                    ));
                }
                if matches!(target_tag, INDEX | ARRAY | STRING) {
                    return Err(format!(
                        "DBCELL at {at} rgwOff[{j}] landed on disallowed tag {target_tag:04x} at {target_at}"
                    ));
                }
                if row_lens[&row_ids[j]] > 0 {
                    if !is_biff_cell_record(target_tag) {
                        return Err(format!(
                            "DBCELL at {at} rgwOff[{j}] for row {} landed on non-cell tag {target_tag:04x}",
                            row_ids[j]
                        ));
                    }
                    let rw = word(target_body, 0);
                    if rw != row_ids[j] {
                        return Err(format!(
                            "DBCELL at {at} rgwOff[{j}] landed on row {rw}, expected row {}",
                            row_ids[j]
                        ));
                    }
                }
            }
            blocks += 1;
        }
    }
    Ok(blocks)
}

/// Every `INDEX` entry points at a `DBCELL` whose row and cell offsets lead to real cell records.
fn assert_row_index(bytes: &[u8]) -> usize {
    verify_row_index(bytes).unwrap_or_else(|e| panic!("BIFF8 INDEX/DBCELL verification failed: {e}"))
}

#[test]
fn m5p3d2_197_assert_row_index_rejects_zero_offsets_to_row_header_and_handles_sparse_blocks() {
    let dir = dir("m5p3d2-197-dbcell");
    let path = dir.0.join("sparse.xls");
    // Start from a real WPS/Excel BIFF8 workbook that carries INDEX/DBCELL structures,
    // then add a far-away block (leaving an empty 32-row sparse gap) and save via atomic patch.
    std::fs::copy(LEDGER, &path).unwrap();
    let mut loaded = xlsx::load(&path).unwrap();
    let base_end = loaded.sheets[0].used_bounds().map_or(10, |b| b.2);
    let far_row = ((base_end / 32) + 3) * 32;
    loaded.sheets[0].set(far_row, 0, num(640.0));
    loaded.sheets[0].set(far_row + 1, 0, num(650.0));
    recalc_all(&mut loaded);
    xlsx::save_atomic(&path, &loaded).unwrap();

    let valid_stream = stream(&path);
    let blocks = assert_row_index(&valid_stream);
    assert!(blocks >= 2, "expected multiple DBCELL blocks, got {blocks}");

    // Negative test 1: zero out rgwOff in the first multi-row DBCELL so rgwOff[0]=0 points at the 2nd ROW record (0x0208)!
    let mut zeroed_stream = valid_stream.clone();
    let mut corrupted = false;
    {
        let recs = records(&valid_stream);
        for (at, tag, body) in recs {
            if tag == DBCELL && body.len() >= 8 {
                for b in &mut zeroed_stream[at + 8..at + 4 + body.len()] {
                    *b = 0;
                }
                corrupted = true;
                break;
            }
        }
    }
    assert!(corrupted, "fixture must have a multi-row DBCELL to corrupt");
    let err = verify_row_index(&zeroed_stream)
        .expect_err("zeroed DBCELL rgwOff pointing to second ROW header MUST fail");
    assert!(
        err.contains("rgwOff") || err.contains("ROW"),
        "unexpected error for zeroed DBCELL offsets: {err}"
    );

    // Negative test 2: shift rgwOff[1] off by +2 bytes (off-record) -> MUST fail!
    let mut misaligned = valid_stream.clone();
    {
        let recs = records(&valid_stream);
        for (at, tag, body) in recs {
            if tag == DBCELL && body.len() >= 8 {
                let prev = word(body, 6);
                let bad = prev.wrapping_add(2).to_le_bytes();
                misaligned[at + 10] = bad[0];
                misaligned[at + 11] = bad[1];
                break;
            }
        }
    }
    assert!(
        verify_row_index(&misaligned).is_err(),
        "corrupted non-first DBCELL rgwOff MUST fail"
    );
}

#[test]
fn totals_stored_in_an_original_file_follow_the_edited_numbers() {
    let dir = dir("stale-totals");
    let path = dir.0.join("t.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("汇总"));
    grid(&mut wb.sheets[0]);
    let sheet = wb.sheets[0].name.clone();
    wb.names.push(("数量".into(), None, format!("'{sheet}'!$B$1:$B$5")));
    let formulas = [
        "SUM(A1:A5)",
        "IF(A1>50,\"超出预算很多很多\",\"正常\")",
        "A1>50",
        "10/(A1-100)",
        "IF(A1>50,\"\",\"x\")",
        "IF(A1>50,\"文字\",5)",
        "IF(A1>50,7,\"文字\")",
        "SUM(数量*2)",
    ];
    for (r, text) in formulas.iter().enumerate() {
        wb.sheets[0].set(r as u32, 6, formula(text));
    }
    for r in 40..60 {
        wb.sheets[0].set(r, 0, num(f64::from(r)));
        wb.sheets[0].set(r, 1, formula(&format!("A{}&\"号\"", r + 1)));
    }
    wb.sheets[1].set(0, 0, formula(&format!("'{sheet}'!G1*2")));
    recalc_all(&mut wb);
    xls_write::write(&path, &wb).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    wb.sheets[0].set(0, 0, num(100.0));
    wb.sheets[0].set(0, 1, num(8.0));
    wb.sheets[0].set(59, 0, num(123456.0));
    recalc_all(&mut wb);
    assert!(xlsx::will_preserve_biff8_container(&wb, &path));
    xlsx::save_atomic(&path, &wb).unwrap();

    assert_eq!(stored_number(&path, 0, 0, 6), 114.0);
    assert_eq!(stored_result(&path, 0, 1, 6).1.as_deref(), Some("超出预算很多很多"));
    assert_eq!(stored_result(&path, 0, 2, 6).0, [1, 0, 1, 0, 0, 0, 0xFF, 0xFF]);
    assert_eq!(stored_result(&path, 0, 3, 6).0, [2, 0, 7, 0, 0, 0, 0xFF, 0xFF]);
    assert_eq!(stored_result(&path, 0, 4, 6), ([3, 0, 0, 0, 0, 0, 0xFF, 0xFF], None));
    assert_eq!(stored_result(&path, 0, 5, 6).1.as_deref(), Some("文字"));
    assert_eq!(stored_number(&path, 0, 6, 6), 7.0);
    assert_eq!(stored_number(&path, 0, 7, 6), 72.0);
    assert_eq!(stored_result(&path, 0, 59, 1).1.as_deref(), Some("123456号"));
    assert_eq!(stored_number(&path, 1, 0, 0), 228.0);
    assert_row_index(&stream(&path));
    let back = xlsx::load(&path).unwrap();
    for (sheet, saved) in wb.sheets.iter().zip(&back.sheets) {
        for (r, c) in (0..60).flat_map(|r| (0..8).map(move |c| (r, c))) {
            // An empty text result is read back as an empty value.
            let live = match sheet.value(r, c) {
                Value::Text(t) if t.is_empty() => Value::Empty,
                live => live,
            };
            assert_eq!(saved.value(r, c), live, "{} ({r}, {c})", sheet.name);
        }
    }
    // Numbers of the same size take the route that changes single bytes.
    let mut wb = back;
    wb.sheets[0].set(1, 0, num(3.0));
    recalc_all(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!((stored_number(&path, 0, 0, 6), stored_number(&path, 1, 0, 0)), (115.0, 230.0));
}

#[test]
fn totals_stored_in_a_wps_file_follow_every_kind_of_edit() {
    let edits: [(&str, fn(&mut Workbook, u32)); 5] = [
        ("number", |_, _| {}),
        ("text", |wb, row| wb.sheets[0].set(row + 5, 0, Cell { value: Value::Text("新增".into()), formula: None })),
        ("row", |wb, row| {
            apply_structural_wb(wb, 0, &Structural::InsertRows { at: row + 4, n: 1 });
        }),
        ("sheet", |wb, _| {
            wb.sheets.push(Sheet::new("新表"));
        }),
        ("bold", |wb, row| {
            let bold = CellStyle { bold: true, ..wb.styles.get(0).clone() };
            let bold = wb.styles.intern(bold);
            wb.sheets[0].set_style(row, 0, bold);
        }),
    ];
    for (name, edit) in edits {
        let dir = dir(&format!("stale-wps-{name}"));
        let path = dir.0.join("w.xls");
        std::fs::copy(LEDGER, &path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        let row = wb.sheets[0].used_bounds().unwrap().2 + 3;
        wb.sheets[0].set(row, 0, num(1.0));
        wb.sheets[0].set(row, 1, formula(&format!("A{}*3", row + 1)));
        wb.sheets[0].set(row, 2, formula(&format!("\"合计\"&B{}", row + 1)));
        recalc_all(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap();

        let mut wb = xlsx::load(&path).unwrap();
        wb.sheets[0].set(row, 0, num(1000.0));
        edit(&mut wb, row);
        recalc_all(&mut wb);
        assert!(xlsx::will_preserve_biff8_container(&wb, &path), "{name}");
        xlsx::save_atomic(&path, &wb).unwrap();
        assert_eq!(stored_number(&path, 0, row as u16, 1), 3000.0, "{name}");
        assert_eq!(stored_result(&path, 0, row as u16, 2).1.as_deref(), Some("合计3000"), "{name}");
        assert!(assert_row_index(&stream(&path)) > 0);
        xlsx::load(&path).unwrap();
    }
}

fn page(body: &str) -> String {
    format!(
        "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\">\
         <style>.h{{display:none}}</style></head><body>{body}</body></html>"
    )
}

fn open(name: &str, bytes: &[u8]) -> Workbook {
    let dir = dir(name);
    let path = dir.0.join("导出.xls");
    std::fs::write(&path, bytes).unwrap();
    xlsx::load(&path).unwrap()
}

/// Shown values, rows separated by `|`.
fn shown(sheet: &Sheet) -> String {
    let (_, _, rows, cols) = sheet.used_bounds().unwrap();
    let row = |r| (0..=cols).map(|c| sheet.value(r, c).display().to_string()).collect::<Vec<_>>().join(",");
    (0..=rows).map(row).collect::<Vec<_>>().join("|")
}

/// The expected grids are what Excel shows for the same pages.
#[test]
fn nested_html_tables_get_cells_of_their_own() {
    let inner = "<table><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr></table>";
    let cases = [
        ("<tr><td>单号</td><td>明细</td><td>尾</td></tr><tr><td>A</td><td><table><tr><td>1001</td><td>5000</td></tr></table></td><td>Z</td></tr>".to_owned(),
         "单号,明细,,尾|A,1001,5000,Z", vec![(0, 1, 0, 2)]),
        (format!("<tr><td>A</td><td>前{inner}后</td><td>Z</td></tr><tr><td>B</td><td>x</td><td>y</td></tr>"),
         "A,前,,Z|,1,2,|,3,4,|,后,,|B,x,,y", vec![(0, 0, 3, 0), (0, 1, 0, 2), (0, 3, 3, 3), (3, 1, 3, 2), (4, 1, 4, 2)]),
        ("<tr><td colspan=2>标题</td></tr><tr><td><table><tr><td>1</td><td>2</td><td>3</td></tr></table></td><td>k</td></tr><tr><td>a</td><td>b</td></tr>".to_owned(),
         "标题,,,|1,2,3,k|a,,,b", vec![(0, 0, 0, 3), (2, 0, 2, 2)]),
        (format!("<tr><td>a<table><tr><td>b{inner}</td></tr></table></td><td>c</td></tr>"),
         "a,,c|b,,|1,2,|3,4,", vec![(0, 0, 0, 1), (0, 2, 3, 2), (1, 0, 1, 1)]),
    ];
    for (rows, expected, merges) in cases {
        let wb = open("nested", page(&format!("<table>{rows}</table>")).as_bytes());
        assert_eq!(shown(&wb.sheets[0]), expected);
        assert_eq!(wb.sheets[0].merges, merges, "{expected}");
    }
}

#[test]
fn hidden_html_content_stays_out_of_the_visible_values() {
    let rows = "<tr><td>100<span style=\"display:none\">999</span></td><td><b class=h>7<b>8</b></b>200</td>\
                <td><input type=hidden value=5>300</td><td><select><option>甲</option><option selected>乙</option></select></td></tr>\
                <tr style=\"display:none\"><td>隐藏行</td></tr><tr><td>尾</td></tr>";
    let table = format!("<table>{rows}</table>");
    let wb = open("hidden", page(&table).as_bytes());
    assert_eq!(shown(&wb.sheets[0]), "100,200,300,乙|隐藏行,,,|尾,,,");
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(100.0));
    assert!(wb.sheets[0].hidden_rows_user.contains(&1) && !wb.sheets[0].hidden_rows_user.contains(&2));

    // Excel hides the end of a long text this way when it saves a page itself.
    let html = page("<table><tr><td>很长<span\n  style='display:none'>的文字</span></td></tr></table>")
        .replace("<style>", "<meta name=Generator content=\"Microsoft Excel 15\"><style>");
    assert_eq!(shown(&open("hidden-excel", html.as_bytes()).sheets[0]), "很长的文字");
}

#[test]
fn html_text_starting_with_an_equals_sign_is_read_like_excel_reads_it() {
    let html = page(
        "<table><tr><td>=\"00123\"</td><td>=SUM(1,2)</td><td>=B1*2</td><td>=hello world</td><td>=</td>\
         <td style=\"mso-number-format:'\\@'\">=1+2</td><td>=(</td></tr></table>",
    );
    let wb = open("equals", html.as_bytes());
    assert_eq!(shown(&wb.sheets[0]), "00123,3,6,=hello world,=,=1+2,=(");
    assert_eq!(wb.sheets[0].value(0, 0), Value::Text("00123".into()));
    assert_eq!(wb.sheets[0].get(0, 2).unwrap().formula.as_deref(), Some("=B1*2"));
}

#[test]
fn web_archives_open_with_all_their_worksheets() {
    let head = "MIME-Version: 1.0\r\nContent-Type: multipart/related;\r\n boundary=\"--=_Next\"\r\n\r\nintro\r\n\r\n";
    let part = |name: &str, kind: &str, body: &str| {
        let coded: String = body
            .bytes()
            .map(|b| if b.is_ascii() && b != b'=' { char::from(b).to_string() } else { format!("={b:02X}") })
            .collect();
        format!("----=_Next\r\nContent-Location: file:///C:/x/{name}\r\nContent-Transfer-Encoding: quoted-printable\r\nContent-Type: {kind}; charset=\"utf-8\"\r\n\r\n{coded}\r\n\r\n")
    };
    let entry = |name: &str, file: &str| {
        format!("<x:ExcelWorksheet><x:Name>{name}</x:Name><x:WorksheetSource HRef=\"a.files/{file}\"/></x:ExcelWorksheet>")
    };
    let frame = format!("<html><!--<xml>{}{}{}</xml>--></html>", entry("销售", "sheet001.htm"), entry("空", "sheet003.htm"), entry("成本\u{a0}A&amp;B", "sheet002.htm"));
    let archive = [
        head.to_owned(),
        part("a.htm", "text/html", &frame),
        part("a.files/stylesheet.css", "text/css", ".m{mso-number-format:\"0\\.00\";font-weight:700;}"),
        part("a.files/tabstrip.htm", "text/html", "<table><tr><td>标签</td></tr></table>"),
        part("a.files/sheet002.htm", "text/html", &page("<table><tr><td class=m>7.5</td></tr></table>")),
        part("a.files/sheet001.htm", "text/html", &page("<table><tr><td>单号</td><td>9</td></tr></table>")),
        part("a.files/sheet003.htm", "text/html", "<html><body></body></html>"),
        "----=_Next--\r\n".to_owned(),
    ]
    .concat();
    let wb = open("mhtml", archive.replace("intro", "说明").as_bytes());
    let names: Vec<&str> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["销售", "空", "成本 A&B"]);
    assert_eq!(shown(&wb.sheets[0]), "单号,9");
    assert_eq!(wb.sheets[2].value(0, 0), Value::Number(7.5));
    let style = wb.styles.get(wb.sheets[2].style_of(0, 0));
    assert!(style.bold && style.format == "0.00", "{}", style.format);

    // One page of another program, in base64 and GBK, cut off at the end.
    let single = "MIME-Version: 1.0\nContent-Type: multipart/related; boundary=b\n\n--b\n\
                  Content-Type: text/html; charset=gb2312\nContent-Transfer-Encoding: base64\n\n\
                  PHRhYmxlPjx0cj48dGQ+taW6xTwvdGQ+PHRkPjk8L3RkPjwvdHI+PC90YWJsZT4=\n";
    let wb = open("mhtml-single", single.as_bytes());
    assert_eq!(wb.sheets.len(), 1);
    assert_eq!(shown(&wb.sheets[0]), "单号,9");
}

#[test]
fn a_damaged_byte_costs_one_character_not_the_whole_file() {
    let rows: String = (0..50).map(|i| format!("<tr><td>客户{i}</td><td>{i}</td></tr>")).collect();
    let utf8 = page(&format!("<table>{rows}</table>")).into_bytes();
    let gbk = |text: &str| encoding_rs::GBK.encode(text).0.into_owned();
    let swap = |bytes: &[u8], from: &[u8], to: &[u8]| {
        let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
        [&bytes[..at], to, &bytes[at + from.len()..]].concat()
    };
    let text: String = (0..30).map(|i| format!("客户{i}\t{i}\t备注\r\n")).collect();
    let (name, short) = ("客户7".as_bytes(), "客户".as_bytes());
    let (gbk_name, gbk_short) = (gbk("客户7"), gbk("客户"));
    let html_gbk = gbk(&String::from_utf8(utf8.clone()).unwrap().replace("utf-8", "gb2312"));
    let files = [
        ("utf8", swap(&utf8, name, &[short, b"\xE5\xAE"].concat())),
        ("nul", swap(&utf8, name, &[short, b"\0"].concat())),
        ("gbk", swap(&html_gbk, &gbk_name, &[&gbk_short[..], b"\xFF"].concat())),
        ("tsv", swap(&gbk(&text), &gbk_name, &[&gbk_short[..], b"\xFF"].concat())),
    ];
    for (kind, bytes) in files {
        let dir = dir(&format!("damaged-{kind}"));
        let path = dir.0.join("d.xls");
        std::fs::write(&path, bytes).unwrap();
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        for r in (0..30).filter(|&r| r != 7) {
            assert_eq!(wb.sheets[0].value(r, 0), Value::Text(format!("客户{r}").into()), "{kind}");
            assert_eq!(wb.sheets[0].value(r, 1), Value::Number(f64::from(r)), "{kind}");
        }
        assert!(wb.sheets[0].value(7, 0).display().starts_with("客户"), "{kind}");
        assert_eq!(wb.sheets[0].value(7, 1), Value::Number(7.0), "{kind}");
        assert!(diag.problems.iter().any(|p| p.what == "部分文字已损坏"), "{kind}");
    }
}

fn ticked(values: &[&str]) -> std::collections::HashSet<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn filters_with_many_ticked_values_and_dates_can_be_saved_as_xls() {
    let dir = dir("filter-many");
    let path = dir.0.join("f.xls");
    let mut wb = Workbook::new_blank();
    let text = |s: String| Cell { value: Value::Text(s.into()), formula: None };
    for r in 1..40u32 {
        wb.sheets[0].set(r, 0, text(format!("客户{}", r % 9)));
        wb.sheets[0].set(r, 1, num(f64::from(46000 + r * 11)));
    }
    let date = |year, month, day| sheetcore::sort_filter::DateGroupItem {
        year,
        month,
        day,
        clock: Default::default(),
    };
    let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 39, 1);
    filter.allows.insert(0, ticked(&["客户1", "客户2", "客户3", "客户5", ""]));
    filter.date_groups.insert(1, vec![date(2026, Some(1), None), date(2026, Some(3), Some(4)), date(2027, None, None)]);
    wb.sheets[0].filter = Some(filter.clone());
    assert!(xls_write::compatibility_warnings(&wb).is_empty());
    xls_write::write(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].filter.as_ref(), Some(&filter));
    assert!(!back.load_incomplete);
}

#[test]
fn filters_with_many_ticked_values_can_be_changed_in_an_original_wps_file() {
    let dir = dir("filter-inplace");
    let path = dir.0.join("w.xls");
    std::fs::copy(LEDGER, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    let (r1, _, r2, _) = wb.sheets[0].used_bounds().unwrap();
    let mut filter = sheetcore::sort_filter::Filter::new(r1, 0, r2, 3);
    filter.allows.insert(1, ticked(&["甲", "乙", "丙", "丁"]));
    let mut save = |wb: &mut Workbook, filter: Option<sheetcore::sort_filter::Filter>| {
        wb.sheets[0].filter.clone_from(&filter);
        wb.sheets[0].filter_dirty = true;
        assert!(xlsx::will_preserve_biff8_container(wb, &path));
        xlsx::save_atomic(&path, wb).unwrap();
        *wb = xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].filter, filter);
    };
    save(&mut wb, Some(filter.clone()));
    // Other ticks replace the whole list; two of them fit the older record again.
    filter.allows.insert(1, ticked(&["甲", "戊", "己"]));
    save(&mut wb, Some(filter.clone()));
    filter.allows.insert(1, ticked(&["甲", "戊"]));
    save(&mut wb, Some(filter.clone()));
    assert!(bodies(&path, 0x087F).is_empty());
    filter.allows.insert(1, ticked(&["甲", "戊", "己"]));
    save(&mut wb, Some(filter.clone()));

    // Inserted rows move the range that every record repeats.
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: r2 - 1, n: 2 });
    recalc_all(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    filter.range.2 += 2;
    assert_eq!(wb.sheets[0].filter, Some(filter));
    let lists = bodies(&path, 0x087F);
    assert_eq!(lists.len(), 3);
    assert!(lists.iter().all(|body| u32::from(word(body, 6)) == r2 + 2));

    wb.sheets[0].filter = None;
    wb.sheets[0].filter_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    assert!(xlsx::load(&path).unwrap().sheets[0].filter.is_none());
    assert!(bodies(&path, 0x087E).is_empty() && bodies(&path, 0x087F).is_empty());
}

#[test]
fn removing_a_filter_checks_the_actual_name_tokens_inside_embedded_charts() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("source.xls");
    std::fs::copy(LEDGER, &src).unwrap();
    let mut w = xlsx::load(&src).unwrap();
    let (r1, _, r2, _) = w.sheet(0).used_bounds().unwrap();
    w.sheets[0].filter = Some(sheetcore::sort_filter::Filter::new(r1, 0, r2, 3));
    w.sheets[0].filter_dirty = true;
    xlsx::save_atomic(&src, &w).unwrap();

    let names = bodies(&src, 0x18);
    let slot = u16::try_from(names.len()).unwrap();
    let filter = names.last().unwrap();
    assert!(slot > 1 && word(filter, 0) & 0x20 != 0 && filter[15] == 0x0d);
    let [lo, hi] = slot.to_le_bytes();
    let original = stream(&src);
    let pos = records(&original)
        .into_iter()
        .find(|&(_, tag, b)| tag == 0x1051 && b.len() == 15 && b[1] == 2 && b[8] == 0x3a)
        .expect("embedded chart with a seven-byte cell link").0 + 4;
    // Change only a source link. Keep record lengths, sheet offsets and all
    // worksheet formulas intact so only the chart can refer to the filter.
    for (case, allow) in [
        ("range", true), ("earlier", true), ("name", false), ("name-x", false),
        ("truncated", false), ("unknown-source", false), ("opaque", false),
    ] {
        let p = temp.path().join(format!("{case}.xls"));
        std::fs::copy(&src, &p).unwrap();
        let mut bytes = original.clone();
        let link = &mut bytes[pos..pos + 15];
        match case {
            "range" => {}
            "earlier" => link[8..].copy_from_slice(&[0x23, 1, 0, 0, 0, 0x15, 0x15]),
            "name" => link[8..].copy_from_slice(&[0x23, lo, hi, 0, 0, 0x15, 0x15]),
            "name-x" => link[8..].copy_from_slice(&[0x39, 0, 0, lo, hi, 0, 0]),
            "truncated" => link[6] = 8,
            "unknown-source" => link[1] = 4,
            "opaque" => {
                let bof = records(&original).into_iter()
                    .find(|&(_, tag, b)| tag == BOF && word(b, 2) == 0x20).unwrap().0;
                bytes[bof + 6] = 0x40;
            }
            _ => unreachable!(),
        }
        store(&p, &bytes);
        let saved = std::fs::read(&p).unwrap();
        let sources = bodies(&p, 0x1051);
        let mut book = xlsx::load(&p).unwrap();
        assert!(book.sheet(0).filter.is_some());
        assert!(xlsx::will_preserve_biff8_container(&book, &p));
        book.sheets[0].filter = None;
        book.sheets[0].filter_dirty = true;
        book.dirty = true;
        let outcome = xlsx::save_atomic(&p, &book);
        if allow {
            outcome.unwrap_or_else(|e| panic!("{case}: {e:#}"));
            assert!(xlsx::load(&p).unwrap().sheet(0).filter.is_none());
            assert_eq!(bodies(&p, 0x1051), sources);
            assert_eq!(bodies(&p, 0x18), names[..names.len() - 1]);
        } else {
            let reason = format!("{:#}", outcome.unwrap_err());
            assert!(reason.contains("自动筛选名称"), "{case}: {reason}");
            assert_eq!(std::fs::read(&p).unwrap(), saved);
            assert!(book.dirty && book.sheet(0).filter.is_none());
        }
    }
}

/// Everything of a sheet that moves with its columns, as the user sees it.
fn layout(wb: &Workbook, index: usize) -> Vec<String> {
    let sheet = &wb.sheets[index];
    let (_, _, rows, cols) = sheet.used_bounds().unwrap();
    let mut out = Vec::new();
    for r in 0..=rows + 2 {
        for c in 0..=cols + 2 {
            let style = wb.styles.get(sheet.style_of(r, c));
            let formula = sheet.formula_of(r, c).map(|f| f.trim_start_matches('=').to_owned());
            let shown = wb.display_cell(index, r, c);
            out.push(format!("({r}, {c}) {shown} {formula:?} {} {} {:?}", style.format, style.bold, style.fill));
        }
    }
    out.extend((0..=cols + 2).map(|c| format!("column {c}: {} {}", sheet.cols.size(c), sheet.hidden_cols.contains(&c))));
    let mut merges: Vec<_> = sheet.merges.iter().copied().collect();
    merges.sort_unstable();
    let mut notes: Vec<_> = sheet.notes.iter().map(|(at, note)| (at.row, at.col, note.text.clone())).collect();
    notes.sort_unstable();
    let mut links: Vec<_> = sheet.hyperlinks.keys().copied().collect();
    links.sort_unstable();
    out.push(format!("merges {merges:?} notes {notes:?} links {links:?} freeze {:?}", sheet.freeze));
    out.push(format!("filter {:?}", sheet.filter.as_ref().map(|f| f.range)));
    out.extend(sheet.cf.blocks.iter().map(|block| format!("conditional {:?}", block.ranges)));
    out.extend(sheet.dv.iter().map(|dv| format!("validation {:?} {} {}", dv.ranges, dv.f1, dv.f2)));
    out
}

fn assert_same_layout(live: &Workbook, path: &Path, when: &str) -> Workbook {
    let mut back = xlsx::load(path).unwrap();
    assert_eq!(back.load_incomplete, live.load_incomplete, "{when}");
    recalc_all_force(&mut back);
    assert_eq!(live.sheets.len(), back.sheets.len(), "{when}");
    for index in 0..live.sheets.len() {
        for (live, back) in layout(live, index).iter().zip(&layout(&back, index)) {
            assert_eq!(live, back, "{when}, sheet {index}");
        }
    }
    let names = |wb: &Workbook| {
        let mut names: Vec<_> = wb.names.iter().map(|n| (n.0.clone(), n.2.trim_start_matches('=').to_owned())).collect();
        names.sort_unstable();
        names
    };
    assert_eq!(names(live), names(&back), "{when}");
    back
}

#[test]
fn columns_can_be_inserted_and_deleted_in_an_original_wps_file() {
    type Edit = fn(&mut Workbook);
    let edits: [(&str, Edit); 8] = [
        ("insert", |wb| apply_structural_wb(wb, 0, &Structural::InsertCols { at: 1, n: 1 })),
        ("insert first", |wb| apply_structural_wb(wb, 0, &Structural::InsertCols { at: 0, n: 2 })),
        ("delete", |wb| apply_structural_wb(wb, 0, &Structural::DeleteCols { at: 2, n: 1 })),
        ("delete first", |wb| apply_structural_wb(wb, 0, &Structural::DeleteCols { at: 0, n: 1 })),
        ("insert and fill", |wb| {
            apply_structural_wb(wb, 0, &Structural::InsertCols { at: 2, n: 1 });
            wb.sheets[0].set(4, 2, Cell { value: Value::text("新列"), formula: None });
            wb.sheets[0].set(5, 2, formula("=SUM(A5:B9)"));
        }),
        ("rows and columns", |wb| {
            apply_structural_wb(wb, 0, &Structural::InsertCols { at: 1, n: 1 });
            apply_structural_wb(wb, 0, &Structural::InsertRows { at: 6, n: 2 });
            apply_structural_wb(wb, 0, &Structural::DeleteCols { at: 4, n: 1 });
        }),
        ("insert and take back", |wb| {
            apply_structural_wb(wb, 0, &Structural::InsertCols { at: 1, n: 1 });
            apply_structural_wb(wb, 0, &Structural::DeleteCols { at: 1, n: 1 });
        }),
        ("insert and add a sheet", |wb| {
            apply_structural_wb(wb, 0, &Structural::InsertCols { at: 1, n: 1 });
            let mut sheet = Sheet::new("新增");
            sheet.set(0, 0, num(1.0));
            wb.sheets.push(sheet);
        }),
    ];
    let dir = dir("columns");
    for (what, edit) in edits {
        let path = dir.0.join("w.xls");
        std::fs::copy(LEDGER, &path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        edit(&mut wb);
        recalc_all_force(&mut wb);
        let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert_same_layout(&wb, &path, what);

        // The same window goes on editing and saves again.
        receipt.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty(), "{what}");
        apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 3, n: 1 });
        wb.sheets[0].set(6, 3, num(12.5));
        recalc_all_force(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{what}, second time: {e:#}"));
        assert_same_layout(&wb, &path, what);
    }
}

#[test]
fn undone_column_edits_leave_the_original_file_as_it_was() {
    let dir = dir("columns-undo");
    let path = dir.0.join("w.xls");
    let original = {
        let mut wb = xlsx::load(Path::new(LEDGER)).unwrap();
        recalc_all_force(&mut wb);
        layout(&wb, 0)
    };
    for op in [Structural::InsertCols { at: 1, n: 2 }, Structural::DeleteCols { at: 2, n: 1 }] {
        std::fs::copy(LEDGER, &path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();
        let before = sheetcore::undo::snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let after = before.capture_after(&wb);
        stack.push_structure("列", before, after, (0, 0, 0));

        // Saved, taken back, and saved again: the file has to follow in both directions.
        recalc_all_force(&mut wb);
        let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        assert_same_layout(&wb, &path, "done");
        receipt.apply_to(&mut wb);
        assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        recalc_all_force(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{op:?} taken back: {e:#}"));
        let back = assert_same_layout(&wb, &path, "taken back");
        assert_eq!(layout(&back, 0), original);
    }
}

#[test]
fn column_edits_move_names_notes_and_foreign_formulas_in_a_file_written_by_cellan() {
    let dir = dir("columns-names");
    let path = dir.0.join("n.xls");
    let mut wb = Workbook::new_blank();
    grid(&mut wb.sheets[0]);
    let first = wb.sheets[0].name.clone();
    let text = |s: &str| Cell { value: Value::text(s), formula: None };
    wb.names.push(("数量".into(), None, format!("'{first}'!$B$1:$B$5")));
    wb.names.push(("首列".into(), None, format!("'{first}'!$A$1:$A$5")));
    wb.sheets[0].set(6, 5, formula("SUM(B1:B5*C1:C5)"));
    wb.sheets[0].set(7, 5, formula("SUM(数量)"));
    wb.sheets[0].set(8, 5, formula("$C$1&C2&\"件\""));
    for (row, col) in [(1, 0), (2, 2)] {
        let note = sheetcore::notes::Note { r: row, c: col, author: "审计".into(), text: format!("批注{col}") };
        wb.sheets[0].notes.insert(CellRef::new(row, col), note);
    }
    let mut other = Sheet::new("汇总");
    other.set(0, 0, text("合计"));
    other.set(0, 1, formula(&format!("SUM('{first}'!C1:C5)")));
    wb.sheets.push(other);
    recalc_all_force(&mut wb);
    xls_write::write(&path, &wb).unwrap();

    let ops = [
        Structural::InsertCols { at: 1, n: 1 },
        Structural::DeleteCols { at: 2, n: 1 },
        Structural::InsertCols { at: 0, n: 3 },
        Structural::DeleteCols { at: 5, n: 1 },
    ];
    for (step, op) in ops.iter().enumerate() {
        let mut wb = xlsx::load(&path).unwrap();
        apply_structural_wb(&mut wb, 0, op);
        recalc_all_force(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("step {step}: {e:#}"));
        assert_same_layout(&wb, &path, &format!("step {step}"));
    }
}

#[test]
fn formats_of_whole_columns_and_rows_are_saved_into_the_original_file() {
    let dir = dir("axis-styles");
    let path = dir.0.join("w.xls");
    std::fs::copy(LEDGER, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    let mut style = wb.styles.get(0).clone();
    style.bold = true;
    style.fill = Some([255, 255, 0]);
    style.format = "#,##0.000".into();
    let marked = wb.styles.intern(style);
    let clear = |sheet: &mut Sheet, wanted: &dyn Fn(u32, u32) -> bool| {
        let at: Vec<CellRef> = sheet.styles.iter().map(|(at, _)| at).filter(|at| wanted(at.row, at.col)).collect();
        for at in at {
            sheet.styles.remove(&at);
        }
    };
    clear(&mut wb.sheets[0], &|r, c| c == 3 || c == 20 || r == 5 || r == 90);
    for col in [3, 20] {
        wb.sheets[0].set_col_style(col, marked);
    }
    for row in [5, 90] {
        wb.sheets[0].set_row_style(row, marked);
    }
    recalc_all_force(&mut wb);
    assert!(xlsx::will_preserve_biff8_container(&wb, &path));
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let back = assert_same_layout(&wb, &path, "marked");
    let bold = |wb: &Workbook, r, c| wb.styles.get(wb.sheets[0].style_of(r, c)).bold;
    for (r, c) in [(8, 3), (400, 3), (400, 20), (5, 0), (5, 40), (90, 7)] {
        assert!(bold(&back, r, c), "({r}, {c})");
    }
    assert!(!bold(&back, 400, 4));
    assert_eq!(back.sheets[0].cols.size(20), wb.sheets[0].cols.size(20), "the width stays the default");

    // Taking the formats back, together with an inserted column.
    receipt.apply_to(&mut wb);
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
    clear(&mut wb.sheets[0], &|r, c| c == 4 || r == 90);
    wb.sheets[0].col_styles.remove(&4);
    wb.sheets[0].row_styles.remove(&90);
    recalc_all_force(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let back = assert_same_layout(&wb, &path, "taken back");
    assert!(!bold(&back, 400, 4) && !bold(&back, 90, 7));
    assert!(bold(&back, 400, 21) && bold(&back, 5, 0));
}

/// Excel lets formats fall off the last column and refuses to push data off it.
#[test]
fn inserted_columns_push_formats_but_not_data_off_the_last_column() {
    let dir = dir("last-column");
    for source in ["written.xls", "wps.xls"] {
        let path = dir.0.join(source);
        if source == "written.xls" {
            let mut wb = Workbook::new_blank();
            grid(&mut wb.sheets[0]);
            let mut style = wb.styles.get(0).clone();
            style.bold = true;
            let bold = wb.styles.intern(style);
            for col in 0..256 {
                wb.sheets[0].set_col_style(col, bold);
                wb.sheets[0].cols.set(col, 120.0);
            }
            xls_write::write(&path, &wb).unwrap();
        } else {
            std::fs::copy(LEDGER, &path).unwrap();
            let mut wb = xlsx::load(&path).unwrap();
            wb.sheets[0].filter = Some(sheetcore::sort_filter::Filter::new(3, 0, 20, 255));
            wb.sheets[0].filter_dirty = true;
            xlsx::save_atomic(&path, &wb).unwrap();
        }
        let mut wb = xlsx::load(&path).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 2 });
        recalc_all_force(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{source}: {e:#}"));
        if let Some(filter) = &mut wb.sheets[0].filter {
            assert_eq!(filter.range.3, 257);
            filter.range.3 = 255;
        }
        assert_same_layout(&wb, &path, source);

        let mut wb = xlsx::load(&path).unwrap();
        wb.sheets[0].set(3, 255, num(5.0));
        xlsx::save_atomic(&path, &wb).unwrap();
        let kept = std::fs::read(&path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
        assert!(xlsx::save_atomic(&path, &wb).is_err(), "{source}: the number in IV4 would be lost");
        assert_eq!(std::fs::read(&path).unwrap(), kept);
    }
}

// 写一个标准形式的合成 XLS，然后仅把 SUM 的一基名称编号指向同工作表的内置范围。
// 不依赖写出器具备新建内置名称公式的能力，绝不修改已有样本。
fn m06_builtin_xls(p: &Path, case: &str) {
    let mut w = Workbook::new_blank();
    if case == "other" {
        w.sheets.push(Sheet::new("ZOther"));
    }
    let area = case == "area";
    for (si, s) in w.sheets.iter_mut().enumerate() {
        s.set(
            0,
            0,
            Cell {
                value: Value::text("Amount"),
                formula: None,
            },
        );
        let (x, y) = if area {
            (12., 13.)
        } else if si == 0 {
            (11., 33.)
        } else {
            (111., 333.)
        };
        s.set(1, 0, num(x));
        s.set(2, 0, num(y));
        if !area {
            s.filter = Some(sheetcore::sort_filter::Filter::new(0, 0, 2, 0));
            s.filter_dirty = true;
        }
        if area || case == "print-after" {
            s.page.print_area = Some((0, 0, if area { 2 } else { 1 }, 0));
            s.page_dirty = true;
        }
    }
    w.names
        .push(("SeedOnly".into(), None, "Sheet1!$A$1:$A$3".into()));
    w.names_dirty = true;
    let c = if area { 3 } else { 1 };
    w.sheets[0].set(0, c, formula("=SUM(SeedOnly)"));
    recalc_all_force(&mut w);
    assert_eq!(number(&w, 0, c), if area { 25. } else { 44. });
    xls_write::write(p, &w).unwrap();
    let mut bytes = stream(p);
    let mut labels = Vec::new();
    let mut token = None;
    for (off, tag, b) in records(&bytes) {
        if tag == 0x0018 {
            labels.push((off, bytes[off..off + 4 + b.len()].to_vec()));
        }
        if tag == FORMULA && (word(b, 0), word(b, 2)) == (0, c as u16) {
            assert!(matches!(b[22], 0x23 | 0x43 | 0x63));
            assert_eq!(word(b, 23), 1);
            assert!(token.replace(off + 4 + 23).is_none());
        }
    }
    if case == "print-after" {
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[1].1[4 + 15], 0x06);
        assert_eq!(labels[2].1[4 + 15], 0x0d);
        // 同长替换两个相邻 NAME 区段的总长度。其他工作表偏移不变。
        let start = labels[1].0;
        assert_eq!(start + labels[1].1.len(), labels[2].0);
        let combined = [labels[2].1.as_slice(), labels[1].1.as_slice()].concat();
        bytes[start..start + combined.len()].copy_from_slice(&combined);
    }
    let index = token.unwrap();
    bytes[index..index + 2].copy_from_slice(&2u16.to_le_bytes());
    store(p, &bytes);
    let names = bodies(p, 0x0018);
    assert_eq!(
        names.len(),
        if matches!(case, "other" | "print-after") {
            3
        } else {
            2
        }
    );
    assert_eq!(names[1][15], if area { 0x06 } else { 0x0d });
    assert_eq!(word(&names[1], 8), 1);
    if case == "other" {
        assert_eq!((names[2][15], word(&names[2], 8)), (0x0d, 2));
    }
    if case == "print-after" {
        assert_eq!(names[2][15], 0x06);
    }
    // 消除同值辅助名称造成的假阳性，核实真正的被引用序号。
    let (token, arr) = stored_formula(p, 0, c as u16);
    assert!(arr.is_none());
    assert_eq!(word(&token, 1), 2);
    assert_eq!(
        stored_number(p, 0, 0, c as u16),
        if area { 25. } else { 44. }
    );
    ::cfb::open_rw(p)
        .unwrap()
        .create_storage("/MsoDataStore")
        .unwrap();
}

#[test]
fn builtins_are_evaluable_with_live_print_and_filter_ranges() {
    use sheetcore::formula::{deps::Deps, recalc_dirty};
    let dir = tempfile::tempdir().unwrap();
    for kind in ["xlsx", "area", "single"] {
        let filter = kind == "single";
        let c = if filter { 1 } else { 3 };
        let p = dir.path().join(format!(
            "current-{kind}.{}",
            if kind == "xlsx" { "xlsx" } else { "xls" }
        ));
        if kind == "xlsx" {
            let mut w = Workbook::new_blank();
            let s = &mut w.sheets[0];
            s.set(
                0,
                0,
                Cell {
                    value: Value::text("Amount"),
                    formula: None,
                },
            );
            s.set(1, 0, num(12.));
            s.set(2, 0, num(13.));
            s.page.print_area = Some((0, 0, 2, 0));
            s.page_dirty = true;
            s.set(
                0,
                c,
                Cell {
                    value: Value::Number(25.),
                    formula: Some("=SUM(A2:A3)".into()),
                },
            );
            xlsx::save_atomic(&p, &w).unwrap();
            let part = "xl/worksheets/sheet1.xml";
            let xml =
                String::from_utf8(sheetcore::fixups::read_part_file(&p, part).unwrap()).unwrap();
            assert_eq!(xml.matches("SUM(A2:A3)").count(), 1);
            let input = xml.replace("SUM(A2:A3)", "SUM(_xlnm.Print_Area)");
            sheetcore::fixups::write_parts(&p, &[(part.into(), input.into_bytes())]).unwrap();
        } else {
            m06_builtin_xls(&p, kind);
        }
        let mut w = xlsx::load(&p).unwrap();
        let expected = if filter { 44. } else { 25. };
        if filter {
            assert_eq!(w.sheet(0).filter.as_ref().unwrap().range, (0, 0, 2, 0));
        } else {
            assert_eq!(w.sheet(0).page.print_area, Some((0, 0, 2, 0)));
        }
        let name = if filter {
            "_FilterDatabase"
        } else {
            "Print_Area"
        };
        assert!(w.sheet(0).formula_of(0, c).unwrap().contains(name));
        assert_eq!(number(&w, 0, c), expected);
        recalc_all_force(&mut w);
        assert_eq!(number(&w, 0, c), expected, "{kind}");
        let deps = Deps::build_after_recalc(&w);
        assert!(deps.closure(&[(0, 1, 0)]).contains(&(0, 0, c)));
        assert!(!deps.closure(&[(0, 9, 0)]).contains(&(0, 0, c)));
        w.sheets[0].set(1, 0, num(if filter { 21. } else { 22. }));
        assert_eq!(recalc_dirty(&mut w, &deps, &[(0, 1, 0)]), 1);
        assert_eq!(number(&w, 0, c), expected + 10.);
        recalc_all_force(&mut w);
        assert_eq!(number(&w, 0, c), expected + 10.);
        if kind == "xlsx" {
            w.dirty = true;
            xlsx::save_atomic(&p, &w).unwrap();
            let mut read = xlsx::load(&p).unwrap();
            assert_eq!(number(&read, 0, c), 35.);
            recalc_all_force(&mut read);
            assert_eq!(number(&read, 0, c), 35.);
        }
    }
}

#[test]
fn closing_filter_never_retargets_a_live_name_to_a_successor() {
    let dir = tempfile::tempdir().unwrap();
    for kind in ["other", "single", "print-after"] {
        let p = dir.path().join(format!("{kind}.xls"));
        m06_builtin_xls(&p, kind);
        let original = std::fs::read(&p).unwrap();
        let mut w = xlsx::load(&p).unwrap();
        assert!(
            w.biff8_source.is_some(),
            "must test the native original-container path"
        );
        assert!(w.sheets[0].filter.is_some());
        assert_eq!(number(&w, 0, 1), 44.);
        assert!(
            w.sheet(0)
                .formula_of(0, 1)
                .unwrap()
                .contains("_FilterDatabase")
        );
        // 故意不先 F9，隔离 #324。重算失败不能成为本题关筛选后写错的先决条件。
        w.sheets[0].filter = None;
        w.sheets[0].filter_dirty = true;
        w.dirty = true;
        match xlsx::save_atomic(&p, &w) {
            Err(e) => {
                assert_eq!(std::fs::read(&p).unwrap(), original);
                assert!(w.dirty && w.sheets[0].filter.is_none());
                let msg = format!("{e:#}");
                assert!(
                    ["名称", "筛选", "公式", "name", "filter", "formula"]
                        .iter()
                        .any(|needle| msg.to_lowercase().contains(*needle)),
                    "unexpected refusal {msg}"
                );
                eprintln!("{kind}: refused with original preserved: {msg}");
            }
            Ok(()) => {
                let names = bodies(&p, 0x18);
                let (tokens, _) = stored_formula(&p, 0, 1);
                assert!(matches!(tokens[0], 0x23 | 0x43 | 0x63));
                let n = word(&tokens, 1);
                assert!(n > 0);
                let record = &names[usize::from(n) - 1];
                // 同名继承者既要比作用表也要比实际所指的内置三维范围。
                assert_eq!(word(record, 8), 1, "ordinal {n} moved to a different sheet");
                assert_eq!(word(record, 0) & 0x21, 0x21);
                assert_eq!(record[15], 0x0d);
                let base = 15 + if record[14] & 1 != 0 { 2 } else { 1 };
                let area = &record[base..];
                assert!(matches!(area[0], 0x3b | 0x5b | 0x7b));
                assert_eq!(
                    (word(area, 3), word(area, 5), word(area, 7), word(area, 9)),
                    (0, 2, 0, 0)
                );
                let externs = bodies(&p, 0x0017);
                let xti = usize::from(word(area, 1));
                assert_eq!(externs.len(), 1);
                assert!(xti < usize::from(word(&externs[0], 0)));
                let tab = &externs[0][2 + xti * 6..];
                assert_eq!(
                    (word(tab, 0), word(tab, 2), word(tab, 4)),
                    (0, 0, 0),
                    "must still name Sheet1!A1:A3"
                );
                let mut read = xlsx::load(&p).unwrap();
                assert!(read.sheet(0).filter.is_none());
                assert_eq!(number(&read, 0, 1), 44.);
                recalc_all_force(&mut read);
                assert_eq!(number(&read, 0, 1), 44.);
                if kind == "other" {
                    assert!(read.sheet(1).filter.is_some());
                    assert_eq!(read.sheet(1).value(1, 0), Value::Number(111.));
                    assert_eq!(read.sheet(1).value(2, 0), Value::Number(333.));
                }
                eprintln!("{kind}: persisted with original scope, requires external recalc");
            }
        }
    }
}

fn m06_assert_array_cell(path: &Path, r: u16, c: u16, array_expected: bool, value: f64) {
    let (tokens, arr) = stored_formula(path, r, c);
    assert_eq!(stored_number(path, 0, r, c), value);
    assert_eq!(
        arr.is_some(),
        array_expected,
        "r={r} c={c} token={tokens:?}"
    );
    if let Some(body) = arr {
        assert_eq!(tokens, [1, r as u8, 0, c as u8, 0], "PtgExp");
        assert_eq!(
            (word(&body, 0), word(&body, 2), body[4], body[5]),
            (r, r, c as u8, c as u8)
        );
        assert!(word(&body, 12) > 0);
    } else {
        assert_ne!(tokens[0], 1);
    }
}

fn m06_keep_original(p: &Path, w: &Workbook) -> Workbook {
    xls_write::write(p, w).unwrap();
    ::cfb::open_rw(p)
        .unwrap()
        .create_storage("/MsoDataStore")
        .unwrap();
    let back = xlsx::load(p).unwrap();
    assert!(
        back.biff8_source.is_some(),
        "test requires original package"
    );
    back
}

#[test]
fn xls_alias_chains_keep_array_multiplication_but_not_scalar_multiplication() {
    let dir = tempfile::tempdir().unwrap();
    for existing in [false, true] {
        let p = dir.path().join(format!("alias-{existing}.xls"));
        let mut w = Workbook::new_blank();
        for (i, n) in [2., 3., 5., 7., 11.].into_iter().enumerate() {
            w.sheets[0].set(i as u32, 0, num(n));
        }
        for (alias, target) in [
            ("Units", "'Sheet1'!$A$1:$A$5"),
            ("VolAlias", "Units"),
            ("UnitsLink", "Units"),
            ("ChainAlias", "VolAlias"),
        ] {
            w.names.push((alias.into(), None, target.into()));
        }
        w.names_dirty = true;
        if existing {
            w = m06_keep_original(&p, &w);
        }
        let inputs = [
            "=SUM(Units*2)",
            "=SUM(VolAlias*2)",
            "=SUM(UnitsLink*2)",
            "=SUM(ChainAlias*2)",
            "=SUM(VolAlias)*2",
            "=SUM(A1:A5*2)",
        ];
        for (r, expression) in inputs.iter().enumerate() {
            w.sheets[0].set(r as u32, 4, formula(expression));
        }
        w.dirty = true;
        recalc_all_force(&mut w);
        for r in 0..6 {
            assert_eq!(number(&w, r, 4), 56.);
        }
        xlsx::save_atomic(&p, &w).unwrap();
        for r in 0..6 {
            m06_assert_array_cell(&p, r, 4, r != 4, 56.);
        }
        let mut read = xlsx::load(&p).unwrap();
        for r in 0..6 {
            assert_eq!(number(&read, r, 4), 56.);
        }
        recalc_all_force(&mut read);
        for r in 0..6 {
            assert_eq!(number(&read, r, 4), 56.);
        }
    }
}

#[test]
fn xls_reference_returning_index_offset_are_arrays_only_for_range_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    for existing in [false, true] {
        let p = dir.path().join(format!("returns-{existing}.xls"));
        let mut w = Workbook::new_blank();
        for r in 0..3 {
            w.sheets[0].set(r, 0, num((r + 1) as f64));
        }
        if existing {
            w = m06_keep_original(&p, &w);
        }
        let cases = [
            ("=SUM(INDEX(A1:A3,0,1)*2)", true, 12.),
            ("=SUM(OFFSET(A1,0,0,3,1)*2)", true, 12.),
            ("=SUM(A1:A3*2)", true, 12.),
            ("=SUM(INDEX(A1:A3,0,1))", false, 6.),
            ("=SUM(OFFSET(A1,0,0,3,1))", false, 6.),
            ("=INDEX(A1:A3,2,1)*2", false, 4.),
        ];
        for (j, (input, _, _)) in cases.iter().enumerate() {
            w.sheets[0].set(1, j as u32 + 1, formula(input));
        }
        w.dirty = true;
        recalc_all_force(&mut w);
        xlsx::save_atomic(&p, &w).unwrap();
        let mut read = xlsx::load(&p).unwrap();
        for (j, (_, array, value)) in cases.into_iter().enumerate() {
            assert_eq!(number(&w, 1, j as u32 + 1), value);
            m06_assert_array_cell(&p, 1, j as u16 + 1, array, value);
            assert_eq!(number(&read, 1, j as u32 + 1), value);
        }
        recalc_all_force(&mut read);
        for (j, (_, _, value)) in cases.into_iter().enumerate() {
            assert_eq!(number(&read, 1, j as u32 + 1), value);
        }
    }
}

#[test]
fn biff_name_index_not_decoded_as_the_callers_shadowing_local() {
    let dir = tempfile::tempdir().unwrap();
    for (j, tabs) in [["Alpha", "Beta"], ["Beta", "Alpha"], ["O'Jan", "Beta"]]
        .into_iter()
        .enumerate()
    {
        let mut w = Workbook::new_blank();
        w.sheets[0].name = tabs[0].into();
        w.sheets.push(Sheet::new(tabs[1]));
        let price = |si: usize| if tabs[si] == "Beta" { 20. } else { 10. };
        for si in 0..2 {
            w.names
                .push(("Rate".into(), Some(si), price(si).to_string()));
            for r in 0..2 {
                w.sheets[si].set(r, 1, formula("=Rate"));
            }
        }
        w.names_dirty = true;
        recalc_all_force(&mut w);
        let p = dir.path().join(format!("rate-{j}.xls"));
        xls_write::write(&p, &w).unwrap();
        let names = bodies(&p, 0x18);
        assert_eq!(names.len(), 2);
        for body in &names {
            assert_eq!(&body[15..19], b"Rate");
            assert!(matches!(word(body, 8), 1 | 2));
        }
        // 两表的同名本地项有不同一基序号。依次令 B1 指向对表，B2 留本表。
        let mut bytes = stream(&p);
        let forms = records(&bytes)
            .into_iter()
            .filter_map(|(off, tag, b)| {
                if tag != FORMULA {
                    return None;
                }
                assert_eq!(word(b, 2), 1);
                assert!(matches!(b[22], 0x23 | 0x43 | 0x63));
                Some((off + 4, word(b, 0)))
            })
            .collect::<Vec<_>>();
        assert_eq!(forms.len(), 4);
        for (i, (at, row)) in forms.into_iter().enumerate() {
            let si = i / 2;
            let target = if row == 0 { 1 - si } else { si };
            let slot = names
                .iter()
                .position(|b| usize::from(word(b, 8)) == target + 1)
                .unwrap()
                + 1;
            bytes[at + 23..at + 25].copy_from_slice(&(slot as u16).to_le_bytes());
            let amount: f64 = price(target);
            bytes[at + 6..at + 14].copy_from_slice(&amount.to_le_bytes());
        }
        store(&p, &bytes);
        for mut read in [
            sheetcore::xls_read::load(&p).unwrap(),
            xlsx::load(&p).unwrap(),
        ] {
            for force in [false, true] {
                if force {
                    recalc_all_force(&mut read);
                }
                for si in 0..2 {
                    let s = read.sheet(si);
                    assert_eq!(s.name, tabs[si]);
                    assert_eq!(s.value(0, 1), Value::Number(price(1 - si)));
                    assert_eq!(s.value(1, 1), Value::Number(price(si)));
                    let f = s.formula_of(0, 1).unwrap();
                    assert!(
                        f.contains(&tabs[1 - si].replace('\'', "''")) && f.ends_with("!Rate"),
                        "{f}"
                    );
                }
            }
            let output = p.with_file_name(format!("rewritten-{j}.xls"));
            xls_write::write(&output, &read).unwrap();
            let mut saved = xlsx::load(&output).unwrap();
            recalc_all_force(&mut saved);
            for si in 0..2 {
                assert_eq!(saved.sheet(si).value(0, 1), Value::Number(price(1 - si)));
                assert_eq!(saved.sheet(si).value(1, 1), Value::Number(price(si)));
            }
        }
    }
}

#[test]
fn xls_hidden_flag_is_written_and_an_independent_flag_on_input_is_honoured() {
    let dir = tempfile::tempdir().unwrap();
    for (i, (hidden, flip)) in [(false, false), (false, true), (true, false)]
        .into_iter()
        .enumerate()
    {
        let p = dir.path().join(format!("tax-{i}.xls"));
        let mut w = Workbook::new_blank();
        w.names.push(("TaxInternal".into(), None, "0.13".into()));
        w.names_dirty = true;
        if hidden {
            w.mark_name_hidden("TaxInternal", None);
        }
        w.sheets[0].set(1, 1, formula("=TaxInternal"));
        recalc_all_force(&mut w);
        xls_write::write(&p, &w).unwrap();
        let mut data = stream(&p);
        let offset = records(&data)
            .into_iter()
            .find_map(|(at, tag, b)| {
                if tag == 0x18 && b[3] == 11 && b.get(15..26) == Some(b"TaxInternal".as_slice()) {
                    Some(at + 4)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(word(&data, offset) & 0x0b, if hidden { 1 } else { 0 });
        if flip {
            data[offset] |= 1;
            store(&p, &data);
        }
        for mut back in [
            sheetcore::xls_read::load(&p).unwrap(),
            xlsx::load(&p).unwrap(),
        ] {
            assert_eq!(back.is_name_hidden("TaxInternal", None), hidden || flip);
            assert_eq!(number(&back, 1, 1), 0.13);
            recalc_all_force(&mut back);
            assert_eq!(number(&back, 1, 1), 0.13);
        }
    }
}

#[test]
fn xls_grouped_root_subtraction_survives_native_delta_with_dependent_if() {
    let dir = tempfile::tempdir().unwrap();
    for native in [true, false] {
        for paren in [true, false] {
            let p = dir.path().join(format!("round-{native}-{paren}.xls"));
            let mut w = Workbook::new_blank();
            for (r, value) in [0.1, 0.2, 0.3].into_iter().enumerate() {
                w.sheets[0].set(r as u32, 0, num(value));
            }
            w.sheets[0].set(0, 1, formula("=A1+A2-A3"));
            w.sheets[0].set(1, 1, formula("=IF(B1=0,1,2)"));
            if native {
                w.names.push(("BusinessRate".into(), None, "0.07".into()));
                w.names_dirty = true;
            }
            recalc_all_force(&mut w);
            if native {
                w = m06_keep_original(&p, &w);
                assert!(xlsx::will_preserve_biff8_container(&w, &p));
            } else {
                xls_write::write(&p, &w).unwrap();
                w = xlsx::load(&p).unwrap();
                assert!(!xlsx::will_preserve_biff8_container(&w, &p));
            }
            assert_eq!((number(&w, 0, 1), number(&w, 1, 1)), (0., 1.));
            let (old, _) = stored_formula(&p, 0, 1);
            assert_ne!(old.last(), Some(&0x15));
            if paren {
                w.sheets[0].set(0, 1, formula("=(A1+A2-A3)"));
            }
            w.sheets[0].set(2, 2, num(17.));
            w.dirty = true;
            let exact = if paren {
                (0.1_f64 + 0.2_f64) - 0.3_f64
            } else {
                0.
            };
            if paren {
                assert_ne!(exact, 0.);
            }
            let branch = if paren { 2. } else { 1. };
            recalc_all_force(&mut w);
            assert_eq!((number(&w, 0, 1), number(&w, 1, 1)), (exact, branch));
            xlsx::save_atomic(&p, &w).unwrap();
            let (written, _) = stored_formula(&p, 0, 1);
            assert_eq!(
                written.last() == Some(&0x15),
                paren,
                "PtgParen at root {written:?}"
            );
            assert_eq!(stored_number(&p, 0, 0, 1), exact);
            assert_eq!(stored_number(&p, 0, 1, 1), branch);
            let mut got = xlsx::load(&p).unwrap();
            for force in [false, true] {
                if force {
                    recalc_all_force(&mut got);
                }
                assert_eq!((number(&got, 0, 1), number(&got, 1, 1)), (exact, branch));
                assert_eq!(number(&got, 2, 2), 17.);
            }
        }
    }
}

#[test]
fn xls_identical_formula_text_does_not_cancel_single_cell_cse_changes() {
    let dir = tempfile::tempdir().unwrap();
    for native in [true, false] {
        for (from, to) in [(true, false), (false, true), (true, true), (false, false)] {
            let p = dir.path().join(format!("array-{native}-{from}-{to}.xls"));
            let mut w = Workbook::new_blank();
            for r in 0..3 {
                w.sheets[0].set(r, 0, num((r + 1) as f64));
            }
            w.sheets[0].set(0, 1, formula("=SUM(A1:A3)"));
            if native {
                w.names.push(("BusinessRate".into(), None, "0.07".into()));
                w.names_dirty = true;
            }
            recalc_all_force(&mut w);
            let single = (CellRef::new(0, 1), (0, 1, 0, 1));
            if from {
                w.sheets[0].arrays.push(single);
            }
            if native {
                w = m06_keep_original(&p, &w);
            } else {
                xls_write::write(&p, &w).unwrap();
                w = xlsx::load(&p).unwrap();
            }
            assert_eq!(xlsx::will_preserve_biff8_container(&w, &p), native);
            m06_assert_array_cell(&p, 0, 1, from, 6.);
            assert_eq!(w.sheet(0).arrays.contains(&single), from);
            let original = w.sheet(0).formula_of(0, 1).unwrap().to_owned();
            w.sheets[0].arrays.clear();
            w.sheets[0].set(0, 1, formula(&original));
            if to {
                w.sheets[0].arrays.push(single);
            }
            w.sheets[0].set(1, 3, num(123.));
            w.dirty = true;
            recalc_all_force(&mut w);
            assert_eq!(w.sheet(0).arrays.contains(&single), to);
            xlsx::save_atomic(&p, &w).unwrap();
            m06_assert_array_cell(&p, 0, 1, to, 6.);
            let mut read = xlsx::load(&p).unwrap();
            assert_eq!(read.sheet(0).arrays.contains(&single), to);
            assert_eq!(read.sheet(0).arrays.len(), usize::from(to));
            assert_eq!(number(&read, 1, 3), 123.);
            recalc_all_force(&mut read);
            assert_eq!(number(&read, 0, 1), 6.);
        }
    }
}

#[test]
fn same_spelling_of_xls_range_and_local_scalar_resolves_per_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("local-over-global.xls");
    let mut w = Workbook::new_blank();
    w.sheets.push(Sheet::new("Local"));
    for (i, n) in [2., 3., 5., 7., 11.].into_iter().enumerate() {
        w.sheets[0].set(i as u32, 0, num(n));
    }
    w.names
        .push(("Units".into(), None, "Sheet1!$A$1:$A$5".into()));
    w.names.push(("Units".into(), Some(1), "20".into()));
    w.names_dirty = true;
    // E2 和 E3 坐标特意不同，旧 stored_formula 按坐标找第一条记录。
    w.sheets[0].set(1, 4, formula("=SUM(Units*2)"));
    w.sheets[1].set(2, 4, formula("=SUM(Units*2)"));
    recalc_all_force(&mut w);
    let verify = |w: &Workbook| {
        assert_eq!(w.sheet(0).value(1, 4), Value::Number(56.));
        assert_eq!(w.sheet(1).value(2, 4), Value::Number(40.));
    };
    verify(&w);
    xls_write::write(&p, &w).unwrap();
    m06_assert_array_cell(&p, 1, 4, true, 56.);
    let (tokens, array) = stored_formula(&p, 2, 4);
    assert_ne!(tokens[0], 1);
    assert!(array.is_none());
    assert_eq!(stored_number(&p, 1, 2, 4), 40.);
    let mut back = xlsx::load(&p).unwrap();
    verify(&back);
    recalc_all_force(&mut back);
    verify(&back);
}

#[test]
fn self_book_namex_resolves_foreign_local_before_calling_sheet_rate() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("self-namex.xls");
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "Alpha".into();
    w.sheets.push(Sheet::new("Beta"));
    for i in 0..2 {
        let n = ((i + 1) * 10) as f64;
        w.names.push(("Rate".into(), Some(i), n.to_string()));
        w.sheets[i].set(0, 0, num(n));
        w.sheets[i].set(0, 1, formula(if i == 0 { "=Beta!A1" } else { "=Alpha!A1" }));
    }
    w.names_dirty = true;
    recalc_all_force(&mut w);
    xls_write::write(&p, &w).unwrap();
    let names = bodies(&p, 0x0018);
    let xtis = bodies(&p, 0x0017);
    assert_eq!((names.len(), xtis.len()), (2, 1));
    let mut bytes = stream(&p);
    let offsets = records(&bytes)
        .into_iter()
        .filter_map(|(off, tag, b)| {
            if tag != FORMULA {
                return None;
            }
            assert_eq!((word(b, 0), word(b, 2), word(b, 20)), (0, 1, 7));
            assert!(matches!(b[22], 0x3a | 0x5a | 0x7a));
            Some(off + 4 + 22)
        })
        .collect::<Vec<_>>();
    assert_eq!(offsets.len(), 2);
    for (si, off) in offsets.into_iter().enumerate() {
        let target = 1 - si;
        let slot = names
            .iter()
            .position(|b| usize::from(word(b, 8)) == target + 1)
            .unwrap()
            + 1;
        let ixti = usize::from(word(&bytes, off + 1));
        let entry = &xtis[0][2 + ixti * 6..];
        assert_eq!(
            (word(entry, 0), word(entry, 2), word(entry, 4)),
            (0, target as u16, target as u16)
        );
        // PtgRef3d 与 PtgNameX 同长。沿用原自簿 externsheet 和缓存，只改操作数。
        bytes[off] = 0x59;
        bytes[off + 3..off + 7].copy_from_slice(&(slot as u32).to_le_bytes());
    }
    store(&p, &bytes);
    let mut read = xlsx::load(&p).unwrap();
    for (si, want) in [(0, "Beta!Rate"), (1, "Alpha!Rate")] {
        assert_eq!(
            read.sheet(si)
                .formula_of(0, 1)
                .unwrap()
                .replace('\'', "")
                .trim_start_matches('='),
            want
        );
    }
    recalc_all_force(&mut read);
    assert_eq!(read.sheet(0).value(0, 1), Value::Number(20.));
    assert_eq!(read.sheet(1).value(0, 1), Value::Number(10.));

    // Native copy can retain old PtgName bytes. Verify the fresh writer separately.
    for si in 0..2 {
        w.sheets[si].set(0, 1, formula(read.sheet(si).formula_of(0, 1).unwrap()));
    }
    recalc_all_force(&mut w);
    let output = dir.path().join("fresh-namex.xls");
    xls_write::write(&output, &w).unwrap();
    let xtis = bodies(&output, 0x17);
    assert_eq!(xtis.len(), 1);
    let all = bodies(&output, FORMULA);
    let mut first = all.iter().filter(|b| word(b, 0) == 0);
    for si in 0..2 {
        let form = first.next().unwrap();
        assert_eq!((word(form, 20), form[22]), (7, 0x59));
        let offset = 2 + usize::from(word(form, 23)) * 6;
        let target = (1 - si) as u16;
        let entry = &xtis[0][offset..];
        assert_eq!(
            (word(entry, 0), word(entry, 2), word(entry, 4)),
            (0, target, target)
        );
    }
    let mut again = xlsx::load(&output).unwrap();
    recalc_all_force(&mut again);
    assert_eq!(again.sheet(0).value(0, 1), Value::Number(20.));
    assert_eq!(again.sheet(1).value(0, 1), Value::Number(10.));
}

mod final_record_bounds {
    use super::*;

    // 支持的附加存储使读取器启用原包写回。纯 Workbook 则走轻量重建。
    fn keep_original(path: &Path) {
        let mut cf = ::cfb::open_rw(path).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/\u{5}SummaryInformation").unwrap().write_all(&[0u8; 64]).unwrap();
        cf.flush().unwrap();
    }

    #[test]
    fn xls_never_projects_a_new_range_just_because_it_crosses_iv() {
        let temp = dir("xls-range-limits");
        let mut accepted = Vec::new();
        for original in [false, true] {
            for kind in ["print", "merge", "filter"] {
                for last in [255, 256] {
                    let path = temp.0.join(format!("{original}-{kind}-{last}.xls"));
                    let mut seed = Workbook::new_blank();
                    seed.sheet_mut(0).set(0, 0, num(5.));
                    xls_write::write(&path, &seed).unwrap();
                    if original {
                        keep_original(&path);
                    }
                    let before = std::fs::read(&path).unwrap();
                    let mut w = xlsx::load(&path).unwrap();
                    assert_eq!(w.biff8_source.is_some(), original);
                    let s = w.sheet_mut(0);
                    let rect = (2, 252, 4, last);
                    match kind {
                        "print" => {
                            s.page.print_area = Some(rect);
                            s.page_dirty = true;
                        }
                        "merge" => s.merge_ranges([rect]),
                        "filter" => {
                            s.filter = Some(sheetcore::sort_filter::Filter::new(2, 252, 4, last));
                            s.filter_dirty = true;
                        }
                        _ => unreachable!(),
                    }
                    w.dirty = true;
                    let result = xlsx::save_atomic(&path, &w);
                    if original && kind == "print" && last == 255 {
                        // This writer cannot add a print-area name to a preserved stream.
                        let err = result.unwrap_err();
                        assert!(format!("{err:#}").contains("打印区域"), "{err:#}");
                        assert_eq!(std::fs::read(&path).unwrap(), before);
                        continue;
                    }
                    if last > 255 && result.is_err() {
                        if original {
                            let err = format!("{:#}", result.unwrap_err());
                            assert!(err.contains("最后一列（IV）"), "{kind} {err}");
                        }
                        assert_eq!(std::fs::read(&path).unwrap(), before);
                        assert!(w.dirty);
                        continue;
                    }
                    result.unwrap_or_else(|e| panic!("{kind} {original} {last} {e:#}"));
                    let copy = xlsx::load(&path).unwrap();
                    let sheet = copy.sheet(0);
                    let saved = match kind {
                        "print" => sheet.page.print_area,
                        "merge" => sheet.merges.at(2, 252),
                        _ => sheet.filter.as_ref().map(|f| f.range),
                    };
                    assert_eq!(sheet.value(0, 0), Value::Number(5.));
                    if last == 255 {
                        assert_eq!(saved, Some(rect), "{original} {kind}");
                    } else {
                        accepted.push((original, kind, saved));
                    }
                }
            }
        }
        assert!(accepted.is_empty(), "unsupported ranges were accepted as {accepted:?}");
    }

    #[test]
    fn xls_filter_projection_survives_adoption_but_not_a_new_header_or_condition() {
        let temp = dir("xls-shifted-filter");
        for original in [false, true] {
            let path = temp.0.join(format!("original-{original}.xls"));
            let mut seed = Workbook::new_blank();
            seed.sheet_mut(0).set(0, 0, num(5.));
            seed.sheet_mut(0).filter = Some(sheetcore::sort_filter::Filter::new(2, 0, 4, 255));
            seed.sheet_mut(0).filter_dirty = true;
            xls_write::write(&path, &seed).unwrap();
            if original {
                keep_original(&path);
            }
            let mut w = xlsx::load(&path).unwrap();
            assert_eq!(w.biff8_source.is_some(), original);
            apply_structural_wb(&mut w, 0, &Structural::InsertCols { at: 1, n: 2 });
            let filter = |w: &Workbook| w.sheet(0).filter.as_ref().unwrap().range;
            for value in [7., 9.] {
                w.sheet_mut(0).set(0, 0, num(value));
                w.dirty = true;
                recalc_all_force(&mut w);
                assert_eq!(filter(&w), (2, 0, 4, 257));
                if !original {
                    // Simple BIFF preflight already refuses an out-of-range filter.
                    let before = std::fs::read(&path).unwrap();
                    assert!(xlsx::save_atomic_with_receipt(&path, &w).is_err());
                    assert!(w.dirty);
                    assert_eq!(std::fs::read(&path).unwrap(), before);
                    break;
                }
                let receipt = xlsx::save_atomic_with_receipt(&path, &w).unwrap();
                receipt.adopt_document(&mut w, &path, true);
                assert_eq!(filter(&w), (2, 0, 4, 257));
                let reopened = xlsx::load(&path).unwrap();
                assert_eq!(filter(&reopened), (2, 0, 4, 255));
                assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(value));
            }
            if !original {
                continue;
            }
            let before = std::fs::read(&path).unwrap();
            for case in ["header", "condition", "extend"] {
                let mut edit = w.clone();
                let s = edit.sheet_mut(0);
                let f = s.filter.as_mut().unwrap();
                match case {
                    "header" => f.range.0 = 1,
                    "condition" => { f.allows.insert(256, ["X".to_owned()].into_iter().collect()); }
                    "extend" => f.range.3 += 1,
                    _ => unreachable!(),
                }
                s.filter_dirty = true;
                edit.dirty = true;
                assert!(xlsx::save_atomic(&path, &edit).is_err(), "accepted {original} {case}");
                assert!(edit.dirty);
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
    }

    #[test]
    fn xls_preserves_a_uniform_shift_but_refuses_new_tail_layout_even_beside_iv() {
        let temp = dir("xls-tail-budget");
        for original in [false, true] {
            for case in [
                "width",
                "adjacent",
                "style",
                "styles",
                "value",
                "uniform",
                "edited",
                "manual-same",
                "replace-both",
                "edited-before",
                "copy",
                "undone",
            ] {
                let path = temp.0.join(format!("{original}-{case}.xls"));
                let mut seed = Workbook::new_blank();
                seed.sheet_mut(0).set(0, 0, num(5.));
                if matches!(case, "uniform" | "edited" | "manual-same" | "replace-both" | "copy" | "undone") {
                    let s = seed.styles.intern(CellStyle { bold: true, ..Default::default() });
                    for c in 0..256 {
                        seed.sheet_mut(0).cols.set(c, 120.);
                        seed.sheet_mut(0).set_col_style(c, s);
                    }
                }
                xls_write::write(&path, &seed).unwrap();
                if original {
                    keep_original(&path);
                }
                let raw = std::fs::read(&path).unwrap();
                let mut w = xlsx::load(&path).unwrap();
                assert_eq!(w.biff8_source.is_some(), original);
                match case {
                    "manual-same" => {
                        let width = w.sheet(0).cols.size(255);
                        w.sheet_mut(0).cols.set(256, width);
                    }
                    "copy" => {
                        let mut second = w.sheet(0).clone();
                        second.renew_identity();
                        second.name = "副表".into();
                        w.sheets.push(second);
                        apply_structural_wb(&mut w, 1, &Structural::InsertCols { at: 1, n: 1 });
                    }
                    "uniform" | "edited" | "replace-both" | "edited-before" | "undone" => {
                        if case == "edited-before" {
                            w.sheet_mut(0).cols.set(254, 190.);
                            w.sheet_mut(0).cols.set(255, 190.);
                        }
                        apply_structural_wb(&mut w, 0, &Structural::InsertCols { at: 1, n: 1 });
                        assert!(w.sheet(0).cols.custom_size_at(256).is_some());
                        if case == "undone" {
                            apply_structural_wb(&mut w, 0, &Structural::DeleteCols { at: 1, n: 1 });
                            let width = w.sheet(0).cols.size(255);
                            w.sheet_mut(0).cols.set(256, width);
                        }
                        if matches!(case, "edited" | "replace-both") {
                            w.sheet_mut(0).cols.set(256, 190.);
                        }
                        if case == "replace-both" {
                            w.sheet_mut(0).cols.set(255, 190.);
                        }
                    }
                    "style" | "styles" => {
                        for c in if case == "style" { 256..257 } else { 255..257 } {
                            let fill = if c == 255 { [255, 0, 0] } else { [0, 255, 0] };
                            let id = w.styles.intern(CellStyle { fill: Some(fill), ..Default::default() });
                            w.sheet_mut(0).set_style(0, c, id);
                        }
                    }
                    _ => {
                        if case != "width" {
                            w.sheet_mut(0).cols.set(255, 130.);
                        }
                        w.sheet_mut(0).cols.set(256, 190.);
                        if case == "value" {
                            w.sheet_mut(0).set(0, 256, num(77.));
                        }
                    }
                }
                w.sheet_mut(0).layout_dirty = true;
                w.dirty = true;
                recalc_all_force(&mut w);
                let result = xlsx::save_atomic_with_receipt(&path, &w);
                eprintln!("template={original} layout={case} saved={}", result.is_ok());
                if case == "uniform" {
                    result.unwrap().adopt_document(&mut w, &path, true);
                    let fresh = xlsx::load(&path).unwrap();
                    assert_eq!(fresh.sheet(0).value(0, 0), Value::Number(5.));
                    assert!((fresh.sheet(0).cols.size(255) - 120.).abs() < 2.);
                    assert!(fresh.styles.get(fresh.sheet(0).style_of(0, 255)).bold);
                    assert!(w.sheet(0).cols.custom_size_at(256).is_some(), "writer must not clip live");
                    w.sheet_mut(0).set(0, 0, num(9.));
                    w.dirty = true;
                    let next = xlsx::save_atomic_with_receipt(&path, &w).unwrap();
                    next.adopt_document(&mut w, &path, true);
                    assert_eq!(xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(9.));
                    let saved = std::fs::read(&path).unwrap();
                    w.sheet_mut(0).cols.set(256, 195.);
                    w.sheet_mut(0).layout_dirty = true;
                    w.dirty = true;
                    assert!(xlsx::save_atomic_with_receipt(&path, &w).is_err());
                    assert!(w.dirty);
                    assert_eq!(std::fs::read(&path).unwrap(), saved);
                } else {
                    assert!(result.is_err(), "accepted {case}");
                    assert!(w.dirty);
                    assert_eq!(std::fs::read(&path).unwrap(), raw);
                    if !matches!(case, "edited" | "copy") {
                        let mut new = Workbook::new_blank();
                        new.styles = w.styles.clone();
                        new.sheets[0] = w.sheets[0].clone();
                        let rebuild = temp.0.join(format!("rebuilt-{case}.xls"));
                        assert!(xlsx::save_atomic(&rebuild, &new).is_err(), "rebuilt {case}");
                        assert!(!rebuild.exists());
                    }
                }
            }
        }
    }

    #[test]
    fn xls_crn_no_partial_external_value_or_change_after_offline_recalc() {
        let temp = dir("xls-external-records");
        for (i, input) in [
            "x".repeat(1),
            "x".repeat(255),
            "x".repeat(256),
            "x".repeat(300),
            "x".repeat(253) + "😃",
            "x".repeat(254) + "😃",
        ]
        .into_iter()
        .enumerate()
        {
            let path = temp.0.join(format!("text-{i}.xls"));
            let mut w = Workbook::new_blank();
            // BIFF8 使用兼容版本 1，LEN 按 UTF-16 码元计数，不能拿新版 Unicode
            // 标量计数和旧版公式语义的差别冒充外链缓存被截断。
            w.compatibility_version = 1;
            let mut link = sheetcore::xlinks::ExternalBook {
                index: 1,
                target: "absent.xls".into(),
                sheets: vec!["Data".into()],
                refreshed: true,
                ..Default::default()
            };
            link.cache.insert((0, 0, 1), Value::text(input.clone()));
            // The formula refers only to B1. Neither another worksheet slot nor
            // an unreferenced E5 on the same sheet should block a legitimate save.
            for sid in [0, 2] {
                link.cache.insert((sid, 4, 4), Value::text("not-emitted".repeat(32)));
            }
            w.links.push(link);
            w.sheet_mut(0).set(0, 0, formula("=LEN([1]Data!B1)"));
            recalc_all_force(&mut w);
            let before = w.sheet(0).value(0, 0);
            assert_eq!(before, Value::Number(input.encode_utf16().count() as f64));
            let warnings = xls_write::compatibility_warnings(&w);
            let result = xlsx::save_atomic(&path, &w);
            eprintln!("crn utf16={} saved={} LEN={before:?}", input.encode_utf16().count(), result.is_ok());
            if input.encode_utf16().count() > 255 {
                assert!(result.is_err(), "the cache was shortened");
                assert!(!path.exists());
                assert!(warnings.iter().any(|s| s.contains("255") || s.contains("外部") || s.contains("外链")));
            } else {
                result.unwrap();
                let mut read = xlsx::load(&path).unwrap();
                assert_eq!(read.sheet(0).value(0, 0), before);
                assert_eq!(read.links[0].cache.get(&(0, 0, 1)), Some(&Value::text(input)));
                for sid in [0, 2] {
                    assert!(!read.links[0].cache.contains_key(&(sid, 4, 4)));
                }
                assert!(warnings.iter().all(|s| !s.contains("255")));
                recalc_all_force(&mut read);
                assert_eq!(read.sheet(0).value(0, 0), before);
                if i == 1 {
                    if read.biff8_source.is_none() {
                        keep_original(&path);
                        read = xlsx::load(&path).unwrap();
                    }
                    assert!(read.biff8_source.is_some());
                    let raw = std::fs::read(&path).unwrap();
                    read.links[0].cache.insert((0, 0, 1), Value::text("x".repeat(256)));
                    read.links[0].refreshed = true;
                    read.dirty = true;
                    recalc_all_force(&mut read);
                    assert_eq!(read.sheet(0).value(0, 0), Value::Number(256.));
                    assert!(xlsx::save_atomic_with_receipt(&path, &read).is_err());
                    assert!(read.dirty);
                    assert_eq!(std::fs::read(&path).unwrap(), raw);
                }
            }
        }
    }

    #[test]
    fn xls_page_text_and_page_number_must_fit_before_any_write() {
        let temp = dir("xls-page-fields");
        for mode in ["new", "patch", "added"] {
            for field in ["header", "footer", "page"] {
                // Include Excel/WPS cutovers and the old binary limits, with surrogate pairs.
                let cases = [
                    ("Z".repeat(255), 0, true),
                    ("&C".to_owned() + &"Z".repeat(251) + "😃", 32_767, true),
                    ("Z".repeat(256), 32_768, false),
                    ("Z".repeat(254) + "😃", 32_769, false),
                    ("Z".repeat(4096), 65_535, false),
                    ("Z".repeat(4094) + "😃", 65_534, false),
                    ("Z".repeat(4095) + "😃", 65_536, false),
                    ("Z".repeat(4097), 70_000, false),
                ];
                for (n, (text, value, allowed)) in cases.into_iter().enumerate() {
                    let path = temp.0.join(format!("{mode}-{field}-{n}.xls"));
                    let mut w = Workbook::new_blank();
                    w.sheet_mut(0).set(0, 0, num(41.));
                    if mode != "new" {
                        xls_write::write(&path, &w).unwrap();
                        keep_original(&path);
                        w = xlsx::load(&path).unwrap();
                        assert!(w.biff8_source.is_some());
                    }
                    let before = std::fs::read(&path).ok();
                    if mode == "added" {
                        w.sheets.push(Sheet::new("Added"));
                    }
                    let si = w.sheets.len() - 1;
                    let sh = w.sheet_mut(si);
                    match field {
                        "header" => sh.page.header = text,
                        "footer" => sh.page.footer = text,
                        _ => sh.page.first_page_number = Some(value),
                    }
                    let expected = sh.page.clone();
                    sh.layout_dirty = true;
                    sh.page_dirty = true;
                    w.dirty = true;
                    let result = xlsx::save_atomic(&path, &w);
                    if !allowed {
                        let err = format!("{:#}", result.unwrap_err());
                        let label = match field {
                            "header" => "页眉长度",
                            "footer" => "页脚长度",
                            _ => "起始页码",
                        };
                        assert!(err.contains(label), "{mode} {field} {n}: {err}");
                        assert!(w.dirty);
                        assert_eq!(std::fs::read(&path).ok(), before);
                    } else {
                        result.unwrap();
                        let read = xlsx::load(&path).unwrap();
                        let actual = &read.sheet(si).page;
                        assert_eq!(actual.header, expected.header);
                        assert_eq!(actual.footer, expected.footer);
                        assert_eq!(actual.first_page_number, expected.first_page_number);
                    }
                }
            }
        }
    }
}
