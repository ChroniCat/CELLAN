//! Regression tests for [H2] `<sheetFormatPr zeroHeight="1"/>` default row height
//! and [M1] `defaultColWidth`, `<col>` 72px override filtering, and explicit
//! `defaultRowHeight="15"` vs `ht="13.5"` row height parity across buffered and streaming loaders.

use sheetcore::layout::{DEFAULT_COL_W, DEFAULT_ROW_H, col_width_to_px, pt_to_px};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::xlsx::{load_diag, save, save_atomic_with_receipt};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

fn write_single_sheet_xlsx(sheet_xml: &str) -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("layout_case.xlsx");
    save(&path, &Workbook::new_blank()).unwrap();
    let part = sheetcore::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
    sheetcore::fixups::write_parts(&path, &[(part.clone(), sheet_xml.as_bytes().to_vec())])
        .unwrap();
    (dir, path, part)
}

/// Build >= 1 MiB of filler rows starting at `start_row` so `load_diag` exercises
/// the streaming worksheet reader (`xlsx_read_stream`).
fn pad_rows_for_streaming(start_row: u32, count: u32) -> String {
    let mut out = String::with_capacity(count as usize * 56);
    for r in start_row..start_row + count {
        let _ = write!(out, "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c></row>");
    }
    assert!(
        out.len() >= 1024 * 1024,
        "filler rows must exceed 1 MiB streaming threshold, got {} bytes",
        out.len()
    );
    out
}

/// Minimal valid 1x1 PNG bytes.
fn tiny_png() -> Vec<u8> {
    const B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    for ch in B64.bytes() {
        if ch == b'=' {
            break;
        }
        let Some(pos) = T.iter().position(|c| *c == ch) else {
            continue;
        };
        buf = (buf << 6) | pos as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

fn read_zip_string(path: &Path, entry: &str) -> String {
    let file = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let mut s = String::new();
    zip.by_name(entry).unwrap().read_to_string(&mut s).unwrap();
    s
}

#[test]
fn zero_height_default_buffered_and_streaming_match_and_do_not_stretch_two_cell_picture() {
    let head_rows = concat!(
        r#"<row r="1" ht="14.25"><c r="A1"><v>1</v></c></row>"#,
        r#"<row r="2" ht="14.25" customHeight="1"><c r="A2"><v>2</v></c></row>"#,
        r#"<row r="3" ht="13.5"><c r="A3"><v>3</v></c></row>"#,
        r#"<row r="4" ht="13.5" customHeight="1"><c r="A4"><v>4</v></c></row>"#,
        r#"<row r="5"><c r="A5"><v>5</v></c></row>"#,
        // Rows 6..20 are unmentioned empty rows (must default to 0px!).
        // Row 21 has `ph="1"` so streaming path also tests `FastRow::FallbackRow` -> `parse_section`.
        r#"<row r="21" ht="14.25" ph="1"><c r="A21"><v>21</v></c></row>"#,
        r#"<row r="22" ht="24" customHeight="1"><c r="A22"><v>22</v></c></row>"#,
    );
    let pad = pad_rows_for_streaming(30, 26_000);

    for (label, fmt_pr, extra_rows) in [
        (
            "buffered defaultRowHeight-before-zeroHeight",
            r#"<sheetFormatPr defaultRowHeight="14.25" zeroHeight="1"/>"#,
            "",
        ),
        (
            "buffered zeroHeight-before-defaultRowHeight",
            r#"<sheetFormatPr zeroHeight="true" defaultRowHeight="14.25"/>"#,
            "",
        ),
        (
            "buffered zeroHeight-only",
            r#"<sheetFormatPr zeroHeight="1"/>"#,
            "",
        ),
        (
            "streaming defaultRowHeight-before-zeroHeight",
            r#"<sheetFormatPr defaultRowHeight="14.25" zeroHeight="1"/>"#,
            pad.as_str(),
        ),
        (
            "streaming zeroHeight-before-defaultRowHeight",
            r#"<sheetFormatPr zeroHeight="true" defaultRowHeight="14.25"/>"#,
            pad.as_str(),
        ),
    ] {
        let xml = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#,
                r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
                r#"{fmt_pr}<sheetData>{head_rows}{extra_rows}</sheetData>"#,
                r#"<drawing r:id="rId1"/></worksheet>"#,
            ),
            fmt_pr = fmt_pr,
            head_rows = head_rows,
            extra_rows = extra_rows,
        );
        let (_dir, path, sheet_part) = write_single_sheet_xlsx(&xml);

        // Attach a twoCellAnchor picture spanning row 0..row 20 (including 16 zeroHeight empty rows 4..19).
        let drawing_xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
            r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
            r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
            r#"<xdr:twoCellAnchor>"#,
            r#"<xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"#,
            r#"<xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>20</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>"#,
            r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="Picture 1"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
            r#"<xdr:blipFill><a:blip r:embed="rId1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
            r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1000000" cy="704850"/></a:xfrm><a:prstGeom prst="rect"/></xdr:spPr></xdr:pic>"#,
            r#"<xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#,
        );
        let sheet_rels = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>"#,
            r#"</Relationships>"#,
        );
        let drawing_rels = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
            r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
            r#"</Relationships>"#,
        );
        let rels_part = sheet_part.replace("worksheets/", "worksheets/_rels/") + ".rels";
        sheetcore::fixups::write_parts(
            &path,
            &[
                (rels_part, sheet_rels.as_bytes().to_vec()),
                ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
                (
                    "xl/drawings/_rels/drawing1.xml.rels".into(),
                    drawing_rels.as_bytes().to_vec(),
                ),
                ("xl/media/image1.png".into(), tiny_png()),
            ],
        )
        .unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{label}: {:?}", diag.problems);
        let sh = &wb.sheets[0];

        assert_eq!(sh.rows.default_size(), 0.0, "{label}: default row height must be 0px");
        assert_eq!(sh.rows.size(0), pt_to_px(14.25), "{label}: row 1 uncustom ht=14.25");
        assert_eq!(sh.rows.size(1), pt_to_px(14.25), "{label}: row 2 custom ht=14.25");
        assert_eq!(sh.rows.size(2), pt_to_px(13.5), "{label}: row 3 uncustom ht=13.5");
        assert_eq!(sh.rows.size(3), pt_to_px(13.5), "{label}: row 4 custom ht=13.5");
        assert_eq!(sh.rows.size(4), 0.0, "{label}: row 5 without ht inherits 0px");
        for empty_r in 5..20u32 {
            assert_eq!(sh.rows.size(empty_r), 0.0, "{label}: unmentioned row {empty_r} must be 0px");
        }
        assert_eq!(sh.rows.size(20), pt_to_px(14.25), "{label}: row 21 fallback uncustom ht=14.25");
        assert_eq!(sh.rows.size(21), pt_to_px(24.0), "{label}: row 22 custom ht=24");
        assert_eq!(sh.rows.size(500), 0.0, "{label}: unmentioned trailing row must be 0px");

        assert!(sh.auto_row_heights.contains(&0), "{label}: row 1 is auto height");
        assert!(!sh.auto_row_heights.contains(&1), "{label}: row 2 is custom height");
        assert!(sh.auto_row_heights.contains(&2), "{label}: row 3 is auto height");
        assert!(!sh.auto_row_heights.contains(&3), "{label}: row 4 is custom height");
        assert!(sh.auto_row_heights.contains(&20), "{label}: row 21 fallback is auto height");

        // Two-cell picture spanning rows 0..20 must NOT be stretched by the 16 empty zeroHeight rows 4..19.
        assert_eq!(sh.pictures.len(), 1, "{label}: picture must load");
        let pic = &sh.pictures[0];
        assert_eq!(pic.rect, (0, 0, 20, 2), "{label}: twoCellAnchor rect");
        let expected_span_h = pt_to_px(14.25) * 2.0 + pt_to_px(13.5) * 2.0; // 19 + 19 + 18 + 18 = 74px
        let actual_span_h = sh.rows.pos(pic.rect.2) - sh.rows.pos(pic.rect.0);
        assert!(
            (actual_span_h - expected_span_h).abs() < 0.01,
            "{label}: twoCellAnchor height across empty zeroHeight rows must be {expected_span_h}px, got {actual_span_h}px"
        );

        // Delta save after editing a cell + a single row height must preserve zeroHeight="1",
        // preserve untouched ht="14.25" rows, and must NOT materialize 1M rows.
        wb.sheets[0].set(
            4,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        wb.sheets[0].rows.set(10, 30.0);
        wb.sheets[0].layout_dirty = true;
        let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(receipt.used_cell_delta, "{label}: expected delta save");
        let saved_xml = read_zip_string(&path, &sheet_part);
        assert!(
            saved_xml.contains("zeroHeight="),
            "{label}: zeroHeight attribute must survive delta save"
        );
        assert!(
            saved_xml.contains(r#"<row r="1" ht="14.25">"#),
            "{label}: untouched visible row under zeroHeight must keep ht=14.25 verbatim"
        );
        assert!(
            saved_xml.len() < xml.len() + 64 * 1024,
            "{label}: delta save must not materialize 1M zeroHeight rows (len={})",
            saved_xml.len()
        );

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete(), "{label} reload: {:?}", diag2.problems);
        let rsh = &reloaded.sheets[0];
        assert_eq!(rsh.rows.default_size(), 0.0, "{label} reload: default stays 0px");
        assert_eq!(rsh.rows.size(0), pt_to_px(14.25), "{label} reload: row 1 stays 19px");
        assert_eq!(rsh.rows.size(10), 30.0, "{label} reload: edited row 11 is 30px");
        assert_eq!(rsh.rows.size(11), 0.0, "{label} reload: unmentioned row 12 stays 0px");
    }
}

#[test]
fn zero_height_fresh_save_direct_and_skeleton_paths_roundtrip_without_materializing_rows() {
    // Load a zeroHeight="1" worksheet with explicit visible rows, outline level, custom col default,
    // and a twoCellAnchor picture, then test fresh Save-As (`wb.path = None`) through BOTH:
    //   1) `write_direct` (`direct_sheet_shell_xml`, no pictures)
    //   2) `write_fresh_skeleton` (`minimal_sheet_shell_xml`, with picture)
    let xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<sheetFormatPr defaultRowHeight="14.25" zeroHeight="1" defaultColWidth="15"/>"#,
        r#"<sheetData>"#,
        r#"<row r="1" ht="14.25" outlineLevel="1"><c r="A1"><v>1</v></c></row>"#,
        r#"<row r="2" ht="13.5" customHeight="1"><c r="A2"><v>2</v></c></row>"#,
        r#"<row r="21" ht="24" customHeight="1"><c r="A21"><v>21</v></c></row>"#,
        r#"</sheetData><drawing r:id="rId1"/></worksheet>"#,
    );
    let (dir, src_path, sheet_part) = write_single_sheet_xlsx(xml);
    let drawing_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
        r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<xdr:twoCellAnchor>"#,
        r#"<xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"#,
        r#"<xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>20</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>"#,
        r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="Pic"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
        r#"<xdr:blipFill><a:blip r:embed="rId1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
        r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1000000" cy="352425"/></a:xfrm><a:prstGeom prst="rect"/></xdr:spPr></xdr:pic>"#,
        r#"<xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#,
    );
    let sheet_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>"#,
        r#"</Relationships>"#,
    );
    let drawing_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
        r#"</Relationships>"#,
    );
    let rels_part = sheet_part.replace("worksheets/", "worksheets/_rels/") + ".rels";
    sheetcore::fixups::write_parts(
        &src_path,
        &[
            (rels_part, sheet_rels.as_bytes().to_vec()),
            ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
            (
                "xl/drawings/_rels/drawing1.xml.rels".into(),
                drawing_rels.as_bytes().to_vec(),
            ),
            ("xl/media/image1.png".into(), tiny_png()),
        ],
    )
    .unwrap();

    let (loaded, diag) = load_diag(&src_path).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    assert_eq!(loaded.sheets[0].rows.default_size(), 0.0);
    assert_eq!(loaded.sheets[0].pictures.len(), 1);

    // 1) Direct fresh save (`write_direct` -> `direct_sheet_shell_xml`, no pictures, no source zip).
    {
        let mut wb_direct = Workbook::new_blank();
        wb_direct.styles = loaded.styles.clone();
        let mut sh = loaded.sheets[0].clone();
        sh.source_part = None;
        sh.pictures.clear();
        wb_direct.sheets = vec![sh];
        let out_path = dir.path().join("fresh_direct.xlsx");
        save(&out_path, &wb_direct).unwrap();

        let out_part = sheetcore::patch::sheet_targets(&out_path).unwrap()["Sheet1"].clone();
        let out_xml = read_zip_string(&out_path, &out_part);
        assert!(
            out_xml.contains(r#"defaultRowHeight="15" zeroHeight="1""#),
            "direct fresh save must emit zeroHeight=\"1\": {out_xml}"
        );
        assert!(
            out_xml.contains(r#"outlineLevelRow="1""#),
            "direct fresh save must keep outlineLevelRow: {out_xml}"
        );
        assert!(
            !out_xml.contains(r#"defaultRowHeight="0.00""#),
            "must not emit broken defaultRowHeight=\"0.00\": {out_xml}"
        );
        assert!(out_xml.len() < 32 * 1024, "must not materialize 1M rows");

        let (back, diag_back) = load_diag(&out_path).unwrap();
        assert!(diag_back.is_complete(), "{:?}", diag_back.problems);
        let sh = &back.sheets[0];
        assert_eq!(sh.rows.default_size(), 0.0);
        assert_eq!(sh.rows.size(0), pt_to_px(14.25));
        assert_eq!(sh.rows.size(1), pt_to_px(13.5));
        assert_eq!(sh.rows.size(5), 0.0);
        assert_eq!(sh.rows.size(20), pt_to_px(24.0));
        assert_eq!(sh.cols.default_size(), col_width_to_px(15.0));
    }

    // 2) Skeleton fresh save (`write_fresh_skeleton` -> `minimal_sheet_shell_xml`, with picture, no source zip).
    {
        let mut wb_skel = Workbook::new_blank();
        wb_skel.styles = loaded.styles.clone();
        let mut sh = loaded.sheets[0].clone();
        sh.source_part = None;
        let png = tiny_png();
        for pic in &mut sh.pictures {
            if pic.data.is_none() {
                pic.data = Some(std::sync::Arc::new(png.clone()));
            }
            pic.part = sheetcore::pic_write::memory_part(&png, "png");
        }
        sh.pictures_dirty = true;
        sh.layout_dirty = true;
        wb_skel.sheets = vec![sh];
        let out_path = dir.path().join("fresh_skeleton_pic.xlsx");
        save(&out_path, &wb_skel).unwrap();

        let out_part = sheetcore::patch::sheet_targets(&out_path).unwrap()["Sheet1"].clone();
        let out_xml = read_zip_string(&out_path, &out_part);
        assert!(
            out_xml.contains(r#"defaultRowHeight="15" zeroHeight="1""#),
            "skeleton fresh save must emit zeroHeight=\"1\": {out_xml}"
        );
        assert!(
            !out_xml.contains(r#"defaultRowHeight="0.00""#),
            "must not emit broken defaultRowHeight=\"0.00\": {out_xml}"
        );
        assert!(out_xml.len() < 32 * 1024, "must not materialize 1M rows");

        let (back, diag_back) = load_diag(&out_path).unwrap();
        assert!(diag_back.is_complete(), "{:?}", diag_back.problems);
        let sh = &back.sheets[0];
        assert_eq!(sh.rows.default_size(), 0.0);
        assert_eq!(sh.rows.size(0), pt_to_px(14.25));
        assert_eq!(sh.rows.size(1), pt_to_px(13.5));
        assert_eq!(sh.rows.size(5), 0.0);
        assert_eq!(sh.rows.size(20), pt_to_px(24.0));
        assert_eq!(sh.cols.default_size(), col_width_to_px(15.0));
        assert_eq!(sh.pictures.len(), 1);
        let span_h = sh.rows.pos(sh.pictures[0].rect.2) - sh.rows.pos(sh.pictures[0].rect.0);
        let expected_h = pt_to_px(14.25) + pt_to_px(13.5); // 19 + 18 = 37px
        assert!(
            (span_h - expected_h).abs() < 0.01,
            "fresh-saved twoCellAnchor across empty zeroHeight rows must stay {expected_h}px, got {span_h}px"
        );
    }
}

#[test]
fn sheet_format_pr_default_col_width_sets_default_and_interacts_with_cols() {
    // 1) Pure defaultColWidth="15" with no <cols>.
    let xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<sheetFormatPr defaultColWidth="15"/>"#,
        r#"<sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#,
    );
    let (_dir, path, _) = write_single_sheet_xlsx(xml);
    let (wb, diag) = load_diag(&path).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    let expected_15 = col_width_to_px(15.0);
    assert_eq!(wb.sheets[0].cols.default_size(), expected_15);
    assert_eq!(wb.sheets[0].cols.size(0), expected_15);
    assert_eq!(wb.sheets[0].cols.size(50), expected_15);
    assert_eq!(wb.sheets[0].cols.len(), 0);

    // 2) defaultColWidth="15" with explicit 72px col B override.
    let xml_override = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<sheetFormatPr defaultColWidth="15"/>"#,
        r#"<cols><col min="2" max="2" width="8.38" customWidth="1"/></cols>"#,
        r#"<sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#,
    );
    let (_dir2, path2, _) = write_single_sheet_xlsx(xml_override);
    let (wb2, diag2) = load_diag(&path2).unwrap();
    assert!(diag2.is_complete(), "{:?}", diag2.problems);
    assert_eq!(wb2.sheets[0].cols.default_size(), expected_15);
    assert_eq!(wb2.sheets[0].cols.size(0), expected_15);
    assert_eq!(wb2.sheets[0].cols.size(1), DEFAULT_COL_W);
    assert_eq!(wb2.sheets[0].cols.custom_size_at(1), Some(DEFAULT_COL_W));
    assert_eq!(wb2.sheets[0].cols.size(2), expected_15);

    // 3) Later wide <col min="1" max="16384" width="20"/> overrides defaultColWidth="15".
    let xml_wide = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<sheetFormatPr defaultColWidth="15"/>"#,
        r#"<cols><col min="1" max="16384" width="20" customWidth="1"/></cols>"#,
        r#"<sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#,
    );
    let (_dir3, path3, _) = write_single_sheet_xlsx(xml_wide);
    let (wb3, diag3) = load_diag(&path3).unwrap();
    assert!(diag3.is_complete(), "{:?}", diag3.problems);
    assert_eq!(wb3.sheets[0].cols.default_size(), col_width_to_px(20.0));

    // 4) Non-positive or non-finite defaultColWidth is ignored.
    for bad in ["0", "-5", "NaN", "inf"] {
        let xml_bad = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                r#"<sheetFormatPr defaultColWidth="{bad}"/>"#,
                r#"<sheetData/></worksheet>"#,
            ),
            bad = bad,
        );
        let (_d, p, _) = write_single_sheet_xlsx(&xml_bad);
        let (w, dg) = load_diag(&p).unwrap();
        assert!(dg.is_complete(), "bad={bad}: {:?}", dg.problems);
        assert_eq!(
            w.sheets[0].cols.default_size(),
            DEFAULT_COL_W,
            "bad defaultColWidth={bad} must be ignored"
        );
    }
}

#[test]
fn wide_col_span_and_72px_override_preserve_col_b_in_both_orders_and_keep_ordinary_sheets_sparse() {
    let expected_15 = col_width_to_px(15.0);
    for (label, cols_xml) in [
        (
            "wide-first-narrow-second",
            r#"<col min="1" max="16384" width="15" customWidth="1"/><col min="2" max="2" width="8.38" customWidth="1"/>"#,
        ),
        (
            "narrow-first-wide-second",
            r#"<col min="2" max="2" width="8.38" customWidth="1"/><col min="1" max="16384" width="15" customWidth="1"/>"#,
        ),
        (
            "split-wide-span",
            r#"<col min="1" max="1" width="15" customWidth="1"/><col min="2" max="2" width="8.38" customWidth="1"/><col min="3" max="16384" width="15" customWidth="1"/>"#,
        ),
    ] {
        let xml = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                r#"<cols>{cols_xml}</cols><sheetData/></worksheet>"#,
            ),
            cols_xml = cols_xml,
        );
        let (_dir, path, _) = write_single_sheet_xlsx(&xml);
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{label}: {:?}", diag.problems);
        let cols = &wb.sheets[0].cols;
        assert_eq!(cols.default_size(), expected_15, "{label}: default col width");
        assert_eq!(cols.size(0), expected_15, "{label}: col A");
        assert_eq!(cols.size(1), DEFAULT_COL_W, "{label}: col B must stay 72px");
        assert_eq!(
            cols.custom_size_at(1),
            Some(DEFAULT_COL_W),
            "{label}: col B must be recorded as custom override"
        );
        assert_eq!(cols.size(2), expected_15, "{label}: col C");
        assert_eq!(cols.len(), 1, "{label}: only col B should be custom");
    }

    // Duplicate narrow col later reset to the wide span's width must resolve to the later width.
    let xml_dup = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<cols><col min="2" max="2" width="8.38" customWidth="1"/>"#,
        r#"<col min="2" max="2" width="15" customWidth="1"/>"#,
        r#"<col min="1" max="16384" width="15" customWidth="1"/></cols>"#,
        r#"<sheetData/></worksheet>"#,
    );
    let (_dir_dup, path_dup, _) = write_single_sheet_xlsx(xml_dup);
    let (wb_dup, diag_dup) = load_diag(&path_dup).unwrap();
    assert!(diag_dup.is_complete(), "{:?}", diag_dup.problems);
    assert_eq!(wb_dup.sheets[0].cols.default_size(), expected_15);
    assert_eq!(wb_dup.sheets[0].cols.size(1), expected_15);
    assert_eq!(wb_dup.sheets[0].cols.len(), 0);

    // Ordinary default-width sheets remain sparse (72px / uncustom 8.43 cols are not materialized).
    let xml_ordinary = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<cols><col min="1" max="1" width="8.43"/><col min="2" max="2" width="8.38" customWidth="1"/>"#,
        r#"<col min="3" max="3" width="8.46"/></cols>"#,
        r#"<sheetData/></worksheet>"#,
    );
    let (_dir_ord, path_ord, _) = write_single_sheet_xlsx(xml_ordinary);
    let (wb_ord, diag_ord) = load_diag(&path_ord).unwrap();
    assert!(diag_ord.is_complete(), "{:?}", diag_ord.problems);
    assert_eq!(wb_ord.sheets[0].cols.default_size(), DEFAULT_COL_W);
    assert_eq!(wb_ord.sheets[0].cols.len(), 0);
}

#[test]
fn default_row_height_15pt_preserves_13_5pt_custom_and_uncustom_rows_buffered_and_streaming() {
    let head_rows = concat!(
        r#"<row r="1" ht="15"><c r="A1"><v>1</v></c></row>"#,
        r#"<row r="2"><c r="A2"><v>2</v></c></row>"#,
        r#"<row r="5" ht="13.5" customHeight="1"><c r="A5"><v>5</v></c></row>"#,
        r#"<row r="6" ht="13.5"><c r="A6"><v>6</v></c></row>"#,
        // `ph="1"` forces streaming fast-path fallback to `parse_section` fragment mode.
        r#"<row r="7" ht="13.5" customHeight="1" ph="1"><c r="A7"><v>7</v></c></row>"#,
        r#"<row r="8" ht="13.5" ph="1"><c r="A8"><v>8</v></c></row>"#,
    );
    let pad = pad_rows_for_streaming(20, 26_000);

    let mut pos10_results = Vec::new();
    for (label, extra_rows) in [("buffered", ""), ("streaming", pad.as_str())] {
        let xml = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                r#"<sheetFormatPr defaultRowHeight="15"/>"#,
                r#"<sheetData>{head_rows}{extra_rows}</sheetData></worksheet>"#,
            ),
            head_rows = head_rows,
            extra_rows = extra_rows,
        );
        let (_dir, path, _) = write_single_sheet_xlsx(&xml);
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{label}: {:?}", diag.problems);
        let sh = &wb.sheets[0];

        assert_eq!(sh.rows.default_size(), pt_to_px(15.0), "{label}: defaultRowHeight=15 -> 20px");
        assert_eq!(sh.rows.size(0), 20.0, "{label}: row 1 uncustom ht=15 inherits 20px");
        assert_eq!(sh.rows.custom_size_at(0), None, "{label}: row 1 must not be custom");
        assert_eq!(sh.rows.size(1), 20.0, "{label}: row 2 without ht inherits 20px");
        assert_eq!(sh.rows.size(2), 20.0, "{label}: unmentioned row 3 inherits 20px");

        assert_eq!(sh.rows.size(4), 18.0, "{label}: row 5 custom ht=13.5 -> 18px");
        assert_eq!(sh.rows.custom_size_at(4), Some(18.0), "{label}: row 5 is custom 18px");
        assert!(!sh.auto_row_heights.contains(&4), "{label}: row 5 is manual");

        assert_eq!(sh.rows.size(5), 18.0, "{label}: row 6 uncustom ht=13.5 -> 18px");
        assert_eq!(sh.rows.custom_size_at(5), Some(18.0), "{label}: row 6 is stored 18px");
        assert!(sh.auto_row_heights.contains(&5), "{label}: row 6 is auto height");

        assert_eq!(sh.rows.size(6), 18.0, "{label}: row 7 fallback custom ht=13.5 -> 18px");
        assert_eq!(sh.rows.custom_size_at(6), Some(18.0), "{label}: row 7 is custom 18px");
        assert!(!sh.auto_row_heights.contains(&6), "{label}: row 7 is manual");

        assert_eq!(sh.rows.size(7), 18.0, "{label}: row 8 fallback uncustom ht=13.5 -> 18px");
        assert_eq!(sh.rows.custom_size_at(7), Some(18.0), "{label}: row 8 is stored 18px");
        assert!(sh.auto_row_heights.contains(&7), "{label}: row 8 is auto height");

        assert_eq!(sh.rows.size(8), 20.0, "{label}: unmentioned row 9 inherits 20px");
        pos10_results.push(sh.rows.pos(10));
    }
    assert_eq!(pos10_results[0], pos10_results[1], "buffered and streaming row offsets must match");
    // 6 rows at 20px + 4 rows (r=5..=8) at 18px = 120 + 72 = 192px.
    assert_eq!(pos10_results[0], 192.0);

    // Explicit `<sheetFormatPr defaultRowHeight="15"/>` with uncustom `ht="15"` keeps 20px default
    // and delta-saves cleanly; omitted `<sheetFormatPr>` keeps DEFAULT_ROW_H (18px).
    {
        let xml_clean_15 = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                r#"<sheetFormatPr defaultRowHeight="15"/>"#,
                r#"<sheetData><row r="1" ht="15"><c r="A1"><v>1</v></c></row>{pad}</sheetData></worksheet>"#,
            ),
            pad = pad,
        );
        let (_dir, path, _) = write_single_sheet_xlsx(&xml_clean_15);
        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(wb.sheets[0].rows.default_size(), 20.0);
        assert_eq!(wb.sheets[0].rows.custom_size_at(0), None);
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(receipt.used_cell_delta);
        let (back, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete(), "{:?}", diag2.problems);
        assert_eq!(back.sheets[0].rows.default_size(), 20.0);
        assert_eq!(back.sheets[0].value(0, 0), Value::Number(42.0));
    }
    {
        let xml_omitted = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
                r#"<sheetData><row r="1" ht="15"><c r="A1"><v>1</v></c></row>{pad}</sheetData></worksheet>"#,
            ),
            pad = pad,
        );
        let (_dir, path, _) = write_single_sheet_xlsx(&xml_omitted);
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert_eq!(wb.sheets[0].rows.default_size(), DEFAULT_ROW_H);
        assert_eq!(wb.sheets[0].rows.custom_size_at(0), None);
    }
}
