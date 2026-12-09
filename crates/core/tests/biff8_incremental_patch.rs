//! Phase 2 pure-Rust BIFF8 incremental container patcher integration tests.
//!
//! Verifies end-to-end pure-Rust in-place `.xls` patching (with Office COM disabled) on real
//! Excel/WPS fixtures across:
//! - Formula edits (standalone, cross-sheet `EXTERNSHEET` append, `_xlfn.*` `NAME` + AddIn
//!   `SUPBOOK` append, text-cached `FORMULA + STRING`, and `SHRFMLA` slave detach / master split);
//! - Cell style edits (`FONT`/`FORMAT`/`XF` append, `XFCRC` update, WPS `/ETExtData` XF sync,
//!   untouched sibling streams preserved byte-for-byte, consecutive Save #1 -> Save #2);
//! - Row heights/hidden, column widths/hidden, merged cells, freeze panes, zoom scale, and
//!   existing cell note text edits (with zero `MSODRAWING`/`OBJ` anchor mutations);
//! - Combined whole-row `InsertRows` + formula + style + layout edit in a single save;
//! - Strict fail-closed guards (grid bounds, protected sheets, pivot `SXVIEW` regions, note
//!   add/delete, modern-only dynamic-array formulas, unsupported objects) leaving original SHA-256
//!   100% untouched.

use sha2::{Digest, Sha256};
use sheetcore::{
    model::{Cell, CellRef, Sheet, Value},
    notes::Note,
    structural::{Structural, apply_structural_wb},
    style::CellStyle,
    xlsx,
};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

const FIXTURE_METADATA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/office-compat/metadata.xls"
);
const FIXTURE_INVOICE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/xls-m0/wps_invoice_ledger.xls"
);
const FIXTURE_RECON: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/xls-m0/wps_recon_attendance.xls"
);
const FIXTURE_REAL_EXCEL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/real_excel.xls"
);

fn sha256_file(path: &Path) -> [u8; 32] {
    let bytes = std::fs::read(path).expect("read file for sha256");
    Sha256::digest(&bytes).into()
}

fn read_cfb_streams(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut cf = cfb::open(path).expect("open CFB");
    let paths: Vec<std::path::PathBuf> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_path_buf())
        .collect();
    let mut out = BTreeMap::new();
    for p in paths {
        let mut buf = Vec::new();
        cf.open_stream(&p).unwrap().read_to_end(&mut buf).unwrap();
        out.insert(p.to_string_lossy().into_owned(), buf);
    }
    out
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open CFB");
    let part = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    let mut buf = Vec::new();
    cf.open_stream(part).unwrap().read_to_end(&mut buf).unwrap();
    buf
}

fn globals_xf_count_and_xfcrc(stream: &[u8]) -> (usize, Option<(u16, u32)>) {
    let mut pos = 0usize;
    let mut xfs = 0usize;
    let mut xfcrc = None;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        let body = &stream[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if id == 0x000A {
            break;
        }
        if id == 0x00E0 {
            xfs += 1;
        } else if id == 0x087C && body.len() == 20 {
            let cxfs = u16::from_le_bytes([body[14], body[15]]);
            let crc = u32::from_le_bytes(body[16..20].try_into().unwrap());
            xfcrc = Some((cxfs, crc));
        }
    }
    (xfs, xfcrc)
}

fn etextdata_xf_count(path: &Path) -> Option<usize> {
    let mut cf = cfb::open(path).ok()?;
    let et_path = cf
        .walk()
        .find(|e| e.is_stream() && e.name().eq_ignore_ascii_case("ETExtData"))?
        .path()
        .to_path_buf();
    let mut buf = Vec::new();
    cf.open_stream(&et_path).ok()?.read_to_end(&mut buf).ok()?;
    let mut pos = 0usize;
    while pos + 4 <= buf.len() {
        let id = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]));
        let body = &buf[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if id == 0x0FFB && body.len() >= 6 {
            return Some(usize::from(u16::from_le_bytes([body[4], body[5]])));
        }
    }
    None
}

fn extract_sheet_records_by_tag(stream: &[u8], sheet_idx: usize, tag: u16) -> Vec<Vec<u8>> {
    let mut bounds = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[pos], stream[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[pos + 2], stream[pos + 3]]));
        let body = &stream[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if id == 0x000A {
            break;
        }
        if id == 0x0085 && body.len() >= 6 && body[5] == 0 {
            bounds.push(u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize);
        }
    }
    let mut sp = bounds[sheet_idx];
    let mut depth = 0usize;
    let mut out = Vec::new();
    while sp + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[sp], stream[sp + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[sp + 2], stream[sp + 3]]));
        let body = &stream[sp + 4..sp + 4 + len];
        sp += 4 + len;
        if id == 0x0809 {
            depth += 1;
        }
        if depth == 1 && id == tag {
            out.push(body.to_vec());
        }
        if id == 0x000A {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
    }
    out
}

#[test]
fn formula_edits_shrfmla_master_slave_split_cross_sheet_and_xlfn_roundtrip() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invoice_formulas.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    // Capture original SHRFMLA slave formulas F7..F12 before any edits.
    let orig_f7_to_f12: Vec<Option<String>> = (6..=11u32)
        .map(|r| {
            wb.sheets[0]
                .get(r, 5)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
        })
        .collect();
    assert!(
        orig_f7_to_f12.iter().all(|f| f.is_some()),
        "expected SHRFMLA slave formulas at F7..F12"
    );

    // Save #1:
    // - Edit SHRFMLA slave F6 (5, 5) to use Excel 2007+ `_xlfn.IFERROR`
    // - Add a cross-sheet formula referencing `辅助参数`
    // - Add a formula with a cached text result (`FORMULA` + `STRING`)
    let aux_sheet_name = wb.sheets.last().unwrap().name.clone();
    wb.sheets[0].set(
        5,
        5,
        Cell {
            value: Value::Number(0.0),
            formula: Some("=IFERROR(D6*E6,0)".into()),
        },
    );
    wb.sheets[0].set(
        45,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: Some(format!("=SUM('{aux_sheet_name}'!A1:A5)").into()),
        },
    );
    wb.sheets[0].set(
        45,
        1,
        Cell {
            value: Value::Text("已开票-Phase2文本缓存验证".into()),
            formula: Some("=IF(D5>0,\"已开票-Phase2文本缓存验证\",\"\")".into()),
        },
    );
    let receipt1 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #1 (slave _xlfn + cross-sheet + STRING formula) must succeed");
    receipt1.apply_to(&mut wb);

    let re1 = xlsx::load(&path).unwrap();
    assert_eq!(
        re1.sheets[0]
            .get(5, 5)
            .and_then(|c| c.formula.as_deref().map(str::to_owned))
            .as_deref(),
        Some("=IFERROR(D6*E6,0)")
    );
    assert!(
        re1.sheets[0]
            .get(45, 0)
            .and_then(|c| c.formula.as_deref().map(str::to_owned))
            .is_some_and(|f| f.contains(&aux_sheet_name) && f.contains("SUM"))
    );
    assert_eq!(
        re1.sheets[0].value(45, 1),
        Value::Text("已开票-Phase2文本缓存验证".into())
    );
    assert_eq!(
        re1.sheets[0]
            .get(45, 1)
            .and_then(|c| c.formula.as_deref().map(str::to_owned))
            .as_deref(),
        Some("=IF(D5>0,\"已开票-Phase2文本缓存验证\",\"\")")
    );
    // Sibling slaves F7..F12 remain untouched!
    let after1_f7_to_f12: Vec<Option<String>> = (6..=11u32)
        .map(|r| {
            re1.sheets[0]
                .get(r, 5)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
        })
        .collect();
    assert_eq!(after1_f7_to_f12, orig_f7_to_f12);

    // Save #2: Edit SHRFMLA master host F5 (4, 5) + clear FORMULA+STRING at I43 (42, 8).
    // Every remaining SHRFMLA slave F7..F42 must be materialized cleanly with zero broken formulas!
    let mut wb2 = re1;
    wb2.sheets[0].set(
        4,
        5,
        Cell {
            value: Value::Number(123.45),
            formula: Some("=ROUND(D5*E5*1.13,2)".into()),
        },
    );
    wb2.sheets[0].remove(42, 8);
    xlsx::save_atomic_with_receipt(&path, &wb2)
        .expect("Save #2 (SHRFMLA master split + formula clear) must succeed");

    let re2 = xlsx::load(&path).unwrap();
    assert_eq!(
        re2.sheets[0]
            .get(4, 5)
            .and_then(|c| c.formula.as_deref().map(str::to_owned))
            .as_deref(),
        Some("=ROUND(D5*E5*1.13,2)")
    );
    assert!(re2.sheets[0].get(42, 8).is_none());
    let after2_f7_to_f12: Vec<Option<String>> = (6..=11u32)
        .map(|r| {
            re2.sheets[0]
                .get(r, 5)
                .and_then(|c| c.formula.as_deref().map(str::to_owned))
        })
        .collect();
    assert_eq!(
        after2_f7_to_f12, orig_f7_to_f12,
        "SHRFMLA master split must materialize all sibling slaves losslessly"
    );
}

#[test]
fn style_edits_append_xfs_sync_xfcrc_and_etextdata_preserve_streams_and_save_twice() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invoice_styles.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();

    let orig_streams = read_cfb_streams(&path);
    let (orig_xfs, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&path));
    assert_eq!(etextdata_xf_count(&path), Some(orig_xfs));

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    let mut rich_st = CellStyle {
        bold: true,
        italic: true,
        underline: true,
        size: 14.0,
        color: [255, 0, 0],
        fill: Some([255, 255, 0]),
        halign: 2,
        valign: 2,
        wrap: true,
        format: "#,##0.000".into(),
        ..Default::default()
    };
    rich_st.set_all_borders(1, [0, 0, 255]);
    let sid = wb.styles.intern(rich_st);

    // Apply style across existing LABELSST (4, 8), MULRK (4, 3), FORMULA (4, 5), and empty cell (45, 2).
    wb.sheets[0].set_style(4, 8, sid);
    wb.sheets[0].set_style(4, 3, sid);
    wb.sheets[0].set_style(4, 5, sid);
    wb.sheets[0].set_style(45, 2, sid);

    let receipt1 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #1 with new style XF append + ETExtData sync must succeed");
    receipt1.apply_to(&mut wb);

    let (xfs1, xfcrc1) = globals_xf_count_and_xfcrc(&read_workbook_stream(&path));
    assert_eq!(xfs1, orig_xfs + 1, "should append exactly 1 shared XF for identical style");
    assert_eq!(etextdata_xf_count(&path), Some(xfs1), "ETExtData XF count must sync with Globals");
    if let Some((cxfs, _)) = xfcrc1 {
        assert_eq!(usize::from(cxfs), xfs1, "XFCRC cxfs must match new XF count");
    }

    // Untouched CFB streams (PivotCaches /_SX_DB_CUR/*, summary info, etc.) must be byte-identical!
    let streams1 = read_cfb_streams(&path);
    for (k, orig_v) in &orig_streams {
        let lower = k.to_ascii_lowercase();
        if lower != "/workbook" && lower != "/book" && lower != "/etextdata" {
            assert_eq!(
                streams1.get(k).map(Vec::as_slice),
                Some(orig_v.as_slice()),
                "untouched CFB stream {k} must stay byte-for-byte identical"
            );
        }
    }

    // Reopen and verify every edited cell style roundtripped cleanly.
    let re1 = xlsx::load(&path).unwrap();
    for (r, c) in [(4, 8), (4, 3), (4, 5), (45, 2)] {
        let st = re1.styles.get(re1.sheets[0].style_of(r, c));
        assert!(st.bold && st.italic && st.underline && st.wrap, "({r},{c}) flags");
        assert!((st.size - 14.0).abs() < 0.01, "({r},{c}) size={}", st.size);
        assert_eq!(st.color, [255, 0, 0], "({r},{c}) color");
        assert_eq!(st.fill, Some([255, 255, 0]), "({r},{c}) fill");
        assert_eq!(st.halign, 2);
        assert_eq!(st.valign, 2);
        assert_eq!(st.format, "#,##0.000");
        assert!(st.border.iter().all(|b| b.style == 1 && b.color == [0, 0, 255]));
    }

    // Save #2 on the SAME in-memory workbook (tests ETExtData validation + palette quantization
    // idempotency + consecutive save with another new style).
    let st2 = CellStyle {
        bold: true,
        fill: Some([123, 45, 67]), // non-palette RGB mapped to nearest 56-color slot
        ..Default::default()
    };
    let sid2 = wb.styles.intern(st2);
    wb.sheets[0].set_style(45, 3, sid2);
    wb.sheets[0].set(
        45,
        3,
        Cell {
            value: Value::Text("二次连续保存样式单元格".into()),
            formula: None,
        },
    );
    xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #2 after ETExtData XF extension must succeed");
    let (xfs2, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&path));
    assert_eq!(xfs2, xfs1 + 1);
    assert_eq!(etextdata_xf_count(&path), Some(xfs2));
    let re2 = xlsx::load(&path).unwrap();
    assert_eq!(
        re2.sheets[0].value(45, 3),
        Value::Text("二次连续保存样式单元格".into())
    );
    assert!(re2.styles.get(re2.sheets[0].style_of(45, 3)).bold);
    assert!(re2.styles.get(re2.sheets[0].style_of(45, 3)).fill.is_some());
}

#[test]
fn layout_merges_freeze_zoom_and_existing_note_text_roundtrip() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata_layout_notes.xls");
    std::fs::copy(FIXTURE_METADATA, &path).unwrap();

    let orig_stream = read_workbook_stream(&path);
    let orig_drawings = extract_sheet_records_by_tag(&orig_stream, 0, 0x00EC);
    let orig_objs = extract_sheet_records_by_tag(&orig_stream, 0, 0x005D);

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    let note_key = *wb.sheets[0]
        .notes
        .keys()
        .next()
        .expect("metadata.xls sheet 0 has an existing note");
    let orig_author = wb.sheets[0].notes.get(&note_key).unwrap().author.clone();

    // Save #1: row height/hidden, col width/hidden, merges, freeze, zoom, existing note text edit.
    wb.sheets[0].rows.set(2, 38.0);
    wb.sheets[0].rows.set(30, 42.0);
    wb.sheets[0].hidden_rows_user.insert_range(4, 4);
    wb.sheets[0].cols.set(0, 150.0);
    wb.sheets[0].hidden_cols.insert_range(3, 3);
    wb.sheets[0].merges.push((15, 0, 16, 2));
    wb.sheets[0].freeze = Some((2, 1));
    wb.sheets[0].zoom_scale = 85;
    wb.sheets[0].notes.get_mut(&note_key).unwrap().text =
        "已通过Phase2纯Rust原包增量更新批注-含中文与数字2026".into();

    let receipt1 = xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("Save #1 layout + merges + freeze + zoom + note text must succeed");
    receipt1.apply_to(&mut wb);

    // MSODRAWING and OBJ records must remain 100% byte-for-byte untouched!
    let stream1 = read_workbook_stream(&path);
    assert_eq!(extract_sheet_records_by_tag(&stream1, 0, 0x00EC), orig_drawings);
    assert_eq!(extract_sheet_records_by_tag(&stream1, 0, 0x005D), orig_objs);

    let re1 = xlsx::load(&path).unwrap();
    let s1 = &re1.sheets[0];
    assert!((s1.rows.size(2) - 38.0).abs() <= 1.5);
    assert!((s1.rows.size(30) - 42.0).abs() <= 1.5);
    assert!(s1.hidden_rows.contains(&4) || s1.hidden_rows_user.contains(&4));
    assert!((s1.cols.size(0) - 150.0).abs() <= 1.5);
    assert!(s1.hidden_cols.contains(&3));
    assert!(s1.merges.contains(&(15, 0, 16, 2)));
    assert_eq!(s1.freeze, Some((2, 1)));
    assert_eq!(s1.zoom_scale, 85);
    let n1 = s1.notes.get(&note_key).expect("note survives");
    assert_eq!(n1.author, orig_author);
    assert_eq!(n1.text, "已通过Phase2纯Rust原包增量更新批注-含中文与数字2026");

    // Save #2: unfreeze, reset zoom to 100, remove merge, unhide row/col, edit note again.
    let mut wb2 = re1;
    wb2.sheets[0].freeze = None;
    wb2.sheets[0].zoom_scale = 100;
    wb2.sheets[0].merges.retain(|&m| m != (15, 0, 16, 2));
    wb2.sheets[0].hidden_rows.remove(&4);
    wb2.sheets[0].hidden_rows_user.remove(&4);
    wb2.sheets[0].hidden_cols.remove(&3);
    wb2.sheets[0].notes.get_mut(&note_key).unwrap().text =
        "Line 1: ASCII\nLine 2: 二次更新批注".into();
    xlsx::save_atomic_with_receipt(&path, &wb2)
        .expect("Save #2 unfreeze/zoom=100/merge remove/note edit must succeed");

    let re2 = xlsx::load(&path).unwrap();
    let s2 = &re2.sheets[0];
    assert_eq!(s2.freeze, None);
    assert_eq!(s2.zoom_scale, 100);
    assert!(!s2.merges.contains(&(15, 0, 16, 2)));
    assert!(!s2.hidden_rows.contains(&4) && !s2.hidden_rows_user.contains(&4));
    assert!(!s2.hidden_cols.contains(&3));
    assert_eq!(
        s2.notes.get(&note_key).unwrap().text,
        "Line 1: ASCII\nLine 2: 二次更新批注"
    );

    // Also verify freeze + zoom + col width on real_excel.xls!
    let ex_path = dir.path().join("real_excel_layout.xls");
    std::fs::copy(FIXTURE_REAL_EXCEL, &ex_path).unwrap();
    let (mut ex_wb, _) = xlsx::load_diag(&ex_path).unwrap();
    ex_wb.sheets[0].freeze = Some((1, 0));
    ex_wb.sheets[0].zoom_scale = 120;
    ex_wb.sheets[0].cols.set(1, 160.0);
    xlsx::save_atomic_with_receipt(&ex_path, &ex_wb)
        .expect("real_excel.xls layout/freeze/zoom save must succeed");
    let ex_re = xlsx::load(&ex_path).unwrap();
    assert_eq!(ex_re.sheets[0].freeze, Some((1, 0)));
    assert_eq!(ex_re.sheets[0].zoom_scale, 120);
    assert!((ex_re.sheets[0].cols.size(1) - 160.0).abs() <= 1.5);
}

#[test]
fn combined_insert_rows_with_formula_style_and_layout_in_one_save() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invoice_combined.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();

    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    let old_row8_a = wb.sheets[0].value(8, 0);

    // Structural row insert at row 8 (+2 rows); `apply_structural_wb` records `BiffRowOp` automatically.
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 8, n: 2 });
    assert_eq!(wb.biff8_row_ops.len(), 1);

    // Combined Phase 2 edits in the SAME save:
    // - Inserted row 8: text + numbers + `_xlfn.IFERROR` formula + new bold/green-fill/numfmt style
    // - Existing row 4: new bold/red-font style
    // - Row 8 custom height 34.0px
    let ins_style_id = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([204, 255, 204]),
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let hdr_style_id = wb.styles.intern(CellStyle {
        bold: true,
        color: [255, 0, 0],
        ..Default::default()
    });
    wb.sheets[0].set(
        8,
        0,
        Cell {
            value: Value::Text("新增组合行".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        8,
        3,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );
    wb.sheets[0].set(
        8,
        4,
        Cell {
            value: Value::Number(25.5),
            formula: None,
        },
    );
    wb.sheets[0].set(
        8,
        5,
        Cell {
            value: Value::Number(255.0),
            formula: Some("=IFERROR(D9*E9,0)".into()),
        },
    );
    wb.sheets[0].set_style(8, 5, ins_style_id);
    wb.sheets[0].set_style(4, 0, hdr_style_id);
    wb.sheets[0].rows.set(8, 34.0);

    xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("combined InsertRows + _xlfn formula + style + row height save must succeed");

    let re = xlsx::load(&path).unwrap();
    assert_eq!(re.sheets[0].value(10, 0), old_row8_a, "old row 8 shifted to row 10");
    assert_eq!(re.sheets[0].value(8, 0), Value::Text("新增组合行".into()));
    assert_eq!(
        re.sheets[0]
            .get(8, 5)
            .and_then(|c| c.formula.as_deref().map(str::to_owned))
            .as_deref(),
        Some("=IFERROR(D9*E9,0)")
    );
    let st_ins = re.styles.get(re.sheets[0].style_of(8, 5));
    assert!(st_ins.bold && st_ins.fill == Some([204, 255, 204]) && st_ins.format == "#,##0.00");
    let st_hdr = re.styles.get(re.sheets[0].style_of(4, 0));
    assert!(st_hdr.bold && st_hdr.color == [255, 0, 0]);
    assert!((re.sheets[0].rows.size(8) - 34.0).abs() <= 1.5);
}

#[test]
fn fail_closed_guards_leave_original_sha256_unchanged() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Metadata fixture: grid overflow, adding/deleting note, adding sheet, sparkline, modern formula
    let meta = dir.path().join("meta_guard.xls");
    std::fs::copy(FIXTURE_METADATA, &meta).unwrap();
    let orig_meta_hash = sha256_file(&meta);
    let (meta_base, _) = xlsx::load_diag(&meta).unwrap();

    // 1a. > 65536 rows / > 256 cols (cell, row height, col width, merge)
    for (label, mutate) in [
        (
            "row 65536 cell",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].set(
                    65_536,
                    0,
                    Cell {
                        value: Value::Number(1.0),
                        formula: None,
                    },
                );
            }) as Box<dyn Fn(&mut sheetcore::model::Workbook)>,
        ),
        (
            "col 256 cell",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].set(
                    0,
                    256,
                    Cell {
                        value: Value::Number(1.0),
                        formula: None,
                    },
                );
            }),
        ),
        (
            "row 65536 height",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].rows.set(65_536, 30.0);
            }),
        ),
        (
            "col 256 width",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].cols.set(256, 120.0);
            }),
        ),
        (
            "add new note",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].notes.insert(
                    CellRef::new(10, 5),
                    Note {
                        r: 10,
                        c: 5,
                        author: "Tester".into(),
                        text: "新增批注".into(),
                    },
                );
            }),
        ),
        (
            "delete existing note",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].notes.clear();
            }),
        ),
        (
            "add new sheet",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets.push(Sheet::new("ExtraSheet"));
            }),
        ),
        (
            "modern LAMBDA formula",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].set(
                    10,
                    0,
                    Cell {
                        value: Value::Number(6.0),
                        formula: Some("=LAMBDA(x,x+1)(5)".into()),
                    },
                );
            }),
        ),
        (
            "modern spill A1# formula",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].set(
                    10,
                    0,
                    Cell {
                        value: Value::Number(1.0),
                        formula: Some("=SUM(A1#)".into()),
                    },
                );
            }),
        ),
        (
            "modern encryption",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.encryption = Some(sheetcore::crypto::EncryptionSettings::new("secret"));
            }),
        ),
    ] {
        let mut wb = meta_base.clone();
        mutate(&mut wb);
        assert!(
            xlsx::save_atomic_with_receipt(&meta, &wb).is_err(),
            "guard `{label}` MUST fail closed"
        );
        assert_eq!(
            sha256_file(&meta),
            orig_meta_hash,
            "guard `{label}` must leave original SHA-256 unchanged"
        );
    }

    // 2. PivotTable SXVIEW destination region edit guard on wps_invoice_ledger.xls!
    let inv = dir.path().join("inv_pivot_guard.xls");
    std::fs::copy(FIXTURE_INVOICE, &inv).unwrap();
    let orig_inv_hash = sha256_file(&inv);
    let (inv_base, _) = xlsx::load_diag(&inv).unwrap();
    // Find the sheet hosting SXVIEW (sheet 1: 汇总透视, rect (14..=20, 0..=1)).
    let pivot_sheet_idx = inv_base
        .sheets
        .iter()
        .position(|s| s.name.contains("透视") || s.name.contains("汇总"))
        .unwrap_or(1);
    let mut wb_piv = inv_base.clone();
    wb_piv.sheets[pivot_sheet_idx].set(
        15,
        0,
        Cell {
            value: Value::Text("禁止改写透视表区域".into()),
            formula: None,
        },
    );
    let piv_err = xlsx::save_atomic_with_receipt(&inv, &wb_piv)
        .expect_err("editing inside SXVIEW pivot destination MUST fail closed");
    assert!(
        format!("{piv_err:#}").contains("透视表"),
        "expected pivot guard error, got: {piv_err:#}"
    );
    assert_eq!(sha256_file(&inv), orig_inv_hash);

    // 3. Protected sheet guards (style / row height / col width / merge on protected 考勤表).
    let recon = dir.path().join("recon_prot_guard.xls");
    std::fs::copy(FIXTURE_RECON, &recon).unwrap();
    let orig_recon_hash = sha256_file(&recon);
    let (recon_base, _) = xlsx::load_diag(&recon).unwrap();
    for (label, mutate) in [
        (
            "protected style edit",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                let s = w.styles.intern(CellStyle {
                    bold: true,
                    ..Default::default()
                });
                w.sheets[1].set_style(3, 3, s);
            }) as Box<dyn Fn(&mut sheetcore::model::Workbook)>,
        ),
        (
            "protected row height edit",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[1].rows.set(3, 40.0);
            }),
        ),
        (
            "protected col width edit",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[1].cols.set(3, 140.0);
            }),
        ),
        (
            "protected merge edit",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[1].merges.push((3, 3, 3, 4));
            }),
        ),
    ] {
        let mut wb = recon_base.clone();
        mutate(&mut wb);
        let err = xlsx::save_atomic_with_receipt(&recon, &wb)
            .expect_err(&format!("guard `{label}` MUST fail closed"));
        assert!(
            format!("{err:#}").contains("保护"),
            "guard `{label}` expected protection error, got: {err:#}"
        );
        assert_eq!(
            sha256_file(&recon),
            orig_recon_hash,
            "guard `{label}` must leave original SHA-256 unchanged"
        );
    }
}
