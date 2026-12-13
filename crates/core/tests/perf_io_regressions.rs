use sheetcore::crypto::{self, EncryptionSettings};
use sheetcore::formula;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::richtext::RichRun;
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::table::Table;
use sheetcore::xlinks::{ExternalBook, ExternalCache, has_untrusted_auto_links};
use std::io::Read;

fn cell_num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn cell_text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn read_zip_entry(path: &std::path::Path, name: &str) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(f).ok()?;
    let mut entry = zip.by_name(name).ok()?;
    let mut out = String::new();
    entry.read_to_string(&mut out).ok()?;
    Some(out)
}

#[test]
fn rebuild_with_non_default_metadata_part_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("meta1_src.xlsx");
    let dst = dir.path().join("meta1_rebuilt.xlsx");

    // 1) Create a baseline workbook and save it.
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell_num(10.0));
    wb.sheet_mut(0).set(0, 1, cell_formula("=A1*2"));
    formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&src, &wb).unwrap();

    // 2) Attach a non-default sheetMetadata part (`xl/metadata1.xml`, matching Excel's
    //    `01_formula_engine.xlsx` layout where `xl/metadata.xml` is absent).
    let meta_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#,
        r#"xmlns:xda="http://schemas.microsoft.com/office/spreadsheetml/2017/dynamicarray">"#,
        r#"<metadataTypes count="1"><metadataType name="XLDAPR" minSupportedVersion="120000" "#,
        r#"copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" "#,
        r#"clearFormats="1" clearComments="1" assign="1" coerce="1" cellMeta="1"/></metadataTypes>"#,
        r#"<futureMetadata name="XLDAPR" count="1"><bk><extLst><ext uri="{BDBB8CDC-FA1E-496E-A857-3C3F30C029C3}">"#,
        r#"<xda:dynamicArrayProperties fDynamic="1" fCollapsed="0"/></ext></extLst></bk></futureMetadata>"#,
        r#"<cellMetadata count="1"><bk><rc t="1" v="0"/></bk></cellMetadata>"#,
        r#"</metadata>"#
    );
    let mut wb_rels = read_zip_entry(&src, "xl/_rels/workbook.xml.rels").unwrap();
    wb_rels = wb_rels.replace(
        "</Relationships>",
        r#"<Relationship Id="rIdMeta1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata" Target="metadata1.xml"/></Relationships>"#,
    );
    let mut ct = read_zip_entry(&src, "[Content_Types].xml").unwrap();
    ct = ct.replace(
        "</Types>",
        r#"<Override PartName="/xl/metadata1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml"/></Types>"#,
    );
    let mut sh1 = read_zip_entry(&src, "xl/worksheets/sheet1.xml").unwrap();
    sh1 = sh1.replacen(r#"<c r="B1""#, r#"<c r="B1" cm="1""#, 1);
    sheetcore::patch::append_entries(
        &src,
        &[
            ("xl/worksheets/sheet1.xml".into(), sh1.into_bytes()),
            ("xl/metadata1.xml".into(), meta_xml.as_bytes().to_vec()),
            ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
            ("[Content_Types].xml".into(), ct.into_bytes()),
        ],
    )
    .unwrap();

    // 3) Load, force `rebuild_from_base` (changing date_system makes reusable_package=false while
    //    `restore_base` is still present), mutate a cell, and save.
    let mut loaded = sheetcore::xlsx::load(&src).unwrap();
    loaded.date_system = sheetcore::model::DateSystem::D1904;
    loaded.sheet_mut(0).set(0, 0, cell_num(10.0));
    loaded.sheet_mut(0).set(1, 0, cell_text("RichText"));
    let mut r1 = RichRun::plain("Rich");
    r1.bold = true;
    let mut r2 = RichRun::plain("Text");
    r2.italic = true;
    loaded.sheet_mut(0).rich.insert((1, 0), vec![r1, r2]);
    loaded.sheet_mut(0).rich_dirty = true;
    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&dst, &loaded).unwrap();
    assert!(!receipt.used_cell_delta, "date_system change must exercise rebuild_from_base");

    // 4) Output must retain xl/metadata1.xml and reload cleanly.
    assert!(
        read_zip_entry(&dst, "xl/metadata1.xml").is_some(),
        "xl/metadata1.xml must be preserved across rebuild"
    );
    let reopened = sheetcore::xlsx::load(&dst).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(20.0));
    assert_eq!(reopened.sheet(0).value(1, 0), Value::Text("RichText".into()));
}

#[test]
fn biff8_defined_names_roundtrip_and_evaluate() {
    let dir = tempfile::tempdir().unwrap();
    let xls_path = dir.path().join("names_biff8.xls");

    let mut wb = Workbook::new_blank();
    wb.names.push(("TaxRate".into(), None, "0.13".into()));
    wb.names.push(("LocalBase".into(), Some(0), "Sheet1!$A$1".into()));
    wb.names_dirty = true;
    wb.sheet_mut(0).set(0, 0, cell_num(100.0));
    wb.sheet_mut(0).set(0, 1, cell_formula("=A1*TaxRate"));
    wb.sheet_mut(0).set(0, 2, cell_formula("=LocalBase+50"));
    formula::recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 1), Value::Number(13.0));
    assert_eq!(wb.sheet(0).value(0, 2), Value::Number(150.0));

    sheetcore::xlsx::save_atomic(&xls_path, &wb).unwrap();

    // Load via native BIFF8 path and verify wb.names are populated and recalculate cleanly.
    let (mut reopened, _diag) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(
        reopened
            .names
            .iter()
            .any(|(n, scope, _)| n.eq_ignore_ascii_case("TaxRate") && scope.is_none()),
        "workbook-scoped BIFF8 NAME_REC missing: {:?}",
        reopened.names
    );
    assert!(
        reopened
            .names
            .iter()
            .any(|(n, scope, _)| n.eq_ignore_ascii_case("LocalBase") && *scope == Some(0)),
        "sheet-scoped BIFF8 NAME_REC missing: {:?}",
        reopened.names
    );
    assert!(
        reopened
            .names
            .iter()
            .all(|(n, _, _)| !n.starts_with("_xlnm.") && !n.starts_with("_xlfn.")),
        "builtin/xlfn names must not leak into wb.names: {:?}",
        reopened.names
    );

    // Mutate A1 and recalculate using the loaded BIFF8 defined names.
    reopened.sheet_mut(0).set(0, 0, cell_num(200.0));
    formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(26.0));
    assert_eq!(reopened.sheet(0).value(0, 2), Value::Number(250.0));
}

#[test]
fn xlinks_has_untrusted_auto_links_fast_path_and_detection() {
    let dir = tempfile::tempdir().unwrap();
    let local_ref = dir.path().join("child.xlsx");
    std::fs::write(&local_ref, b"placeholder").unwrap();

    // 1) No links -> false
    let mut wb = Workbook::new_blank();
    wb.path = Some(dir.path().join("book.xlsx"));
    assert!(!has_untrusted_auto_links(&wb));

    // 2) Only safe local link inside workspace dir -> false (fast-path skips formula scan)
    wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "child.xlsx".into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: Vec::new(),
        cache: ExternalCache::new(),
        refreshed: false,
    });
    wb.sheet_mut(0).set(0, 0, cell_formula("=[1]Sheet1!A1"));
    assert!(!has_untrusted_auto_links(&wb));

    // 3) Unreferenced UNC link -> false
    wb.links.push(ExternalBook {
        index: 2,
        part: "xl/externalLinks/externalLink2.xml".into(),
        target: r"\\fileserver\finance\secret.xlsx".into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: Vec::new(),
        cache: ExternalCache::new(),
        refreshed: false,
    });
    assert!(!has_untrusted_auto_links(&wb));

    // 4) Referenced UNC link -> true
    wb.sheet_mut(0).set(0, 1, cell_formula("=[2]Sheet1!B2"));
    assert!(has_untrusted_auto_links(&wb));
}

#[test]
fn stream_delta_prefixed_worksheet_merges_and_filter_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("prefixed_src.xlsx");
    let dst = dir.path().join("prefixed_dst.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell_text("Dept"));
    wb.sheet_mut(0).set(0, 1, cell_text("Amt"));
    wb.sheet_mut(0).set(1, 0, cell_text("Eng"));
    wb.sheet_mut(0).set(1, 1, cell_num(100.0));
    wb.sheet_mut(0).set(2, 0, cell_text("Ops"));
    wb.sheet_mut(0).set(2, 1, cell_num(200.0));
    sheetcore::xlsx::save_atomic(&src, &wb).unwrap();

    // Rewrite xl/worksheets/sheet1.xml to use `<x:worksheet>` prefix + foreign `<x:extLst>`.
    let prefixed_sheet = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<x:dimension ref="A1:B3"/>"#,
        r#"<x:sheetViews><x:sheetView tabSelected="1" workbookViewId="0"/></x:sheetViews>"#,
        r#"<x:sheetData>"#,
        r#"<x:row r="1"><x:c r="A1" t="inlineStr"><x:is><x:t>Dept</x:t></x:is></x:c><x:c r="B1" t="inlineStr"><x:is><x:t>Amt</x:t></x:is></x:c></x:row>"#,
        r#"<x:row r="2"><x:c r="A2" t="inlineStr"><x:is><x:t>Eng</x:t></x:is></x:c><x:c r="B2"><x:v>100</x:v></x:c></x:row>"#,
        r#"<x:row r="3"><x:c r="A3" t="inlineStr"><x:is><x:t>Ops</x:t></x:is></x:c><x:c r="B3"><x:v>200</x:v></x:c></x:row>"#,
        r#"</x:sheetData>"#,
        r#"<x:mergeCells count="1"><x:mergeCell ref="D1:E1"/></x:mergeCells>"#,
        r#"<x:extLst><x:ext uri="{11111111-2222-3333-4444-555555555555}"><keepMe/></x:ext></x:extLst>"#,
        r#"</x:worksheet>"#
    );
    sheetcore::patch::append_entry(&src, "xl/worksheets/sheet1.xml", prefixed_sheet.as_bytes())
        .unwrap();

    // Load, modify merges + autoFilter + cell value, and save via streaming delta.
    let mut loaded = sheetcore::xlsx::load(&src).unwrap();
    assert_eq!(loaded.sheet(0).merges.as_slice(), &[(0, 3, 0, 4)]);
    loaded.sheet_mut(0).set(1, 1, cell_num(150.0));
    *loaded.sheet_mut(0).merges = vec![(0, 3, 0, 5), (4, 0, 5, 1)];
    loaded.sheet_mut(0).merges_dirty = true;
    let mut filter = Filter::new(0, 0, 2, 1);
    filter
        .allows
        .insert(0, std::collections::HashSet::from(["Eng".to_string()]));
    loaded.sheet_mut(0).filter = Some(filter);
    loaded.sheet_mut(0).filter_dirty = true;

    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&dst, &loaded).unwrap();
    assert!(
        receipt.used_cell_delta,
        "prefixed <x:worksheet> with merges_dirty + filter_dirty must stay on streaming delta"
    );

    let out_xml = read_zip_entry(&dst, "xl/worksheets/sheet1.xml").unwrap();
    assert!(out_xml.contains("<x:worksheet"), "must preserve x: prefix: {out_xml}");
    assert!(out_xml.contains("<x:mergeCells count=\"2\">"), "must write prefixed mergeCells: {out_xml}");
    assert!(out_xml.contains("<keepMe/>"), "must preserve foreign extLst sibling: {out_xml}");

    let reopened = sheetcore::xlsx::load(&dst).unwrap();
    assert_eq!(reopened.sheet(0).value(1, 1), Value::Number(150.0));
    assert_eq!(reopened.sheet(0).merges.as_slice(), &[(0, 3, 0, 5), (4, 0, 5, 1)]);
    assert!(reopened.sheet(0).filter.is_some());
    assert_eq!(reopened.sheet(0).filter.as_ref().unwrap().range, (0, 0, 2, 1));
}

#[test]
fn fresh_save_with_layout_rows_and_batched_tables_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("fresh_layout_tables.xlsx");

    let mut wb = Workbook::new_blank();
    let bold_id = wb.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    let num_id = wb.styles.intern(CellStyle {
        italic: true,
        ..Default::default()
    });

    for si in 0..3 {
        if si > 0 {
            wb.sheets.push(Sheet::new(&format!("Tab{}", si + 1)));
        }
        let sh = wb.sheet_mut(si);
        sh.set(0, 0, cell_text("Key"));
        sh.set(0, 1, cell_text("Val"));
        sh.set_style(0, 0, bold_id);
        sh.set_style(0, 1, bold_id);
        for r in 1..=300u32 {
            sh.set(r, 0, cell_text(&format!("Item_{}", r % 25)));
            sh.set(r, 1, cell_num((r * 10 + si as u32) as f64));
            sh.set_style(r, 1, num_id);
        }
        sh.cols.set(0, 140.0);
        sh.rows.set(0, 28.0);
        sh.rows.set(5, 36.0);
        sh.hidden_rows_user.insert(10);
        sh.hidden_rows_user.insert(11);
        sh.layout_dirty = true;
        sh.tables.push(Table {
            name: format!("Tbl{}", si + 1),
            display: format!("Tbl{}", si + 1),
            range: (0, 0, 300, 1),
            columns: vec!["Key".into(), "Val".into()],
            ..Default::default()
        });
    }

    sheetcore::xlsx::save_atomic(&dst, &wb).unwrap();
    let reopened = sheetcore::xlsx::load(&dst).unwrap();
    assert_eq!(reopened.sheets.len(), 3);
    for si in 0..3 {
        let sh = reopened.sheet(si);
        assert_eq!(sh.tables.len(), 1, "sheet {si} table missing");
        assert_eq!(sh.tables[0].name, format!("Tbl{}", si + 1));
        assert_eq!(sh.value(150, 1), Value::Number((150 * 10 + si as u32) as f64));
        assert!(sh.hidden_rows_user.contains(&10) && sh.hidden_rows_user.contains(&11));
        assert!((sh.rows.size(0) - 28.0).abs() < 1.5);
        assert!((sh.rows.size(5) - 36.0).abs() < 1.5);
        assert!((sh.cols.size(0) - 140.0).abs() < 5.0);
    }
}

#[test]
fn crypto_needs_password_buffered_plain_and_encrypted_xls() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.xls");
    let encrypted = dir.path().join("encrypted.xls");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell_num(42.0));
    sheetcore::xlsx::save_atomic(&plain, &wb).unwrap();
    assert!(!crypto::needs_password(&plain));

    let raw = std::fs::read(&plain).unwrap();
    crypto::encrypt(
        &encrypted,
        &raw,
        &EncryptionSettings {
            password: "secret123".into(),
            spin: 5,
        },
    )
    .unwrap();
    assert!(crypto::needs_password(&encrypted));
}

#[test]
fn large_style_table_delta_save_append_and_inplace_mutation_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("styles_600.xlsx");

    let mut wb = Workbook::new_blank();
    let mut style_ids = Vec::with_capacity(600);
    for i in 0..600u32 {
        let mut s = CellStyle::default();
        s.fill = Some([(i & 0xFF) as u8, ((i >> 8) & 0xFF) as u8, ((i * 29) & 0xFF) as u8]);
        s.bold = i % 2 == 0;
        s.italic = i % 3 == 0;
        s.format = format!("#,##0.{:0>width$}", 0, width = (i % 4 + 1) as usize);
        style_ids.push(wb.styles.intern(s));
    }
    {
        let sh = wb.sheet_mut(0);
        for (idx, &sid) in style_ids.iter().enumerate() {
            sh.set(idx as u32, 0, cell_num(idx as f64));
            sh.set_style(idx as u32, 0, sid);
        }
    }
    sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();

    // 1) Append-only style edit must stay on delta save and preserve all styles.
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    let orig_a2_sid = loaded.sheet(0).style_of(1, 0);
    let orig_a2_fill = loaded.styles.get(orig_a2_sid).fill;
    let mut appended = loaded.styles.get(0).clone();
    appended.bold = true;
    appended.color = [200, 10, 10];
    let new_sid = loaded.styles.intern(appended);
    loaded.sheet_mut(0).set_style(0, 0, new_sid);
    let r1 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    assert!(r1.used_cell_delta, "append-only style edit must use delta save");

    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.styles.get(reopened.sheet(0).style_of(0, 0)).color, [200, 10, 10]);
    assert!(reopened.styles.get(reopened.sheet(0).style_of(0, 0)).bold);
    assert_eq!(reopened.styles.get(reopened.sheet(0).style_of(1, 0)).fill, orig_a2_fill);

    // 2) In-place mutation of an existing style (`set_quote`) must NOT be masked by prefix fast-path:
    //    assigning that mutated style ID to another cell must decline stale XF reuse and preserve quotePrefix.
    let mut loaded2 = reopened;
    let target_sid = loaded2.sheet(0).style_of(2, 0);
    loaded2.styles.set_quote(target_sid, true);
    loaded2.sheet_mut(0).set_style(4, 0, target_sid);
    let r2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded2).unwrap();
    assert!(!r2.used_cell_delta, "mutated existing style ID must decline stale raw XF reuse");

    let reopened2 = sheetcore::xlsx::load(&path).unwrap();
    assert!(
        reopened2.styles.quote_of(reopened2.sheet(0).style_of(4, 0)),
        "in-place set_quote mutation must roundtrip faithfully"
    );
    assert!(
        reopened2.styles.quote_of(reopened2.sheet(0).style_of(2, 0)),
        "original cell sharing mutated style ID must also roundtrip quotePrefix"
    );
}
