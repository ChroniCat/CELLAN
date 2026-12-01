use sheetcore::cell_shift_patch::CellShiftOverlay;
use sheetcore::formula::{self, FValue};
use sheetcore::{Value, Workbook, xlsx};

#[test]
fn len_uses_the_workbook_version_in_recalculation_snapshots_and_saved_files() {
    let dir = tempfile::tempdir().unwrap();
    let formula = "=LEN(\"A😀️\")"; // A, one supplementary character, one variation selector.
    for (version, length) in [(1, 4.0), (2, 3.0), (3, 3.0)] {
        let path = dir.path().join(format!("v{version}.xlsx"));
        let mut source = Workbook::new_blank();
        source.compatibility_version = version;
        formula::set_formula(&mut source.sheets[0], 0, 0, formula, FValue::Number(-1.0));
        xlsx::save_atomic(&path, &source).unwrap();
        let xml = String::from_utf8(sheetcore::fixups::read_part_file(&path, "xl/workbook.xml").unwrap()).unwrap();
        if version == 1 {
            assert!(!xml.contains("workbookCompatibilityVersion"));
        } else {
            assert!(xml.contains(&format!("setVersion=\"{version}\"")));
        }

        let mut book = xlsx::load(&path).unwrap();
        assert_eq!(book.compatibility_version, version);
        let snapshot = sheetcore::sync::calc_snapshot_workbook(&book);
        assert_eq!(formula::eval_formula(&snapshot, 0, formula), FValue::Number(length));
        let mut guest = book.clone();
        guest.compatibility_version = if version == 1 { 2 } else { 1 };
        assert!(CellShiftOverlay::capture(&book).apply_to(&mut guest));
        assert_eq!(guest.compatibility_version, version);

        formula::recalc_all_force(&mut book);
        assert_eq!(book.sheets[0].value(0, 0), Value::Number(length));
        let copy = dir.path().join(format!("copy-{version}.xlsx"));
        xlsx::save_atomic(&copy, &book).unwrap();
        let saved = xlsx::load(&copy).unwrap();
        assert_eq!(saved.compatibility_version, version);
        assert_eq!(saved.sheets[0].value(0, 0), Value::Number(length));
    }
}
