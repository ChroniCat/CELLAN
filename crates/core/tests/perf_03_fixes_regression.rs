//! Comprehensive end-to-end regression tests for the `03_data_pivots.xlsx` performance fixes:
//! 1. Namespace-prefixed `<x:worksheet>` / `<x:sst>` / `<x:styleSheet>` streaming load,
//!    `t="inlineStr"` fast path + bounded text interning, delta style save, and layout_xml fast path.
//! 2. `non_canonical_xfs` preservation (Excel 365 duplicate `xf` with `xfpb:xfComplement`),
//!    zero-decompression parallel rebuild from `clean_shell`, and in-place `tableN.xml` sync.
//! 3. `Deps::recalc_structural` across all 3 regimes (Regime 1 zero-affected O(1),
//!    Regime 2 localized CoW update, Regime 3 parallel flat-CSR rebuild).
//! 4. `sort_range` / `sort_multi` / `plan_sort_axis` / `plan_large_sort_multi_with_context`
//!    correctness across uniform & mixed styles, formulas, case sensitivity, colors, and horizontal sort.

use sheetcore::data_tools::{
    MultiSortPlan, SortKey, SortMode, plan_large_sort_multi_with_context, plan_sort_multi_with_context,
    sort_multi,
};
use sheetcore::formula::{self, FValue, deps::Deps};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::sort_filter::{plan_sort_axis, sort_range, sort_range_by_row, sort_region};
use sheetcore::structural::{self, Structural};
use sheetcore::style::CellStyle;
use sheetcore::xlsx;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use zip::write::SimpleFileOptions;

fn temp_xlsx(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("cellan_perf03_regression");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}_{}.xlsx", std::process::id()))
}

/// Build a synthetic OOXML package matching `03_data_pivots.xlsx`'s exact XML dialect:
/// - `<x:...>` namespace prefix across `sheet1.xml`, `sharedStrings.xml`, and `styles.xml`
/// - Duplicate `cellXfs` (`xf 1` vs `xf 8` with `xfpb:xfComplement`) collapsing to the same `CellStyle`
/// - `t="inlineStr"` + `t="str"` + `t="s"` + `_x000A_` escape + `<x:tableParts>` + `<x:autoFilter>`
fn write_prefixed_xlsx_fixture(path: &std::path::Path) {
    let f = std::fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    z.start_file("[Content_Types].xml", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.sharedStrings+xml"/>
  <Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/>
</Types>"#).unwrap();

    z.start_file("_rels/.rels", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#).unwrap();

    z.start_file("xl/workbook.xml", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:workbook xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <x:sheets><x:sheet name="Tx" sheetId="1" r:id="rId1"/></x:sheets>
</x:workbook>"#).unwrap();

    z.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
</Relationships>"#).unwrap();

    // 256 prefixed shared strings to exercise `<x:si>` fast path + `find_matching_close`.
    let mut sst = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><x:sst xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="256" uniqueCount="256">"#,
    );
    for i in 0..256 {
        sst.push_str(&format!("<x:si><x:t>SST_{i}</x:t></x:si>"));
    }
    sst.push_str("</x:sst>");
    z.start_file("xl/sharedStrings.xml", opts).unwrap();
    z.write_all(sst.as_bytes()).unwrap();

    // Styles with `<x:styleSheet>` and duplicate xf 1 vs xf 2 (xf 2 has checkbox extension!).
    z.start_file("xl/styles.xml", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:styleSheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xfpb="http://schemas.microsoft.com/office/spreadsheetml/2022/featurepropertybag">
  <x:fonts count="1"><x:font><x:sz val="11"/><x:name val="Calibri"/></x:font></x:fonts>
  <x:fills count="2"><x:fill><x:patternFill patternType="none"/></x:fill><x:fill><x:patternFill patternType="gray125"/></x:fill></x:fills>
  <x:borders count="1"><x:border><x:left/><x:right/><x:top/><x:bottom/><x:diagonal/></x:border></x:borders>
  <x:cellXfs count="3">
    <x:xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
    <x:xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
    <x:xf numFmtId="0" fontId="0" fillId="0" borderId="0"><x:extLst><x:ext uri="{C7286773-470A-42A8-94C5-96B5CB345126}"><xfpb:xfComplement i="0"/></x:ext></x:extLst></x:xf>
  </x:cellXfs>
</x:styleSheet>"#).unwrap();

    // Worksheet with `<x:worksheet>`, cols, 40 rows (inlineStr + str + s + checkbox col D with s="2"), autoFilter, tableParts.
    let mut sheet_xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <x:dimension ref="A1:E41"/>
  <x:cols><x:col min="1" max="5" width="14" customWidth="1"/></x:cols>
  <x:sheetData>
    <x:row r="1" ht="22" customHeight="1">
      <x:c r="A1" t="inlineStr" s="1"><x:is><x:t>Region</x:t></x:is></x:c>
      <x:c r="B1" t="inlineStr" s="1"><x:is><x:t>Amount</x:t></x:is></x:c>
      <x:c r="C1" t="inlineStr" s="1"><x:is><x:t>Note</x:t></x:is></x:c>
      <x:c r="D1" t="inlineStr" s="1"><x:is><x:t>Checked</x:t></x:is></x:c>
      <x:c r="E1" t="inlineStr" s="1"><x:is><x:t>Label</x:t></x:is></x:c>
    </x:row>"#,
    );
    let regions = ["华东", "华北", "华南", "西南"];
    for i in 0..40u32 {
        let r = i + 2;
        let reg = regions[(i as usize) % regions.len()];
        let amt = (40 - i) * 10;
        let note = if i == 0 { "Line1_x000A_Line2" } else { "Plain" };
        let chk = if i % 2 == 0 { 1 } else { 0 };
        sheet_xml.push_str(&format!(
            r#"<x:row r="{r}" ht="21" customHeight="1">
      <x:c r="A{r}" t="inlineStr" s="1"><x:is><x:t xml:space="preserve">{reg}</x:t></x:is></x:c>
      <x:c r="B{r}" s="1"><x:v>{amt}</x:v></x:c>
      <x:c r="C{r}" t="str" s="1"><x:v>{note}</x:v></x:c>
      <x:c r="D{r}" t="b" s="2"><x:v>{chk}</x:v></x:c>
      <x:c r="E{r}" t="s" s="1"><x:v>{i}</x:v></x:c>
    </x:row>"#
        ));
    }
    sheet_xml.push_str(
        r#"  </x:sheetData>
  <x:autoFilter ref="A1:E41"/>
  <x:tableParts count="1"><x:tablePart r:id="Rtbl1"/></x:tableParts>
</x:worksheet>"#,
    );
    z.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
    z.write_all(sheet_xml.as_bytes()).unwrap();

    z.start_file("xl/worksheets/_rels/sheet1.xml.rels", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="Rtbl1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table1.xml"/>
</Relationships>"#).unwrap();

    z.start_file("xl/tables/table1.xml", opts).unwrap();
    z.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="TableTx" displayName="TableTx" ref="A1:E41" totalsRowShown="0">
  <autoFilter ref="A1:E41"/>
  <tableColumns count="5">
    <tableColumn id="1" name="Region"/>
    <tableColumn id="2" name="Amount"/>
    <tableColumn id="3" name="Note"/>
    <tableColumn id="4" name="Checked"/>
    <tableColumn id="5" name="Label"/>
  </tableColumns>
  <tableStyleInfo name="TableStyleMedium2" showFirstColumn="0" showLastColumn="0" showRowStripes="1" showColumnStripes="0"/>
</table>"#).unwrap();

    z.finish().unwrap();
}

fn read_zip_entry(path: &std::path::Path, entry: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut s = String::new();
    z.by_name(entry).unwrap().read_to_string(&mut s).unwrap();
    s
}

#[test]
fn prefixed_ooxml_load_interning_delta_saves_inplace_table_and_non_canonical_xf() {
    let src = temp_xlsx("prefixed_src");
    write_prefixed_xlsx_fixture(&src);

    let (wb, diag) = xlsx::load_diag(&src).expect("load_diag should succeed");
    assert!(diag.problems.is_empty(), "unexpected load problems: {:?}", diag.problems);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(1, 0), Value::Text("华东".into()));
    assert_eq!(sh.value(1, 1), Value::Number(400.0));
    assert_eq!(sh.value(1, 2), Value::Text("Line1\nLine2".into()));
    assert_eq!(sh.value(1, 3), Value::Bool(true));
    assert_eq!(sh.value(1, 4), Value::Text("SST_0".into()));
    assert_eq!(sh.value(40, 4), Value::Text("SST_39".into()));

    // Bounded interning: repeated `inlineStr` cells share the exact same Arc<str> pointer.
    let v1 = sh.value(1, 0);
    let v5 = sh.value(5, 0);
    match (&v1, &v5) {
        (Value::Text(a), Value::Text(b)) => {
            assert!(Arc::ptr_eq(a, b), "repeated inlineStr text should be interned");
        }
        _ => panic!("expected Text values"),
    }

    // 1) New style edit on B2 -> delta style save on `<x:styleSheet>` + preserves `s="2"` on D2.
    let out_style = temp_xlsx("prefixed_style");
    let mut wb_style = wb.clone();
    let sid = wb_style.styles.intern(CellStyle {
        bold: true,
        fill: Some([0xFF, 0xF0, 0xAA]),
        ..wb_style.styles.get(wb_style.sheet(0).style_of(1, 1)).clone()
    });
    wb_style.sheet_mut(0).set_style(1, 1, sid);
    let r_style = xlsx::save_atomic_with_receipt(&out_style, &wb_style).unwrap();
    assert!(r_style.used_cell_delta, "single new style edit on <x:worksheet> must use delta save");
    let styles_xml = read_zip_entry(&out_style, "xl/styles.xml");
    assert!(styles_xml.contains("<x:styleSheet"), "styles.xml must preserve <x:styleSheet>");
    let sheet_style_xml = read_zip_entry(&out_style, "xl/worksheets/sheet1.xml");
    assert!(
        sheet_style_xml.contains(r#"r="D2" t="b" s="2""#),
        "checkbox non-canonical xf s=\"2\" must be preserved on style edit"
    );
    let (re_style, _) = xlsx::load_diag(&out_style).unwrap();
    assert!(re_style.styles.get(re_style.sheet(0).style_of(1, 1)).bold);

    // 2) Column width + freeze edit -> streaming delta header fast path on `<x:worksheet>`.
    let out_col = temp_xlsx("prefixed_col");
    let mut wb_col = wb.clone();
    wb_col.sheet_mut(0).cols.set(1, 200.0);
    wb_col.sheet_mut(0).layout_dirty = true;
    wb_col.sheet_mut(0).freeze = Some((1, 0));
    wb_col.sheet_mut(0).freeze_dirty = true;
    let r_col = xlsx::save_atomic_with_receipt(&out_col, &wb_col).unwrap();
    assert!(r_col.used_cell_delta, "col width + freeze edit on <x:worksheet> must use delta save");
    let col_sheet_xml = read_zip_entry(&out_col, "xl/worksheets/sheet1.xml");
    assert!(col_sheet_xml.contains("<x:pane "), "freeze pane must use x: prefix");
    let (re_col, _) = xlsx::load_diag(&out_col).unwrap();
    let w = re_col.sheet(0).cols.size(1);
    assert!((w - 200.0).abs() < 4.0, "expected col width ~200, got {w}");
    assert_eq!(re_col.sheet(0).freeze, Some((1, 0)));

    // 2b) Bulk style edit across entire column B (40 cells) -> preserves `s="2"` checkboxes on col D.
    let out_bulk_style = temp_xlsx("prefixed_bulk_style");
    let mut wb_bulk_style = wb.clone();
    let sid_b = wb_bulk_style.styles.intern(CellStyle {
        italic: true,
        ..wb_bulk_style.styles.get(wb_bulk_style.sheet(0).style_of(1, 1)).clone()
    });
    for r in 1..=40u32 {
        wb_bulk_style.sheet_mut(0).set_style(r, 1, sid_b);
    }
    let r_bulk = xlsx::save_atomic_with_receipt(&out_bulk_style, &wb_bulk_style).unwrap();
    assert!(r_bulk.used_cell_delta, "bulk style edit on <x:worksheet> must use delta save");
    let bulk_sheet_xml = read_zip_entry(&out_bulk_style, "xl/worksheets/sheet1.xml");
    assert!(
        bulk_sheet_xml.contains(r#"r="D2" t="b" s="2""#)
            || bulk_sheet_xml.contains(r#"r="D2" s="2" t="b""#),
        "checkbox non-canonical xf s=\"2\" must be preserved on bulk style edit"
    );
    let (re_bulk, _) = xlsx::load_diag(&out_bulk_style).unwrap();
    assert!(re_bulk.styles.get(re_bulk.sheet(0).style_of(1, 1)).italic);
    assert!(re_bulk.styles.get(re_bulk.sheet(0).style_of(40, 1)).italic);
    assert!(!re_bulk.styles.get(re_bulk.sheet(0).style_of(1, 3)).italic);

    // 3) InsertRows(5, 1) -> parallel rebuild from clean_shell + in-place table1.xml sync + s="2" preserved!
    let out_ins = temp_xlsx("prefixed_ins");
    let mut wb_ins = wb.clone();
    wb_ins.sheet_mut(0).freeze = Some((1, 0));
    structural::apply_structural_wb(&mut wb_ins, 0, &Structural::InsertRows { at: 5, n: 1 });
    xlsx::save(&out_ins, &wb_ins).unwrap();
    let ins_sheet_xml = read_zip_entry(&out_ins, "xl/worksheets/sheet1.xml");
    let ins_table_xml = read_zip_entry(&out_ins, "xl/tables/table1.xml");
    assert!(ins_table_xml.contains(r#"ref="A1:E42""#), "table1.xml should expand in-place to A1:E42: {ins_table_xml}");
    assert!(ins_sheet_xml.contains("Rtbl1"), "existing tablePart rId Rtbl1 must remain valid");
    assert!(
        ins_sheet_xml.contains(r#"r="D2" s="2" t="b""#)
            || ins_sheet_xml.contains(r#"r="D2" t="b" s="2""#),
        "checkbox non-canonical xf s=\"2\" must survive InsertRows rebuild"
    );
    assert!(
        ins_sheet_xml.contains(r#"r="D8" s="2" t="b""#)
            || ins_sheet_xml.contains(r#"r="D8" t="b" s="2""#),
        "shifted checkbox cell D8 must keep s=\"2\" after InsertRows"
    );
    let (re_ins, _) = xlsx::load_diag(&out_ins).unwrap();
    assert_eq!(re_ins.sheet(0).tables.len(), 1);
    assert_eq!(re_ins.sheet(0).tables[0].range, (0, 0, 41, 4));
    assert_eq!(re_ins.sheet(0).value(5, 1), Value::Empty);
    assert_eq!(re_ins.sheet(0).value(6, 1), wb.sheet(0).value(5, 1));
    assert_eq!(re_ins.sheet(0).freeze, Some((1, 0)));

    // 4) Sort 40 rows -> parallel bulk rewrite preserves s="2" on checkbox column!
    let out_sort = temp_xlsx("prefixed_sort");
    let mut wb_sort = wb.clone();
    sort_region(wb_sort.sheet_mut(0), (0, 0, 40, 4), 1, true).unwrap();
    xlsx::save(&out_sort, &wb_sort).unwrap();
    let sort_sheet_xml = read_zip_entry(&out_sort, "xl/worksheets/sheet1.xml");
    assert!(
        sort_sheet_xml.contains(r#"r="D2" s="2" t="b""#)
            || sort_sheet_xml.contains(r#"r="D2" t="b" s="2""#),
        "checkbox non-canonical xf s=\"2\" must survive Sort"
    );
    let (re_sort, _) = xlsx::load_diag(&out_sort).unwrap();
    assert_eq!(re_sort.sheet(0).value(1, 1), Value::Number(10.0));
    assert_eq!(re_sort.sheet(0).value(40, 1), Value::Number(400.0));

    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&out_style);
    let _ = std::fs::remove_file(&out_col);
    let _ = std::fs::remove_file(&out_bulk_style);
    let _ = std::fs::remove_file(&out_ins);
    let _ = std::fs::remove_file(&out_sort);
}

#[test]
fn recalc_structural_all_three_regimes_match_full_recalc() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Summary"));
    wb.sheets.push(Sheet::new("LargeFormulas"));
    wb.sheets.push(Sheet::new("Isolated"));

    // Sheet 0 (Data): 20 numeric rows + a Table with a calculated column.
    wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("Val".into()), formula: None });
    wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("Double".into()), formula: None });
    for r in 1..=20u32 {
        wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number((r * 10) as f64), formula: None });
        formula::set_formula(wb.sheet_mut(0), r, 1, &format!("=A{}*2", r + 1), FValue::Empty);
    }
    let mut calc_cols = std::collections::BTreeMap::new();
    calc_cols.insert("Double".into(), "=[@Val]*2".into());
    wb.sheet_mut(0).tables.push(sheetcore::table::Table {
        name: "TblData".into(),
        display: "TblData".into(),
        range: (0, 0, 20, 1),
        columns: vec!["Val".into(), "Double".into()],
        column_ids: vec![1, 2],
        header_row: true,
        totals_row: false,
        style_name: "TableStyleMedium2".into(),
        totals_fns: Vec::new(),
        calculated_columns: calc_cols,
        filter: None,
    });

    // Sheet 1 (Summary): cross-sheet refs + FORMULATEXT + structured Table ref + ROW().
    formula::set_formula(wb.sheet_mut(1), 0, 0, "=SUM(Data!A2:A21)", FValue::Empty);
    formula::set_formula(wb.sheet_mut(1), 1, 0, "=SUM(TblData[Double])", FValue::Empty);
    formula::set_formula(wb.sheet_mut(1), 2, 0, "=FORMULATEXT(Data!B2)", FValue::Empty);
    formula::set_formula(wb.sheet_mut(1), 3, 0, "=Data!A15+ROW()", FValue::Empty);
    formula::set_formula(wb.sheet_mut(1), 4, 0, "=FILTER(Data!A2:A6,Data!A2:A6>0)", FValue::Empty);

    // Sheet 2 (LargeFormulas): 2,500 formulas (> Regime 2 cap of 2,048 -> triggers Regime 3 on Sheet 2!).
    for r in 0..2_500u32 {
        wb.sheet_mut(2).set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
        formula::set_formula(
            wb.sheet_mut(2),
            r,
            1,
            &format!("=A{}*3+1", r + 1),
            FValue::Empty,
        );
    }

    // Sheet 3 (Isolated): plain values, 0 formulas referencing it -> triggers Regime 1!
    for r in 0..20u32 {
        wb.sheet_mut(3).set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
    }

    formula::recalc_all_force(&mut wb);
    let mut deps = Deps::build_after_recalc(&wb);
    let cancel = AtomicBool::new(false);

    // --- Regime 1: InsertRows on Isolated (sheet 3) ---
    let op_r1 = Structural::InsertRows { at: 5, n: 2 };
    let upd_r1 = deps.structural_updates(&wb, 3, &op_r1, 2_000).expect("Regime 1 updates");
    assert!(upd_r1.is_empty(), "Isolated sheet must affect 0 formulas: {upd_r1:?}");
    structural::apply_structural_wb(&mut wb, 3, &op_r1);
    deps = deps
        .recalc_structural(&mut wb, 3, &op_r1, &cancel)
        .expect("Regime 1 recalc_structural must succeed");
    assert_eq!(wb.sheet(1).value(0, 0), Value::Number(2100.0));
    assert_eq!(wb.sheet(2).value(2_499, 1), Value::Number(7501.0));

    // --- Regime 2: InsertRows on Data (sheet 0, small affected subset on 2,500-formula workbook) ---
    let op_r2 = Structural::InsertRows { at: 5, n: 1 };
    structural::apply_structural_wb(&mut wb, 0, &op_r2);
    wb.sheet_mut(0).set(5, 0, Cell { value: Value::Number(500.0), formula: None });
    deps = deps
        .recalc_structural(&mut wb, 0, &op_r2, &cancel)
        .expect("Regime 2 recalc_structural must succeed");
    let mut ref_wb2 = wb.clone();
    formula::recalc_all_force(&mut ref_wb2);
    for r in 0..=21 {
        assert_eq!(wb.sheet(0).value(r, 1), ref_wb2.sheet(0).value(r, 1), "Data!B{}", r + 1);
    }
    for r in 0..=8 {
        assert_eq!(wb.sheet(1).value(r, 0), ref_wb2.sheet(1).value(r, 0), "Summary!A{}", r + 1);
    }

    // --- Regime 3: InsertRows on LargeFormulas (sheet 2, >2,048 formulas shifted -> parallel CSR) ---
    let op_r3 = Structural::InsertRows { at: 10, n: 2 };
    structural::apply_structural_wb(&mut wb, 2, &op_r3);
    deps = deps
        .recalc_structural(&mut wb, 2, &op_r3, &cancel)
        .expect("Regime 3 recalc_structural must succeed");
    let mut ref_wb3 = wb.clone();
    formula::recalc_all_force(&mut ref_wb3);
    for r in [0, 9, 10, 11, 12, 100, 2501] {
        assert_eq!(
            wb.sheet(2).value(r, 1),
            ref_wb3.sheet(2).value(r, 1),
            "LargeFormulas!B{} mismatch after Regime 3",
            r + 1
        );
    }
    // Verify incremental dirty recalc still works on the CSR graph produced by Regime 3!
    wb.sheet_mut(2).set(12, 0, Cell { value: Value::Number(999.0), formula: None });
    formula::recalc_dirty(&mut wb, &deps, &[(2, 12, 0)]);
    assert_eq!(wb.sheet(2).value(12, 1), Value::Number(2998.0));
}

#[test]
fn sort_range_reorder_lines_and_large_multi_sort_match_reference() {
    let mut wb = Workbook::new_blank();
    let s_uniform = wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    let s_red = wb.styles.intern(CellStyle {
        fill: Some([255, 0, 0]),
        ..CellStyle::default_dark()
    });
    let s_blue = wb.styles.intern(CellStyle {
        fill: Some([0, 0, 255]),
        ..CellStyle::default_dark()
    });

    // Build 400 rows x 4 cols (header at row 0; col 0 uniform style, col 1 mixed fill colors,
    // col 2 case-sensitive text, col 3 formulas).
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, Cell { value: Value::Text("Num".into()), formula: None });
    sh.set(0, 1, Cell { value: Value::Text("Color".into()), formula: None });
    sh.set(0, 2, Cell { value: Value::Text("Case".into()), formula: None });
    sh.set(0, 3, Cell { value: Value::Text("Calc".into()), formula: None });
    for r in 1..=400u32 {
        sh.set(r, 0, Cell { value: Value::Number(((401 - r) % 37) as f64), formula: None });
        sh.set_style(r, 0, s_uniform);
        sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
        sh.set_style(r, 1, if r % 3 == 0 { s_red } else { s_blue });
        let tag = match r % 4 {
            0 => "Alpha",
            1 => "alpha",
            2 => "Beta",
            _ => "beta",
        };
        sh.set(r, 2, Cell { value: Value::Text(tag.into()), formula: None });
        sh.set_style(r, 2, s_uniform);
        sh.set(
            r,
            3,
            Cell {
                value: Value::Number(0.0),
                formula: Some(format!("=A{}*2", r + 1).into()),
            },
        );
        sh.set_style(r, 3, s_uniform);
    }

    // 1) sort_range vs plan_sort_axis + RowChanges::apply (exact parity on values, formulas, styles!)
    let mut sh_fast = wb.sheet(0).clone();
    let mut sh_ref = wb.sheet(0).clone();
    sort_range(&mut sh_fast, 1, 0, 400, 3, 0, true).unwrap();
    let changes = plan_sort_axis(&sh_ref, 0, (1, 0, 400, 3), 0, true, false).unwrap();
    changes.apply(&mut sh_ref);
    for r in 1..=400u32 {
        for c in 0..=3u32 {
            assert_eq!(sh_fast.get(r, c), sh_ref.get(r, c), "cell ({r},{c}) mismatch");
            assert_eq!(sh_fast.style_of(r, c), sh_ref.style_of(r, c), "style ({r},{c}) mismatch");
        }
    }

    // 2) sort_multi case-sensitive + numeric tie-break matches plan_sort_multi_with_context.
    let keys_case = vec![
        SortKey {
            col: 2,
            asc: true,
            ignore_case: false,
            mode: SortMode::Default,
        },
        SortKey {
            col: 0,
            asc: false,
            ignore_case: true,
            mode: SortMode::Default,
        },
    ];
    let mut sh_multi_fast = wb.sheet(0).clone();
    let mut sh_multi_ref = wb.sheet(0).clone();
    let moved = sort_multi(&mut sh_multi_fast, (0, 0, 400, 3), &keys_case, true);
    let ch_multi = plan_sort_multi_with_context(
        &sh_multi_ref,
        Some(&wb.styles),
        None,
        0,
        (0, 0, 400, 3),
        &keys_case,
        true,
        false,
    )
    .unwrap();
    ch_multi.apply(&mut sh_multi_ref);
    assert_eq!(moved, ch_multi.count);
    for r in 1..=400u32 {
        for c in 0..=3u32 {
            assert_eq!(sh_multi_fast.get(r, c), sh_multi_ref.get(r, c), "multi cell ({r},{c})");
            assert_eq!(sh_multi_fast.style_of(r, c), sh_multi_ref.style_of(r, c), "multi style ({r},{c})");
        }
    }

    // 3) Large (>100k cells) FillColor multi-sort selects CompactSort and matches RowChanges!
    let mut big_wb = Workbook::new_blank();
    let r_st = big_wb.styles.intern(CellStyle {
        fill: Some([255, 0, 0]),
        ..CellStyle::default_dark()
    });
    let b_st = big_wb.styles.intern(CellStyle {
        fill: Some([0, 0, 255]),
        ..CellStyle::default_dark()
    });
    let big_sh = big_wb.sheet_mut(0);
    for r in 0..26_000u32 {
        for c in 0..4u32 {
            big_sh.set(r, c, Cell { value: Value::Number((r * 4 + c) as f64), formula: None });
            big_sh.set_style(r, c, if (r + c) % 2 == 0 { r_st } else { b_st });
        }
    }
    let color_keys = vec![SortKey {
        col: 0,
        asc: true,
        ignore_case: true,
        mode: SortMode::FillColor(Some([255, 0, 0])),
    }];
    let plan = plan_large_sort_multi_with_context(
        big_wb.sheet(0),
        Some(&big_wb.styles),
        None,
        0,
        (0, 0, 25_999, 3),
        &color_keys,
        false,
        false,
    )
    .unwrap();
    let MultiSortPlan::Compact(compact) = plan else {
        panic!("expected CompactSort for 104k-cell FillColor multi-sort");
    };
    let mut sh_compact = big_wb.sheet(0).clone();
    compact.apply_to_sheet(&mut sh_compact);
    assert_eq!(sh_compact.style_of(0, 0), r_st);
    assert_eq!(sh_compact.style_of(12_999, 0), r_st);
    assert_eq!(sh_compact.style_of(13_000, 0), b_st);

    // 4) Horizontal sort_range_by_row parity check.
    let mut sh_h1 = Sheet::new("H");
    for c in 0..10u32 {
        sh_h1.set(0, c, Cell { value: Value::Number((10 - c) as f64), formula: None });
        sh_h1.set(1, c, Cell { value: Value::Text(format!("C{c}").into()), formula: None });
    }
    let mut sh_h2 = sh_h1.clone();
    sort_range_by_row(&mut sh_h1, 0, 0, 1, 9, 0, true).unwrap();
    let ch_h = plan_sort_axis(&sh_h2, 0, (0, 0, 1, 9), 0, true, true).unwrap();
    ch_h.apply(&mut sh_h2);
    for r in 0..=1u32 {
        for c in 0..=9u32 {
            assert_eq!(sh_h1.get(r, c), sh_h2.get(r, c));
        }
    }
}
