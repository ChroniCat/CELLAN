use crate::model::{Cell, Value, Workbook};
use crate::room_tx::AxisStructuralPatch;
use crate::structural::Structural;

fn cell(value: Value, formula: Option<&str>) -> Cell {
    Cell { value, formula: formula.map(Into::into) }
}

/// T covers A1:B5, and only the first data row of the second column holds `b2`.
fn table_book(b2: Cell) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (r, dept) in ["Dept", "North", "North", "South", "West"].into_iter().enumerate() {
        sh.set(r as u32, 0, cell(Value::text(dept), None));
    }
    sh.set(0, 1, cell(Value::text("Amt"), None));
    sh.set(1, 1, b2);
    sh.tables.push(crate::table::Table {
        name: "T".into(),
        display: "T".into(),
        range: (0, 0, 4, 1),
        columns: vec!["Dept".into(), "Amt".into()],
        column_ids: vec![1, 2],
        header_row: true,
        ..Default::default()
    });
    wb
}

fn b(wb: &Workbook) -> Vec<(Option<String>, Value)> {
    let sh = wb.sheet(0);
    (1..6).map(|r| (sh.formula_of(r, 1).map(str::to_owned), sh.value(r, 1))).collect()
}

#[test]
fn m5p1_661_a_redone_insert_must_fill_what_its_record_says() {
    let mut wb = table_book(cell(Value::Empty, Some("=LEN(A2)+1")));
    for with_borders in [false, true] {
        let insert = Structural::InsertRows { at: 2, n: 1 };
        let patch = if with_borders {
            AxisStructuralPatch::prepare_with_inserted_borders(&wb, 0, insert).unwrap()
        } else {
            AxisStructuralPatch::prepare(&wb, 0, insert).unwrap()
        };
        assert!(patch.apply(&mut wb, true));
        assert_eq!(wb.sheet(0).formula_of(2, 1), Some("=LEN(A3)+1"));
        assert!(patch.apply(&mut wb, false));
        assert_eq!(patch.check_redo(&wb), Ok(()));

        wb.sheet_mut(0).set(1, 1, cell(Value::Empty, Some("=LEN(A2)+2")));
        let reason = patch.check_redo(&wb).unwrap_err();
        assert!(reason.contains("公式") && reason.contains("重做"), "{reason}");
        wb.sheet_mut(0).set(1, 1, cell(Value::Number(7.0), None));
        assert!(patch.check_redo(&wb).is_err(), "模板不再是公式");
        wb.sheet_mut(0).set(1, 1, cell(Value::Empty, Some("=LEN(A2)+1")));
        assert_eq!(patch.check_redo(&wb), Ok(()));
    }
}

#[test]
fn m5p1_661_undoing_a_row_deletion_restores_only_what_was_deleted() {
    // B3 was blank when its row went. Another member has since typed a formula above it.
    let mut wb = table_book(cell(Value::Number(20.0), None));
    let patch = AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteRows { at: 2, n: 1 }).unwrap();
    assert!(patch.apply(&mut wb, true));
    wb.sheet_mut(0).set(1, 1, cell(Value::Empty, Some("=LEN(A2)+1")));
    assert!(patch.apply(&mut wb, false));
    assert_eq!(wb.sheet(0).value(2, 0), Value::text("North"));
    let mut expected = vec![(None, Value::Empty); 5];
    expected[0].0 = Some("=LEN(A2)+1".into());
    assert_eq!(b(&wb), expected, "恢复的行不得多出一个公式，记录里没有它");
}

#[test]
fn m5p1_661_this_row_is_stored_in_both_formula_parts_and_reopens_in_short_form() {
    use std::io::Read;
    let mut wb = table_book(cell(Value::Empty, Some("=LEN(A2)+2")));
    wb.sheet_mut(0).tables[0].calculated_columns.insert("Amt".into(), "LEN([@Dept])+1".into());
    let insert = Structural::InsertRows { at: 2, n: 1 };
    let patch = AxisStructuralPatch::prepare(&wb, 0, insert).unwrap();
    assert!(patch.apply(&mut wb, true));
    crate::formula::recalc_all_force(&mut wb);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("table.xlsx");
    crate::xlsx::save_atomic(&path, &wb).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    for name in ["xl/worksheets/sheet1.xml", "xl/tables/table1.xml"] {
        let mut xml = String::new();
        zip.by_name(name).unwrap().read_to_string(&mut xml).unwrap();
        assert!(xml.contains("LEN([[#This Row],[Dept]])+1"), "{name}: {xml}");
        assert!(!xml.contains("[@Dept]"));
    }
    let mut reopened = crate::xlsx::load(&path).unwrap();
    crate::formula::recalc_all_force(&mut reopened);
    let sh = reopened.sheet(0);
    assert_eq!(sh.tables[0].calculated_columns["Amt"], "LEN([@Dept])+1");
    assert_eq!(sh.formula_of(2, 1), Some("=LEN([@Dept])+1"));
    assert_eq!(sh.value(1, 1), Value::Number(7.0));
    assert_eq!(sh.value(2, 1), Value::Number(1.0));
}

#[test]
fn m5p1_661_only_structured_current_row_tokens_change_on_disk() {
    for (short, stored) in [
        ("T[@Amt]", "T[[#This Row],[Amt]]"),
        ("[@[Unit Price]]", "[[#This Row],[Unit Price]]"),
        ("SUM([@[税额]:[净额]])", "SUM([[#This Row],[税额]:[净额]])"),
        ("[@[Price '[USD']]]", "[[#This Row],[Price '[USD']]]"),
        ("SUM(T[@])", "SUM(T[#This Row])"),
        ("'[@Dept]'!A1&\"[@Dept]\"&[@Dept]", "'[@Dept]'!A1&\"[@Dept]\"&[[#This Row],[Dept]]"),
        ("T['@Code]&[1]Data!A1", "T['@Code]&[1]Data!A1"),
    ] {
        assert_eq!(crate::add_fn_prefixes(short), stored, "{short}");
        assert_eq!(crate::add_fn_prefixes(stored), stored, "{stored}");
        assert_eq!(crate::formula_from_ooxml(stored), short, "{stored}");
    }
}

#[test]
fn m5p1_661_named_column_keeps_the_excel_formula_when_the_short_form_is_stale() {
    let mut wb = table_book(cell(Value::Empty, Some("=LEN(A2)+2")));
    let t = &mut wb.sheet_mut(0).tables[0];
    t.name = "T1".into();
    t.display = "T1".into();
    t.calculated_columns.insert("Amt".into(), "LEN(T1[@Dept])+1".into());
    let names = crate::formula_names_for_tables(std::iter::once(&*t));
    let xml = crate::table::table_xml_with_tables(t, 1, &names);
    let read = |s: &str| crate::table::parse_table_xml(s).unwrap().calculated_columns["Amt"].clone();
    let stored = "LEN(T1_[[#This Row],[Dept]])+1";
    assert!(xml.contains(&format!("<mc:Fallback><calculatedColumnFormula>{stored}</calculatedColumnFormula>")));
    assert!(xml.contains("LEN(T1_[@Dept])+1"));
    assert_eq!(read(&xml), "LEN(T1_[@Dept])+1");
    let edited = xml.replace(stored, "LEN(T1_[[#This Row],[Dept]])+5");
    assert_eq!(read(&edited), "LEN(T1_[@Dept])+5");
    assert_eq!(read(&edited.replace("urn:cellan:structured-row", "urn:other")), "LEN(T1_[@Dept])+5");
}
