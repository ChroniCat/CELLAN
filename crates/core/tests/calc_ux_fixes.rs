//! Regression tests for Item #7 calc fixes:
//! - #7a: ECMA-376 standard `calcPr/@iterateCount` & `@iterateDelta` (+ legacy fallback)
//! - #7b: Hidden `definedName` (`hidden="1"`) & `solver_*` roundtrip + sheet-op alignment
//! - #7c: `CELL("filename")` & `INFO("directory")`
//! - #7d: Cross-workbook Consolidate parsing & sheet-slice consolidation

use sheetcore::consolidate::{
    ConsFn, ParsedSourceRef, SheetSource, consolidate_sheets, format_external_ref, parse_source_ref,
};
use sheetcore::formula;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::sheet_ops;
use std::io::Read;
use std::path::{Path, PathBuf};

fn fml(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn read_zip_part(path: &Path, entry: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut part = z.by_name(entry).unwrap();
    let mut s = String::new();
    part.read_to_string(&mut s).unwrap();
    s
}

fn replace_zip_part(path: &Path, entry: &str, new_content: &str) {
    let src = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(src).unwrap();
    let mut items: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let name = f.name().unwrap().into_owned();
        if name == entry {
            items.push((name, new_content.as_bytes().to_vec()));
        } else {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            items.push((name, buf));
        }
    }
    drop(z);
    // Replace the file like a real save does: a scanner may still have the old one mapped.
    let staged = path.with_extension("staged");
    let dst = std::fs::File::create(&staged).unwrap();
    let mut w = zip::ZipWriter::new(dst);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, buf) in items {
        w.start_file(name, opts).unwrap();
        std::io::Write::write_all(&mut w, &buf).unwrap();
    }
    w.finish().unwrap();
    std::fs::rename(&staged, path).unwrap();
}

#[test]
fn calc_iteration_uses_ecma376_iterate_count_and_delta_and_reads_legacy_files() {
    let dir = std::env::temp_dir().join(format!("cellan_calc_iter_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ecma_iter.xlsx");
    let _ = std::fs::remove_file(&path);

    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 250;
    wb.calc_max_change = 0.0005;
    wb.sheets[0].set(0, 0, fml("=B1+1"));
    wb.sheets[0].set(0, 1, fml("=A1/2"));
    sheetcore::xlsx::save(&path, &wb).unwrap();

    let xml = read_zip_part(&path, "xl/workbook.xml");
    assert!(xml.contains(r#"iterate="1""#), "{xml}");
    assert!(xml.contains(r#"iterateCount="250""#), "{xml}");
    assert!(xml.contains(r#"iterateDelta="0.0005""#), "{xml}");
    assert!(!xml.contains("maxIterations="), "{xml}");
    assert!(!xml.contains("maxChange="), "{xml}");

    let back = sheetcore::xlsx::load(&path).unwrap();
    assert!(back.calc_iterate);
    assert_eq!(back.calc_max_iterations, 250);
    assert!((back.calc_max_change - 0.0005).abs() < 1e-12);

    // Simulate an Excel-authored workbook where iterateCount precedes iterate
    let excel_xml = xml.replace(
        r#"iterate="1" iterateCount="250" iterateDelta="0.0005""#,
        r#"iterateCount="60" iterateDelta="0.0002" iterate="1""#,
    );
    replace_zip_part(&path, "xl/workbook.xml", &excel_xml);
    let from_excel = sheetcore::xlsx::load(&path).unwrap();
    assert!(from_excel.calc_iterate);
    assert_eq!(from_excel.calc_max_iterations, 60);
    assert!((from_excel.calc_max_change - 0.0002).abs() < 1e-12);

    // Turning iteration off must strip iterate, iterateCount, and iterateDelta cleanly
    let mut turned_off = from_excel;
    turned_off.calc_iterate = false;
    sheetcore::xlsx::save(&path, &turned_off).unwrap();
    let xml_off = read_zip_part(&path, "xl/workbook.xml");
    assert!(!xml_off.contains("iterate"), "expected all iterate* stripped: {xml_off}");

    // Simulate a legacy CELLAN file with maxIterations/maxChange and ensure backward compat + upgrade
    let legacy_xml = xml.replace(
        r#"iterate="1" iterateCount="250" iterateDelta="0.0005""#,
        r#"iterate="1" maxIterations="80" maxChange="0.002""#,
    );
    replace_zip_part(&path, "xl/workbook.xml", &legacy_xml);
    let from_legacy = sheetcore::xlsx::load(&path).unwrap();
    assert!(from_legacy.calc_iterate);
    assert_eq!(from_legacy.calc_max_iterations, 80);
    assert!((from_legacy.calc_max_change - 0.002).abs() < 1e-12);
    sheetcore::xlsx::save(&path, &from_legacy).unwrap();
    let upgraded_xml = read_zip_part(&path, "xl/workbook.xml");
    assert!(upgraded_xml.contains(r#"iterateCount="80""#), "{upgraded_xml}");
    assert!(upgraded_xml.contains(r#"iterateDelta="0.002""#), "{upgraded_xml}");
    assert!(!upgraded_xml.contains("maxIterations="), "{upgraded_xml}");
    assert!(!upgraded_xml.contains("maxChange="), "{upgraded_xml}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cell_filename_and_info_directory_match_excel_formats_and_track_renames() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "利润表".into();
    wb.sheets.push(Sheet::new("资产负债表"));
    wb.sheets[0].set(0, 0, fml(r#"=CELL("filename")"#));
    wb.sheets[0].set(0, 1, fml(r#"=CELL("filename",A1)"#));
    wb.sheets[0].set(0, 2, fml(r#"=CELL("filename",'资产负债表'!B3)"#));
    wb.sheets[0].set(
        0,
        3,
        fml(r#"=MID(CELL("filename",A1),FIND("]",CELL("filename",A1))+1,255)"#),
    );
    wb.sheets[0].set(0, 4, fml(r#"=INFO("directory")"#));

    // 1. Unsaved workbook returns empty string just like Excel
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 0), Value::Text("".into()));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Text("".into()));
    assert_eq!(wb.sheets[0].value(0, 2), Value::Text("".into()));
    assert_eq!(wb.sheets[0].value(0, 4), Value::Text("".into()));

    // 2. Standard Windows path
    wb.path = Some(PathBuf::from(r"F:\finance\2026\report.xlsx"));
    formula::recalc_all(&mut wb);
    assert_eq!(
        wb.sheets[0].value(0, 0),
        Value::Text(r"F:\finance\2026\[report.xlsx]利润表".into())
    );
    assert_eq!(
        wb.sheets[0].value(0, 1),
        Value::Text(r"F:\finance\2026\[report.xlsx]利润表".into())
    );
    assert_eq!(
        wb.sheets[0].value(0, 2),
        Value::Text(r"F:\finance\2026\[report.xlsx]资产负债表".into())
    );
    assert_eq!(wb.sheets[0].value(0, 3), Value::Text("利润表".into()));
    assert_eq!(
        wb.sheets[0].value(0, 4),
        Value::Text(r"F:\finance\2026\".into())
    );

    // 3. Drive root must not double the trailing backslash
    wb.path = Some(PathBuf::from(r"C:\summary.xlsx"));
    formula::recalc_all(&mut wb);
    assert_eq!(
        wb.sheets[0].value(0, 0),
        Value::Text(r"C:\[summary.xlsx]利润表".into())
    );
    assert_eq!(wb.sheets[0].value(0, 4), Value::Text(r"C:\".into()));

    // 4. Verbatim \\?\ prefix is stripped cleanly
    wb.path = Some(PathBuf::from(r"\\?\D:\books\model.xlsx"));
    formula::recalc_all(&mut wb);
    assert_eq!(
        wb.sheets[0].value(0, 0),
        Value::Text(r"D:\books\[model.xlsx]利润表".into())
    );

    // 5. Bare filename without directory
    wb.path = Some(PathBuf::from("standalone.xlsx"));
    formula::recalc_all(&mut wb);
    assert_eq!(
        wb.sheets[0].value(0, 0),
        Value::Text("[standalone.xlsx]利润表".into())
    );
    assert_eq!(wb.sheets[0].value(0, 4), Value::Text("".into()));

    // 6. Renaming sheet updates extracted sheet name
    wb.path = Some(PathBuf::from(r"F:\finance\report.xlsx"));
    assert!(sheet_ops::rename_sheet(&mut wb, 0, "损益表"));
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 3), Value::Text("损益表".into()));
}

#[test]
fn hidden_defined_names_and_solver_names_roundtrip_fresh_and_patched() {
    let dir = std::env::temp_dir().join(format!("cellan_hidden_dn_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hidden_names.xlsx");
    let _ = std::fs::remove_file(&path);

    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Model"));
    wb.names.push(("VisibleRate".into(), None, "0.08".into()));
    wb.names.push(("InternalFlag".into(), Some(1), "1".into()));
    wb.mark_name_hidden("InternalFlag", Some(1));
    wb.names.push(("solver_opt".into(), Some(1), "Model!$C$1".into()));
    wb.names.push(("solver_adj".into(), Some(1), "Model!$A$1:$B$1".into()));
    wb.names_dirty = true;

    // Fresh save path (xlsx_fresh)
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let xml = read_zip_part(&path, "xl/workbook.xml");
    assert!(xml.contains(r#"name="InternalFlag" localSheetId="1" hidden="1""#), "{xml}");
    assert!(xml.contains(r#"name="solver_opt" localSheetId="1" hidden="1""#), "{xml}");
    assert!(xml.contains(r#"name="VisibleRate">0.08<"#), "{xml}");

    let mut back = sheetcore::xlsx::load(&path).unwrap();
    assert!(!back.is_name_hidden("VisibleRate", None));
    assert!(back.is_name_hidden("InternalFlag", Some(1)));
    assert!(back.is_name_hidden("solver_opt", Some(1)));
    assert!(back.is_name_hidden("solver_adj", Some(1)));

    // Patched save path (write_user_names_with_tables_and_hidden)
    back.names.push(("solver_typ".into(), Some(1), "1".into()));
    back.names_dirty = true;
    sheetcore::xlsx::save(&path, &back).unwrap();
    let xml2 = read_zip_part(&path, "xl/workbook.xml");
    assert!(xml2.contains(r#"name="InternalFlag" localSheetId="1" hidden="1""#), "{xml2}");
    assert!(xml2.contains(r#"name="solver_typ" localSheetId="1" hidden="1""#), "{xml2}");

    // Moving sheet 1 -> 0 remaps hidden_names scope
    let mut moved = sheetcore::xlsx::load(&path).unwrap();
    assert!(sheet_ops::move_sheet(&mut moved, 1, 0));
    assert!(moved.is_name_hidden("InternalFlag", Some(0)));
    assert!(!moved.is_name_hidden("InternalFlag", Some(1)));

    // Deleting sheet 1 and undoing deletion must restore non-solver local hidden_names
    let mut del_wb = sheetcore::xlsx::load(&path).unwrap();
    let mut undo = sheetcore::undo::UndoStack::default();
    assert!(undo.delete_sheet(&mut del_wb, 1, (0, 0, 0)));
    assert!(!del_wb.is_name_hidden("InternalFlag", Some(1)));
    assert!(undo.undo_workbook(&mut del_wb, |_, _, _, _| true).is_some());
    assert!(
        del_wb.is_name_hidden("InternalFlag", Some(1)),
        "undoing sheet deletion must restore local hidden_names"
    );
    sheetcore::xlsx::save(&path, &del_wb).unwrap();
    let xml3 = read_zip_part(&path, "xl/workbook.xml");
    assert!(xml3.contains(r#"name="InternalFlag" localSheetId="1" hidden="1""#), "{xml3}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_parses_external_refs_and_combines_cross_workbook_sheets() {
    let p = parse_source_ref(r"'C:\data\2026\[Q1 Sales.xlsx]华东区'!A1:B10").unwrap();
    assert_eq!(
        p,
        ParsedSourceRef {
            file: Some(PathBuf::from(r"C:\data\2026\Q1 Sales.xlsx")),
            sheet: Some("华东区".into()),
            range: "A1:B10".into(),
        }
    );
    let formatted = format_external_ref(Path::new(r"C:\data\2026\Q1 Sales.xlsx"), "华东区", "A1:B10");
    assert_eq!(formatted, r"'C:\data\2026\[Q1 Sales.xlsx]华东区'!A1:B10");
    assert_eq!(parse_source_ref(&formatted).unwrap(), p);

    let rel = parse_source_ref("[Feb.xlsx]Sheet1!A1:B5").unwrap();
    assert_eq!(rel.file, Some(PathBuf::from("Feb.xlsx")));
    assert_eq!(rel.sheet.as_deref(), Some("Sheet1"));
    assert_eq!(rel.range, "A1:B5");

    // Parent directory containing brackets must still split the final [book.xlsx] segment
    let bracketed_dir =
        parse_source_ref(r"'F:\[2026财年]\Archive\[Q1.xlsx]Sheet1'!A1:B10").unwrap();
    assert_eq!(
        bracketed_dir,
        ParsedSourceRef {
            file: Some(PathBuf::from(r"F:\[2026财年]\Archive\Q1.xlsx")),
            sheet: Some("Sheet1".into()),
            range: "A1:B10".into(),
        }
    );

    let local = parse_source_ref("'一月 销量'!A1:C4").unwrap();
    assert_eq!(local.file, None);
    assert_eq!(local.sheet.as_deref(), Some("一月 销量"));
    assert_eq!(local.range, "A1:C4");

    // Cross-workbook consolidation via SheetSource slices
    let mut local_wb = Workbook::new_blank();
    let mut jan = Sheet::new("一月");
    jan.set(0, 0, txt("地区"));
    jan.set(0, 1, txt("销售额"));
    jan.set(1, 0, txt("北京"));
    jan.set(1, 1, num(100.0));
    jan.set(2, 0, txt("上海"));
    jan.set(2, 1, num(50.0));
    local_wb.sheets = vec![jan, Sheet::new("汇总")];

    let mut ext_wb = Workbook::new_blank();
    let mut feb = Sheet::new("二月外部");
    feb.set(0, 0, txt("地区"));
    feb.set(0, 1, txt("销售额"));
    feb.set(1, 0, txt("上海"));
    feb.set(1, 1, num(80.0));
    feb.set(2, 0, txt("深圳"));
    feb.set(2, 1, num(60.0));
    ext_wb.sheets = vec![feb];

    let local_jan = local_wb.sheets[0].clone();
    let sources = vec![
        SheetSource {
            label: "一月".into(),
            sheet: &local_jan,
            rect: (0, 0, 2, 1),
        },
        SheetSource {
            label: "[ext.xlsx]二月外部".into(),
            sheet: &ext_wb.sheets[0],
            rect: (0, 0, 2, 1),
        },
    ];
    let rep = consolidate_sheets(&mut local_wb, 1, (0, 0), &sources, ConsFn::Sum, true, true)
        .unwrap();
    assert_eq!(rep.rows, 3);
    assert_eq!(rep.cols, 1);
    let out = &local_wb.sheets[1];
    assert_eq!(out.value(1, 0).display(), "北京");
    assert_eq!(out.value(1, 1).display(), "100");
    assert_eq!(out.value(2, 0).display(), "上海");
    assert_eq!(out.value(2, 1).display(), "130");
    assert_eq!(out.value(3, 0).display(), "深圳");
    assert_eq!(out.value(3, 1).display(), "60");
}
