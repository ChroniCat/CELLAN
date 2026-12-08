//! Integration tests for:
//! - #1 `.xls` BIFF8 PageSetup native read/write roundtrip, `fNoPls` handling,
//!   `HEADERFOOTER (0x089C)` preflight gating, and `lossy_features` warnings.
//! - #8 DrawingML theme color resolution (`schemeClr`, `<xdr:style>`, `tint`/`shade`/`lumMod`),
//!   empty-shape `edit_block` preservation, foreign drawing anchor shifts (`grpSp`, `cxnSp`,
//!   SmartArt `graphicFrame`, `oneCellAnchor`, `editAs="oneCell"`/`"absolute"`), idempotent
//!   repeated saves + structural Undo, and read-only `DisplayShape` projection.

use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::page::PageSetup;
use sheetcore::structural::{apply_structural_wb, Structural};
use sheetcore::textbox::{AnchorEditAs, ShapeKind};
use sheetcore::{textbox, xls_layout, xls_read, xls_write, xlsx};
use std::io::Read;
use std::path::{Path, PathBuf};

fn read_zip_text(path: &Path, part: &str) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut f = zip.by_name(part).ok()?;
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    Some(s)
}

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel)
}

fn biff_rec(typ: u16, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + body.len());
    v.extend_from_slice(&typ.to_le_bytes());
    v.extend_from_slice(&(body.len() as u16).to_le_bytes());
    v.extend_from_slice(body);
    v
}

/// Build a minimal valid single-sheet BIFF8 Workbook stream with extra worksheet records.
fn build_minimal_biff8_stream(extra_sheet_records: &[u8]) -> Vec<u8> {
    let mut globals = Vec::new();
    // BOF workbook globals (version=0x0600, dt=0x0005)
    let mut bof_wb = [0u8; 16];
    bof_wb[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_wb[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
    globals.extend_from_slice(&biff_rec(0x0809, &bof_wb));

    // BOUNDSHEET placeholder (name = "Sheet1")
    let mut bs = Vec::new();
    bs.extend_from_slice(&0u32.to_le_bytes());
    bs.extend_from_slice(&0u16.to_le_bytes());
    bs.push(6);
    bs.push(0);
    bs.extend_from_slice(b"Sheet1");
    let patch_pos = globals.len() + 4;
    globals.extend_from_slice(&biff_rec(0x0085, &bs));
    globals.extend_from_slice(&biff_rec(0x000A, &[]));

    let sheet_offset = globals.len() as u32;
    globals[patch_pos..patch_pos + 4].copy_from_slice(&sheet_offset.to_le_bytes());

    let mut sheet = Vec::new();
    let mut bof_ws = [0u8; 16];
    bof_ws[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    bof_ws[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
    sheet.extend_from_slice(&biff_rec(0x0809, &bof_ws));
    sheet.extend_from_slice(extra_sheet_records);
    sheet.extend_from_slice(&biff_rec(0x000A, &[]));

    let mut stream = globals;
    stream.extend_from_slice(&sheet);
    stream
}

// ============================================================================
// #1: .xls BIFF8 PageSetup read/write/preflight/lossy warnings
// ============================================================================

#[test]
fn xls_page_setup_full_roundtrip_fast_and_layout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pagesetup_full.xls");

    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.name = "报表".into();
        sh.set(0, 0, Cell { value: Value::Text("资产负债表".into()), formula: None });
        sh.page = PageSetup {
            landscape: true,
            paper: 8, // A3
            scale: 75,
            fit_to_page: true,
            fit_width: 2,
            fit_height: 0,
            margins: [0.5, 0.4, 0.8, 0.9, 0.25, 0.35],
            gridlines: true,
            headings: true,
            center_h: true,
            center_v: true,
            header: "&L财务部&C资产负债表&R第 &P 页".into(),
            footer: "&C机密文档 &D".into(),
            row_breaks: vec![5, 20],
            col_breaks: vec![2, 6],
            page_order_over_then_down: true,
            first_page_number: Some(3),
            black_and_white: true,
            draft: true,
            print_comments: 1, // atEnd
            print_errors: 2,   // dash
            ..Default::default()
        };
    }
    {
        let mut sh2 = Sheet::new("明细");
        sh2.set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        sh2.page = PageSetup {
            landscape: false,
            paper: 1, // Letter
            scale: 125,
            fit_to_page: false,
            fit_width: 1,
            fit_height: 1,
            margins: [0.75, 0.75, 1.0, 1.0, 0.3, 0.3],
            gridlines: false,
            headings: false,
            center_h: false,
            center_v: true,
            header: "&CDetails Header".into(),
            footer: String::new(),
            row_breaks: vec![10],
            col_breaks: vec![],
            page_order_over_then_down: false,
            first_page_number: None,
            black_and_white: false,
            draft: false,
            print_comments: 2, // asDisplayed
            print_errors: 3,   // #N/A
            ..Default::default()
        };
        wb.sheets.push(sh2);
    }

    // Supported native PageSetup must NOT trigger spurious lossy warnings.
    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "natively serialized PageSetup should not warn: {:?}",
        xls_write::compatibility_warnings(&wb)
    );

    xls_write::write(&path, &wb).unwrap();

    // 1. Primary native BIFF8 fast loader (`xlsx::load` -> `xls_read::load_biff_fast_stream`)
    let loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheets.len(), 2);
    assert_eq!(loaded.sheets[0].page, wb.sheets[0].page);
    assert_eq!(loaded.sheets[1].page, wb.sheets[1].page);

    // 2. Standalone metadata parser (`xls_layout::read`) used by fallback/meta path
    let meta = xls_layout::read(&path).unwrap();
    assert_eq!(meta.sheets.len(), 2);
    assert_eq!(meta.sheets[0].page, wb.sheets[0].page);
    assert_eq!(meta.sheets[1].page, wb.sheets[1].page);
}

#[test]
fn xls_setup_fnopls_bit_preserves_default_portrait_paper_and_scale() {
    // Reproduce real Excel default SETUP record: paper=0, scale=285, grbit=0x0004 (fNoPls=1, fLandscape=0).
    let mut setup = [0u8; 34];
    setup[0..2].copy_from_slice(&0u16.to_le_bytes()); // iPaperSize = 0
    setup[2..4].copy_from_slice(&285u16.to_le_bytes()); // uninitialized iScale
    setup[6..8].copy_from_slice(&1u16.to_le_bytes()); // fitW = 1
    setup[8..10].copy_from_slice(&1u16.to_le_bytes()); // fitH = 1
    setup[10..12].copy_from_slice(&0x0004u16.to_le_bytes()); // fNoPls = 1, fLandscape = 0
    setup[16..24].copy_from_slice(&0.3f64.to_le_bytes());
    setup[24..32].copy_from_slice(&0.3f64.to_le_bytes());
    let stream = build_minimal_biff8_stream(&biff_rec(0x00A1, &setup));

    let layout = xls_layout::parse(&stream);
    let lp = &layout.sheets[0].page;
    assert!(!lp.landscape, "fNoPls=1 must not flip default portrait to landscape");
    assert_eq!(lp.paper, 9, "fNoPls=1 must keep default A4 paper");
    assert_eq!(lp.scale, 100, "fNoPls=1 must ignore uninitialized scale=285");

    let wb = xls_read::load_from_stream(Path::new("fnopls.xls"), &stream).unwrap();
    let rp = &wb.sheets[0].page;
    assert!(!rp.landscape);
    assert_eq!(rp.paper, 9);
    assert_eq!(rp.scale, 100);

    // Also verify real Excel fixture stays portrait / A4 / 100%.
    let real_wb = xlsx::load(&fixture("real_excel.xls")).unwrap();
    assert!(!real_wb.sheets[0].page.landscape);
    assert_eq!(real_wb.sheets[0].page.paper, 9);
    assert_eq!(real_wb.sheets[0].page.scale, 100);
}

#[test]
fn xls_header_footer_089c_preflight_distinguishes_default_from_diff_first_odd_even() {
    // Case A: Default Excel 2007+ 38-byte HEADERFOOTER (grbit=0x333C, all four cch=0).
    let mut default_hf = [0u8; 38];
    default_hf[0..2].copy_from_slice(&0x089Cu16.to_le_bytes());
    default_hf[28..30].copy_from_slice(&0x333Cu16.to_le_bytes());
    let stream_clean = build_minimal_biff8_stream(&biff_rec(0x089C, &default_hf));
    let pf_clean = xls_read::preflight_biff_stream(&stream_clean);
    assert!(
        pf_clean.missing_features.is_empty(),
        "default 0x089C must stay clean native XLS: {:?}",
        pf_clean.missing_features
    );

    // Case B: HEADERFOOTER with fHFDiffFirst = 1 (bit 1 set).
    let mut diff_first_hf = default_hf;
    diff_first_hf[28..30].copy_from_slice(&0x000Eu16.to_le_bytes()); // fHFDiffFirst | scale | align
    let stream_diff = build_minimal_biff8_stream(&biff_rec(0x089C, &diff_first_hf));
    let pf_diff = xls_read::preflight_biff_stream(&stream_diff);
    assert!(
        pf_diff.missing_features.iter().any(|m| m.contains("首页或奇偶页")),
        "diff-first 0x089C must report unmodeled header/footer: {:?}",
        pf_diff.missing_features
    );

    // Case C: HEADERFOOTER with non-zero cchHeaderEven even if grbit flags cleared.
    let mut non_empty_hf = default_hf;
    non_empty_hf[30..32].copy_from_slice(&5u16.to_le_bytes());
    let stream_non_empty = build_minimal_biff8_stream(&biff_rec(0x089C, &non_empty_hf));
    let pf_non_empty = xls_read::preflight_biff_stream(&stream_non_empty);
    assert!(
        pf_non_empty.missing_features.iter().any(|m| m.contains("首页或奇偶页")),
        "non-empty even header 0x089C must report unmodeled header/footer: {:?}",
        pf_non_empty.missing_features
    );
}

#[test]
fn xls_lossy_features_warns_only_for_unmodeled_page_setup() {
    let mut wb = Workbook::new_blank();
    assert!(xls_write::compatibility_warnings(&wb).is_empty());

    wb.sheets[0].page.different_first_page = true;
    assert!(xls_write::compatibility_warnings(&wb)
        .iter()
        .any(|w| w.contains("首页不同")));

    wb.sheets[0].page = PageSetup::default();
    wb.sheets[0].page.watermark.text = "内部机密".into();
    assert!(xls_write::compatibility_warnings(&wb)
        .iter()
        .any(|w| w.contains("水印")));

    wb.sheets[0].page = PageSetup::default();
    wb.sheets[0].page.print_area = Some((0, 0, 10, 5));
    assert!(xls_write::compatibility_warnings(&wb).is_empty());

    wb.sheets[0].page.print_area = Some((0, 0, 70_000, 5));
    assert!(xls_write::compatibility_warnings(&wb)
        .iter()
        .any(|w| w.contains("打印区域")));

    wb.sheets[0].page = PageSetup::default();
    wb.sheets[0].page.row_breaks = vec![70_000];
    assert!(xls_write::compatibility_warnings(&wb)
        .iter()
        .any(|w| w.contains("手动分页符")));
}

// ============================================================================
// #8: Shapes theme colors, empty-shape edit_block, foreign anchor shifts,
//     read-only cxnSp / grpSp display shapes
// ============================================================================

#[test]
fn shapes_theme_colors_and_style_fallback_resolve_real_fixtures() {
    // 1. smartart.xlsx has Box3D whose fill/line/font come purely from <xdr:style> schemeClr.
    let wb_3d = xlsx::load(&fixture("qa01/formats/smartart.xlsx")).unwrap();
    let box3d = wb_3d.sheets[0]
        .textboxes
        .iter()
        .find(|t| t.name == "Box3D")
        .expect("Box3D should be loaded");
    assert!(
        box3d.fill.is_some(),
        "Box3D fill from <xdr:style><a:fillRef> must resolve instead of rendering transparent"
    );
    assert!(
        box3d.line.is_some(),
        "Box3D line from <xdr:style><a:lnRef> must resolve"
    );
    assert_eq!(
        box3d.color,
        [255, 255, 255],
        "Box3D font color from <xdr:style><a:fontRef><a:schemeClr val=\"lt1\"/> must resolve to white"
    );

    // 2. shapes.xlsx has BoxB (explicit fill + <xdr:style> lnRef), LinkAB (cxnSp), GroupAC (grpSp).
    let wb_sh = xlsx::load(&fixture("qa01/formats/shapes.xlsx")).unwrap();
    let sh = &wb_sh.sheets[0];
    assert_eq!(sh.textboxes.len(), 1);
    let box_b = &sh.textboxes[0];
    assert_eq!(box_b.name, "BoxB");
    assert_eq!(box_b.fill, Some([0x00, 0xFF, 0x00]));
    assert!(box_b.line.is_some(), "BoxB stroke from <xdr:style><a:lnRef> must resolve");

    // Display shapes must contain LinkAB connector + GroupAC's BoxA & OvalC children.
    let link_ab = sh
        .display_shapes
        .iter()
        .find(|d| d.name == "LinkAB")
        .expect("LinkAB connector must be parsed as read-only DisplayShape");
    assert!(link_ab.is_connector);
    assert!(link_ab.line.is_some(), "LinkAB theme stroke must resolve");

    let box_a = sh
        .display_shapes
        .iter()
        .find(|d| d.name == "BoxA")
        .expect("GroupAC child BoxA must be parsed");
    assert!(!box_a.is_connector);
    assert_eq!(box_a.kind, ShapeKind::Rect);
    assert_eq!(box_a.fill, Some([0xFF, 0x00, 0x00]));
    assert!(box_a.sub_rect.is_some());

    let oval_c = sh
        .display_shapes
        .iter()
        .find(|d| d.name == "OvalC")
        .expect("GroupAC child OvalC must be parsed");
    assert!(!oval_c.is_connector);
    assert_eq!(oval_c.kind, ShapeKind::Ellipse);
    assert!(oval_c.fill.is_some(), "OvalC theme accent1 fill must resolve");
    assert!(oval_c.line.is_some(), "OvalC theme shaded border must resolve");
    assert!(oval_c.sub_rect.is_some());

    // 3. Synthetic theme palette + shade/tint/lumMod/lumOff + explicit <a:noFill/> override check.
    let mut palette = [[0u8; 3]; 12];
    palette[0] = [0x10, 0x10, 0x10]; // dk1
    palette[1] = [0xFF, 0xFF, 0xFF]; // lt1
    palette[4] = [0x20, 0x60, 0xA0]; // accent1
    let xml = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:sp>
          <xdr:nvSpPr><xdr:cNvPr id="2" name="NoFillBox"/><xdr:cNvSpPr/></xdr:nvSpPr>
          <xdr:spPr><a:prstGeom prst="rect"/><a:noFill/><a:ln><a:solidFill><a:schemeClr val="accent1"><a:shade val="50000"/></a:schemeClr></a:solidFill></a:ln></xdr:spPr>
          <xdr:style><a:fillRef idx="1"><a:schemeClr val="accent1"/></a:fillRef></xdr:style>
        </xdr:sp>
      </xdr:twoCellAnchor>
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>5</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:sp>
          <xdr:nvSpPr><xdr:cNvPr id="3" name="TintedBox"/><xdr:cNvSpPr/></xdr:nvSpPr>
          <xdr:spPr><a:prstGeom prst="rect"/><a:solidFill><a:schemeClr val="accent1"><a:tint val="50000"/></a:schemeClr></a:solidFill><a:ln><a:noFill/></a:ln></xdr:spPr>
        </xdr:sp>
      </xdr:twoCellAnchor>
    </xdr:wsDr>"#;
    let parsed = textbox::parse_drawing_with_theme(xml, &palette);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].fill, None, "explicit <a:noFill/> must NOT fall back to <xdr:style>");
    assert_eq!(parsed[0].line, Some([0x10, 0x30, 0x50]), "50% shade of #2060A0 = #103050");
    assert_eq!(parsed[1].fill, Some([144, 176, 208]), "50% tint of (32,96,160) toward 255");
    assert_eq!(parsed[1].line, None, "explicit <a:ln><a:noFill/></a:ln> must remain None");
}

#[test]
fn shifting_empty_3d_shape_and_smartart_preserves_style_and_shifts_anchors() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("smartart_shift.xlsx");
    std::fs::copy(fixture("qa01/formats/smartart.xlsx"), &work).unwrap();

    let mut wb = xlsx::load(&work).unwrap();
    let orig_box3d = wb.sheets[0]
        .textboxes
        .iter()
        .find(|t| t.name == "Box3D")
        .unwrap()
        .clone();
    assert_eq!(wb.sheets[0].foreign_anchors.len(), 1, "SmartArt graphicFrame must be tracked");
    let orig_sa = wb.sheets[0].foreign_anchors[0].clone();

    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 2 });
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 0, n: 1 });

    // Save in place using receipt (and save a second time to verify idempotency!).
    let r1 = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
    r1.apply_to(&mut wb);
    let r2 = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
    r2.apply_to(&mut wb);

    let draw = read_zip_text(&work, "xl/drawings/drawing1.xml").unwrap();
    assert!(draw.contains("<a:scene3d>"), "3D scene must survive shifting an empty shape: {draw}");
    assert!(draw.contains("<a:sp3d"), "3D sp3d must survive shifting an empty shape: {draw}");
    assert!(draw.contains("<xdr:style>"), "<xdr:style> must survive shifting an empty shape: {draw}");
    assert!(draw.contains("<xdr:graphicFrame"), "SmartArt graphicFrame must survive");

    // Reload and verify BOTH Box3D and SmartArt shifted by EXACTLY (+2 rows, +1 col).
    let back = xlsx::load(&work).unwrap();
    let b3 = back.sheets[0]
        .textboxes
        .iter()
        .find(|t| t.name == "Box3D")
        .unwrap();
    assert_eq!(b3.from, (orig_box3d.from.0 + 1, orig_box3d.from.1, orig_box3d.from.2 + 2, orig_box3d.from.3));
    assert_eq!(b3.to, (orig_box3d.to.0 + 1, orig_box3d.to.1, orig_box3d.to.2 + 2, orig_box3d.to.3));

    assert_eq!(back.sheets[0].foreign_anchors.len(), 1);
    let back_sa = &back.sheets[0].foreign_anchors[0];
    assert_eq!(back_sa.from, (orig_sa.from.0 + 1, orig_sa.from.1, orig_sa.from.2 + 2, orig_sa.from.3));
    assert_eq!(
        back_sa.to,
        orig_sa.to.map(|t| (t.0 + 1, t.1, t.2 + 2, t.3))
    );
}

#[test]
fn foreign_drawing_anchors_shift_idempotently_and_restore_on_undo() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("shapes_shift.xlsx");
    std::fs::copy(fixture("qa01/formats/shapes.xlsx"), &work).unwrap();

    let mut wb = xlsx::load(&work).unwrap();
    // shapes.xlsx has 2 foreign anchors: LinkAB (cxnSp) and GroupAC (grpSp) — ChartD is owned by charts.
    assert_eq!(wb.sheets[0].foreign_anchors.len(), 2);
    let orig_foreign = wb.sheets[0].foreign_anchors.clone();
    let orig_display = wb.sheets[0].display_shapes.clone();

    let mut undo = sheetcore::undo::UndoStack::new();
    let op_rows = Structural::InsertRows { at: 0, n: 3 };
    let snap_r_before = sheetcore::undo::snapshot_structure(&wb, 0, &op_rows);
    apply_structural_wb(&mut wb, 0, &op_rows);
    let snap_r_after = snap_r_before.capture_after(&wb);
    undo.push_structure(op_rows.label(), snap_r_before, snap_r_after, (0, 0, 0));
    let op_cols = Structural::InsertCols { at: 0, n: 2 };
    let snap_c_before = sheetcore::undo::snapshot_structure(&wb, 0, &op_cols);
    apply_structural_wb(&mut wb, 0, &op_cols);
    let snap_c_after = snap_c_before.capture_after(&wb);
    undo.push_structure(op_cols.label(), snap_c_before, snap_c_after, (0, 0, 0));

    // Display shapes must shift immediately in memory for UI rendering.
    for (orig, cur) in orig_display.iter().zip(&wb.sheets[0].display_shapes) {
        assert_eq!(cur.from.0, orig.from.0 + 2);
        assert_eq!(cur.from.2, orig.from.2 + 3);
        assert_eq!(cur.to.0, orig.to.0 + 2);
        assert_eq!(cur.to.2, orig.to.2 + 3);
    }

    // Save 3 times in a row — must NEVER double-shift!
    for _ in 0..3 {
        let r = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
        r.apply_to(&mut wb);
    }
    let reloaded = xlsx::load(&work).unwrap();
    assert_eq!(reloaded.sheets[0].foreign_anchors.len(), 2);
    for (orig, got) in orig_foreign.iter().zip(&reloaded.sheets[0].foreign_anchors) {
        assert_eq!(got.from, (orig.from.0 + 2, orig.from.1, orig.from.2 + 3, orig.from.3));
        assert_eq!(got.to, orig.to.map(|t| (t.0 + 2, t.1, t.2 + 3, t.3)));
    }
    let draw_xml = read_zip_text(&work, "xl/drawings/drawing1.xml").unwrap();
    assert!(draw_xml.contains("<xdr:grpSp"), "grpSp must remain intact");
    assert!(draw_xml.contains("<xdr:cxnSp"), "cxnSp must remain intact");

    // Undo after save must restore original foreign anchors and persist them back on next save!
    undo.undo_workbook(&mut wb, |_, _, _, _| true)
        .expect("undo insert cols must succeed");
    undo.undo_workbook(&mut wb, |_, _, _, _| true)
        .expect("undo insert rows must succeed");
    assert_eq!(wb.sheets[0].foreign_anchors, orig_foreign);
    assert_eq!(wb.sheets[0].display_shapes, orig_display);
    let r_undo = xlsx::save_atomic_with_receipt(&work, &wb).unwrap();
    r_undo.apply_to(&mut wb);
    let after_undo = xlsx::load(&work).unwrap();
    assert_eq!(after_undo.sheets[0].foreign_anchors, orig_foreign);
    assert_eq!(after_undo.sheets[0].display_shapes, orig_display);
}

#[test]
fn foreign_anchor_respects_edit_as_one_cell_absolute_and_one_cell_anchor_sp() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <xdr:twoCellAnchor editAs="oneCell">
    <xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>6</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:cxnSp><xdr:nvCxnSpPr><xdr:cNvPr id="10" name="OneCellConn"/><xdr:cNvCxnSpPr/></xdr:nvCxnSpPr><xdr:spPr/></xdr:cxnSp>
  </xdr:twoCellAnchor>
  <xdr:twoCellAnchor editAs="absolute">
    <xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>6</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:cxnSp><xdr:nvCxnSpPr><xdr:cNvPr id="11" name="AbsConn"/><xdr:cNvCxnSpPr/></xdr:nvCxnSpPr><xdr:spPr/></xdr:cxnSp>
  </xdr:twoCellAnchor>
  <xdr:oneCellAnchor>
    <xdr:from><xdr:col>2</xdr:col><xdr:colOff>100</xdr:colOff><xdr:row>4</xdr:row><xdr:rowOff>200</xdr:rowOff></xdr:from>
    <xdr:ext cx="500000" cy="300000"/>
    <xdr:sp><xdr:nvSpPr><xdr:cNvPr id="12" name="OneCellSp"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp>
  </xdr:oneCellAnchor>
</xdr:wsDr>"#;

    let mut wb = Workbook::new_blank();
    wb.sheets[0].foreign_anchors = textbox::parse_foreign_anchors(xml);
    assert_eq!(wb.sheets[0].foreign_anchors.len(), 3);
    assert_eq!(wb.sheets[0].foreign_anchors[0].edit_as, AnchorEditAs::OneCell);
    assert_eq!(wb.sheets[0].foreign_anchors[1].edit_as, AnchorEditAs::Absolute);
    assert!(wb.sheets[0].foreign_anchors[2].is_one_cell);

    // Insert 2 rows at row 4 (inside OneCellConn's 2..6 span, at OneCellSp's row 4):
    // - OneCellConn: from row 2 unchanged -> to row stays 6 (span=4 preserved!)
    // - AbsConn: completely unchanged!
    // - OneCellSp: from row 4 -> row 6!
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 4, n: 2 });
    assert_eq!(wb.sheets[0].foreign_anchors[0].from.2, 2);
    assert_eq!(wb.sheets[0].foreign_anchors[0].to.unwrap().2, 6);
    assert_eq!(wb.sheets[0].foreign_anchors[1].from.2, 2);
    assert_eq!(wb.sheets[0].foreign_anchors[1].to.unwrap().2, 6);
    assert_eq!(wb.sheets[0].foreign_anchors[2].from.2, 6);

    // Now insert 1 row at row 0 (above all):
    // - OneCellConn shifts (2..6) -> (3..7)
    // - AbsConn stays (2..6)
    // - OneCellSp shifts 6 -> 7
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(wb.sheets[0].foreign_anchors[0].from.2, 3);
    assert_eq!(wb.sheets[0].foreign_anchors[0].to.unwrap().2, 7);
    assert_eq!(wb.sheets[0].foreign_anchors[1].from.2, 2);
    assert_eq!(wb.sheets[0].foreign_anchors[1].to.unwrap().2, 6);
    assert_eq!(wb.sheets[0].foreign_anchors[2].from.2, 7);

    // Patching XML + running rewrite_drawing must preserve OneCellSp (not delete it!) and apply exact coords.
    let patched = textbox::patch_foreign_anchors(xml, &wb.sheets[0].foreign_anchors);
    let rewritten = textbox::rewrite_drawing(&patched, &[]);
    assert!(rewritten.contains("OneCellSp"), "oneCellAnchor <xdr:sp> must NOT be deleted by rewrite_drawing");
    let reparsed = textbox::parse_foreign_anchors(&rewritten);
    assert_eq!(reparsed, wb.sheets[0].foreign_anchors);
}

#[test]
fn editing_text_on_shapes_with_tint_tailend_and_self_closing_rpr_produces_valid_xml() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:sp>
      <xdr:nvSpPr><xdr:cNvPr id="2" name="TintedNonEmpty"/><xdr:cNvSpPr/></xdr:nvSpPr>
      <xdr:spPr>
        <a:prstGeom prst="rect"><a:avLst/></a:prstGeom>
        <a:solidFill><a:schemeClr val="accent1"><a:tint val="50000"/></a:schemeClr></a:solidFill>
        <a:ln w="12700"><a:solidFill><a:srgbClr val="112233"/></a:solidFill><a:tailEnd type="triangle"/></a:ln>
      </xdr:spPr>
      <xdr:txBody>
        <a:bodyPr/><a:lstStyle/>
        <a:p>
          <a:r><a:rPr lang="zh-CN" sz="1200"/><a:t>旧第一段</a:t></a:r>
          <a:r><a:rPr lang="zh-CN" sz="1200"><a:solidFill><a:srgbClr val="112233"/></a:solidFill></a:rPr><a:t>旧第二段</a:t></a:r>
        </a:p>
      </xdr:txBody>
    </xdr:sp>
  </xdr:twoCellAnchor>
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>4</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>7</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:sp>
      <xdr:nvSpPr><xdr:cNvPr id="3" name="TintedEmpty3D"/><xdr:cNvSpPr/></xdr:nvSpPr>
      <xdr:spPr>
        <a:prstGeom prst="roundRect"><a:avLst/></a:prstGeom>
        <a:solidFill><a:schemeClr val="accent1"><a:tint val="50000"/></a:schemeClr></a:solidFill>
        <a:scene3d><a:camera prst="orthographicFront"/></a:scene3d>
        <a:sp3d extrusionH="12700"/>
      </xdr:spPr>
      <xdr:style>
        <a:lnRef idx="2"><a:schemeClr val="accent1"><a:shade val="50000"/></a:schemeClr></a:lnRef>
        <a:fillRef idx="1"><a:schemeClr val="accent1"/></a:fillRef>
        <a:fontRef idx="minor"><a:schemeClr val="lt1"/></a:fontRef>
      </xdr:style>
      <xdr:txBody><a:bodyPr/><a:lstStyle/><a:p /></xdr:txBody>
    </xdr:sp>
  </xdr:twoCellAnchor>
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>8</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>10</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:sp>
      <xdr:nvSpPr><xdr:cNvPr id="4" name="SelfClosingT"/><xdr:cNvSpPr/></xdr:nvSpPr>
      <xdr:spPr><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:schemeClr val="accent2"><a:tint val="40000"/></a:schemeClr></a:solidFill></xdr:spPr>
      <xdr:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr sz="1100"/><a:t/></a:r></a:p></xdr:txBody>
    </xdr:sp>
  </xdr:twoCellAnchor>
</xdr:wsDr>"#;

    let mut tbs = textbox::parse_drawing(xml);
    assert_eq!(tbs.len(), 3);
    tbs[0].text = "新标题文本".into();
    tbs[1].text = "立体新字".into();
    tbs[2].text = "补全空节点".into();

    let out = textbox::rewrite_drawing(xml, &tbs);
    roxmltree::Document::parse(&out)
        .unwrap_or_else(|e| panic!("rewritten drawing XML must be well-formed: {e}\n{out}"));

    assert!(out.contains(r#"<a:tint val="50000"/>"#), "a:tint must not be corrupted: {out}");
    assert!(out.contains(r#"<a:tailEnd type="triangle"/>"#), "a:tailEnd must not be corrupted: {out}");
    assert!(out.contains("<a:scene3d>"), "3D scene must survive adding text to <a:p />: {out}");
    assert!(out.contains("<a:sp3d "), "sp3d must survive adding text to <a:p />: {out}");
    assert!(out.contains("<xdr:style>"), "xdr:style must survive adding text to <a:p />: {out}");

    let reparsed = textbox::parse_drawing(&out);
    assert_eq!(reparsed.len(), 3);
    assert_eq!(reparsed[0].text, "新标题文本");
    assert_eq!(reparsed[1].text, "立体新字");
    assert_eq!(reparsed[2].text, "补全空节点");
}

#[test]
fn slicer_and_timeline_graphic_frames_are_excluded_from_foreign_anchors() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>5</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:graphicFrame macro="">
      <xdr:nvGraphicFramePr><xdr:cNvPr id="10" name="RegionSlicer"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr>
      <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2010/slicer"><sle:slicer xmlns:sle="http://schemas.microsoft.com/office/drawing/2010/slicer" name="RegionSlicer"/></a:graphicData></a:graphic>
    </xdr:graphicFrame>
  </xdr:twoCellAnchor>
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>4</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:graphicFrame macro="">
      <xdr:nvGraphicFramePr><xdr:cNvPr id="11" name="OrderTimeline"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr>
      <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2012/timeslicer"><tsle:timeslicer xmlns:tsle="http://schemas.microsoft.com/office/drawing/2012/timeslicer" name="OrderTimeline"/></a:graphicData></a:graphic>
    </xdr:graphicFrame>
  </xdr:twoCellAnchor>
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>7</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>5</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>12</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:graphicFrame macro="">
      <xdr:nvGraphicFramePr><xdr:cNvPr id="12" name="Diagram 1"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/diagram"><dgm:relIds xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram"/></a:graphicData></a:graphic>
    </xdr:graphicFrame>
  </xdr:twoCellAnchor>
</xdr:wsDr>"#;

    let mut anchors = textbox::parse_foreign_anchors(xml);
    assert_eq!(anchors.len(), 1, "only SmartArt must be captured, not slicer/timeline: {anchors:?}");
    assert_eq!(anchors[0].from, (1, 0, 7, 0));
    assert_eq!(anchors[0].to, Some((5, 0, 12, 0)));

    anchors[0].from.2 += 2;
    anchors[0].to.as_mut().unwrap().2 += 2;
    let patched = textbox::patch_foreign_anchors(xml, &anchors);
    roxmltree::Document::parse(&patched).unwrap();

    // Slicer and timeline anchors must stay completely untouched; SmartArt shifts 7..12 -> 9..14.
    let reparsed = textbox::parse_foreign_anchors(&patched);
    assert_eq!(reparsed.len(), 1);
    assert_eq!(reparsed[0].from, (1, 0, 9, 0));
    assert_eq!(reparsed[0].to, Some((5, 0, 14, 0)));
    assert!(patched.contains("<xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"));
    assert!(patched.contains("<xdr:from><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"));
}
