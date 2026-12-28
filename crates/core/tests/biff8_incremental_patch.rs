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
//!   bounds and protected metadata, modern-only dynamic-array formulas, unsupported objects) leaving original SHA-256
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
        out.insert(p.to_string_lossy().replace('\\', "/"), buf);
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
fn biff8_manual_range_overflow_is_refused_but_structural_pinning_survives_resaves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("range_edges.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    let formula = |text: &str| Cell {
        value: Value::Number(0.0),
        formula: Some(text.into()),
    };
    wb.sheets[0].set(45, 1, formula("=ROWS(A2:A65536)"));
    wb.sheets[0].set(45, 2, formula("=COLUMNS(B2:IV2)"));
    wb.sheets[0].set(45, 3, formula("=ROWS(A2:A500)"));
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap();

    let original = sha256_file(&path);
    for (col, text) in [(1, "=ROWS(A2:A65537)"), (2, "=COLUMNS(B2:IW2)")] {
        let mut edited = xlsx::load(&path).unwrap();
        edited.sheets[0].set(45, col, formula(text));
        assert!(xlsx::save_atomic_with_receipt(&path, &edited).is_err(), "{text}");
        assert_eq!(sha256_file(&path), original);
    }

    let mut wb = xlsx::load(&path).unwrap();
    let op = Structural::InsertRows { at: 40, n: 1 };
    apply_structural_wb(&mut wb, 0, &op);
    let check = |book: &sheetcore::Workbook| {
        let sh = book.sheet(0);
        assert!(sh.get(46, 1).unwrap().formula.as_deref().unwrap().contains("A65536"));
        assert!(sh.get(46, 3).unwrap().formula.as_deref().unwrap().contains("A501"));
    };
    check(&wb);
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    wb.sheets[0].set(40, 0, Cell { value: Value::Number(72.0), formula: None });
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    check(&xlsx::load(&path).unwrap());
    let saved = sha256_file(&path);
    wb.sheets[0].set(46, 1, formula("=ROWS(A2:A65537)"));
    assert!(xlsx::save_atomic_with_receipt(&path, &wb).is_err());
    assert_eq!(sha256_file(&path), saved);

    // The grid boundary belongs to the original BIFF8 container only.
    let mut standard = sheetcore::Workbook::new_blank();
    standard.sheets[0].set(45, 1, formula("=ROWS(A2:A65536)"));
    apply_structural_wb(&mut standard, 0, &op);
    assert!(standard.sheets[0].get(46, 1).unwrap().formula.as_deref().unwrap().contains("A65537"));
}

#[test]
fn biff8_pattern_fills_roundtrip_fresh_and_incremental_without_xf_growth() {
    use sheetcore::style_ext::{PATTERN_STYLES, SimpleFillPattern};

    let dir = tempfile::tempdir().unwrap();
    let fresh = dir.path().join("patterns.xls");
    let mut wb = sheetcore::Workbook::new_blank();
    for (i, &(name, _, _, _)) in PATTERN_STYLES.iter().enumerate() {
        let sid = wb.styles.intern(CellStyle {
            fill: (i % 2 == 0).then_some([255, 255, 0]),
            fill_pattern: Some(SimpleFillPattern {
                kind: SimpleFillPattern::from_ooxml_name(name),
                fg: [231, 37, 11],
            }),
            ..Default::default()
        });
        wb.sheets[0].set(i as u32, 0, Cell { value: Value::Number(1.0), formula: None });
        wb.sheets[0].set_style(i as u32, 0, sid);
    }
    xlsx::save(&fresh, &wb).unwrap();
    let reopened = xlsx::load(&fresh).unwrap();
    for (i, &(name, _, _, _)) in PATTERN_STYLES.iter().enumerate() {
        let sid = reopened.sheet(0).style_of(i as u32, 0);
        let pattern = reopened.styles.effective_pattern_of(sid).unwrap();
        assert_eq!(pattern.kind, name);
        assert_eq!(pattern.fg, Some([231, 37, 11]));
        assert_eq!(pattern.bg, (i % 2 == 0).then_some([255, 255, 0]));
    }

    let path = dir.path().join("wps_patterns.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    for (col, fg, bg) in [
        (3, [255, 0, 0], Some([255, 255, 0])),
        (4, [0, 0, 0], None),
        (5, [254, 1, 1], Some([254, 254, 1])),
    ] {
        let mut style = wb.styles.get(wb.sheet(0).style_of(4, col)).clone();
        style.fill = bg;
        style.fill_pattern = Some(SimpleFillPattern {
            kind: SimpleFillPattern::from_ooxml_name("lightUp"),
            fg,
        });
        let sid = wb.styles.intern(style);
        wb.sheets[0].set_style(4, col, sid);
    }
    let mut prior_xfs = None;
    for n in 1..=2 {
        wb.sheets[0].set(45, 1, Cell { value: Value::Number(n as f64), formula: None });
        xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
        let count = globals_xf_count_and_xfcrc(&read_workbook_stream(&path)).0;
        assert_eq!(etextdata_xf_count(&path), Some(count));
        if let Some(prior) = prior_xfs {
            assert_eq!(count, prior, "resaving the same palette projection added XFs");
        }
        prior_xfs = Some(count);
        let re = xlsx::load(&path).unwrap();
        assert_eq!(re.sheet(0).value(45, 1), Value::Number(n as f64));
        for (col, want_fg, want_bg) in [
            (3, [255, 0, 0], Some([255, 255, 0])),
            (4, [0, 0, 0], None),
            (5, [254, 1, 1], Some([254, 254, 1])),
        ] {
            let sid = re.sheet(0).style_of(4, col);
            let pattern = re.styles.effective_pattern_of(sid).unwrap();
            assert_eq!(pattern.kind, "lightUp");
            assert_eq!(pattern.fg, Some(want_fg));
            assert_eq!(pattern.bg, want_bg);
        }
    }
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

fn insert_reports_and_thread(
    wb: &mut sheetcore::model::Workbook,
) -> (CellRef, sheetcore::notes::ThreadedComment) {
    use sheetcore::notes::{ThreadEntry, ThreadedComment, new_ooxml_guid};
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled};
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    let mut source = Sheet::new("销售数据");
    for (r, header) in ["地区", "东", "西", "东"].iter().enumerate() {
        source.set(
            r as u32,
            0,
            Cell {
                value: Value::Text((*header).into()),
                formula: None,
            },
        );
        source.set(
            r as u32,
            1,
            Cell {
                value: if r == 0 {
                    Value::Text("金额".into())
                } else {
                    Value::Number(r as f64)
                },
                formula: None,
            },
        );
    }
    assert!(sheetcore::sheet_ops::insert_sheet(wb, 0, source));
    assert!(sheetcore::sheet_ops::insert_sheet(
        wb,
        1,
        Sheet::new("透视报表")
    ));
    for top in [2, 22] {
        let spec = PivotSpec2 {
            source: (0, 0, 3, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            format!("报表{top}"),
            "销售数据".into(),
            Some(wb.sheets[0].identity),
            1,
            (top, 0),
            spec,
        );
        model.ensure_ext_synced();
        let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
        model.rect = write_table_styled(
            &mut wb.sheets[1],
            &mut wb.styles,
            model.anchor,
            &computed,
            &model,
        );
        model.last_meta = computed.meta;
        wb.pivots.push(model);
    }
    let key = CellRef::new(1, 6);
    let topic = ThreadedComment {
        r: 1,
        c: 6,
        resolved: true,
        entries: ["先核对", "已确认"]
            .into_iter()
            .enumerate()
            .map(|(i, t)| ThreadEntry {
                id: new_ooxml_guid(),
                author: format!("同事{i}"),
                timestamp: "2026-12-17T00:00:00Z".into(),
                text: t.into(),
            })
            .collect(),
    };
    wb.sheets[1].threads.insert(key, topic.clone());
    wb.sheets[1].threads_dirty = true;
    (key, topic)
}

#[test]
fn biff8_wps_foreign_cache_survives_report_insert_refresh_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("foreign.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let orig = read_cfb_streams(&path);
    let foreign = &orig["/_SX_DB_CUR/0001"];
    let mut wb = xlsx::load(&path).unwrap();
    let previous: Vec<_> = wb.sheets.iter().map(|s| (s.name.clone(), s.visibility())).collect();
    let (key, _) = insert_reports_and_thread(&mut wb);
    for i in 0..3 {
        if i == 1 {
            wb.sheets[1].threads.get_mut(&key).unwrap().resolved = false;
            wb.sheets[1].threads_dirty = true;
        }
        if i == 2 {
            wb.pivots.clear();
            wb.sheets[1].threads.clear();
            wb.sheets[1].threads_dirty = true;
        }
        xlsx::save_atomic(&path, &wb).unwrap();
        wb = xlsx::load(&path).unwrap();
        assert_eq!(wb.pivots.len(), if i < 2 { 2 } else { 0 });
        assert_eq!(wb.sheets.len(), previous.len() + 2);
        for (sh, (name, visible)) in wb.sheets[2..].iter().zip(&previous) {
            assert_eq!((&sh.name, sh.visibility()), (name, *visible));
        }
        let streams = read_cfb_streams(&path);
        assert_eq!(&streams["/_SX_DB_CUR/0001"], foreign);
        assert_eq!(streams.keys().filter(|k| k.contains("_SX_DB_CUR/")).count(), wb.pivots.len() + 1);
        assert!(streams.contains_key("/ETExtData"));
    }
}

#[test]
fn biff8_native_fresh_reports_and_comments_survive_second_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reports.xls");

    let mut wb = sheetcore::model::Workbook::new_blank();
    wb.sheets.clear();
    let (key, topic) = insert_reports_and_thread(&mut wb);

    let mut unsupported = wb.clone();
    unsupported.sheets[0].foreign_anchors.push(sheetcore::textbox::ForeignAnchor {
        edit_as: sheetcore::textbox::AnchorEditAs::TwoCell,
        is_one_cell: false,
        from: (1, 0, 2, 0),
        to: Some((3, 0, 4, 0)),
    });
    assert!(xlsx::save_atomic(&path, &unsupported).is_err());
    assert!(!path.exists());

    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    wb.path = Some(path.clone());
    receipt.apply_to(&mut wb);
    assert!(wb.biff8_source.is_some());
    wb.sheets[1].threads.get_mut(&key).unwrap().resolved = false;
    wb.sheets[1].threads_dirty = true;
    wb.sheets[0].set(
        5,
        1,
        Cell {
            formula: None,
            value: Value::Number(123.),
        },
    );
    xlsx::save_atomic(&path, &wb).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.pivots.len(), 2);
    assert_eq!(reopened.sheets[0].value(5, 1), Value::Number(123.));
    assert!(!reopened.sheets[1].threads[&key].resolved);
    assert_eq!(reopened.sheets[1].threads[&key].entries, topic.entries);
    let mut tampered = cfb::open_rw(&path).unwrap();
    let mut stream = tampered.open_stream("/CELLAN.BIFF8").unwrap();
    std::io::Write::write_all(&mut stream, b"broken").unwrap();
    drop(stream);
    drop(tampered);
    let sha = sha256_file(&path);
    let (recovered, diag) = xlsx::load_diag(&path).unwrap();
    assert!(diag.has_fatal() && recovered.load_incomplete && recovered.biff8_source.is_none());
    assert!(recovered.pivots.is_empty() && recovered.sheets[1].threads.is_empty());
    assert!(recovered.sheets[1].notes.contains_key(&key));
    assert_eq!(recovered.sheets[0].value(5, 1), Value::Number(123.));
    assert!(xlsx::save_atomic(&path, &recovered).is_err());
    assert_eq!(sha256_file(&path), sha);
}

#[test]
fn biff8_clean_xls_can_add_discussion_without_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("simple.xls");
    let wb = sheetcore::model::Workbook::new_blank();
    xlsx::save_atomic(&path, &wb).unwrap();
    let mut edit = xlsx::load(&path).unwrap();
    let key = CellRef::new(0, 0);
    let thread = sheetcore::notes::ThreadedComment {
        r: 0,
        c: 0,
        resolved: false,
        entries: vec![sheetcore::notes::ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(),
            author: "作者".into(),
            timestamp: "2026-12-17T01:00:00Z".into(),
            text: "待确认".into(),
        }],
    };
    edit.sheets[0].threads.insert(key, thread.clone());
    edit.sheets[0].threads_dirty = true;
    xlsx::save_atomic(&path, &edit).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].threads[&key], thread);
}

#[test]
fn biff8_native_insert_report_multiple_pivots_and_threaded_notes_repeat_save() {
    use sheetcore::pivot_engine::{compute_table_with_styles, write_table_styled};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reports.xls");
    std::fs::copy(FIXTURE_METADATA, &path).unwrap();
    let orig = read_cfb_streams(&path);
    let (mut wb, _) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some());
    let count = wb.sheets.len();
    let original_names: Vec<_> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let (key, topic) = insert_reports_and_thread(&mut wb);
    let note = Note {
        r: 10,
        c: 5,
        author: "Tester".into(),
        text: "新增批注".into(),
    };
    let note_key = CellRef::new(10, 5);
    wb.sheets[2].notes.insert(note_key, note.clone());
    wb.sheets[2].notes_dirty = true;
    let mut receipt_snapshot = wb.clone();
    let first = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let mut concurrent = wb.clone();
    concurrent.pivots[0].name.push('x');
    concurrent.dirty = false;
    first.apply_to(&mut concurrent);
    assert!(concurrent.dirty);
    receipt_snapshot.sheets[1]
        .threads
        .get_mut(&key)
        .unwrap()
        .resolved = false;
    receipt_snapshot.dirty = false;
    first.apply_to(&mut receipt_snapshot);
    assert!(receipt_snapshot.dirty && receipt_snapshot.sheets[1].threads_dirty);
    let mut live = xlsx::load(&path).unwrap();
    assert_eq!(live.sheets.len(), count + 2);
    assert_eq!(live.sheets[2].notes[&note_key], note);
    assert_eq!(live.sheets[1].threads[&key], topic);
    assert_eq!(
        live.sheets[2..]
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>(),
        original_names
    );
    assert_eq!(live.pivots.len(), 2);
    assert_eq!(
        live.pivots[0].source_sheet_id,
        Some(live.sheets[0].identity)
    );
    assert_eq!(live.pivots[1].target_sheet, 1);
    for (name, bytes) in &orig {
        if name != "/Workbook" {
            assert_eq!(&read_cfb_streams(&path)[name], bytes, "lost {name}");
        }
    }
    let streams = read_cfb_streams(&path);
    assert_eq!(
        streams.keys().filter(|k| k.contains("_SX_DB_CUR/")).count(),
        2
    );
    let raw = read_workbook_stream(&path);
    // Excel file validation refuses an SXVIEW inside a BIFF8 worksheet whose
    // BOF verLowestBiff is zero, even if the cell data itself parses correctly.
    let mut off = 0;
    let mut tabs = Vec::new();
    loop {
        let tag = u16::from_le_bytes(raw[off..off + 2].try_into().unwrap());
        let size = u16::from_le_bytes(raw[off + 2..off + 4].try_into().unwrap()) as usize;
        if tag == 0x000a {
            break;
        }
        if tag == 0x85 {
            tabs.push(u32::from_le_bytes(raw[off + 4..off + 8].try_into().unwrap()) as usize);
        }
        off += 4 + size;
    }
    assert_eq!(raw[tabs[1] + 16], 6);
    let projected = sheetcore::notes::parse_xls_notes_stream(&raw);
    assert!(projected["透视报表"].contains(&topic.summary_note()));
    live.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(101.),
            formula: None,
        },
    );
    for p in &mut live.pivots {
        let computed = compute_table_with_styles(&live.sheets[0], &live.styles, p);
        p.rect = write_table_styled(
            &mut live.sheets[1],
            &mut live.styles,
            p.anchor,
            &computed,
            p,
        );
        p.last_meta = computed.meta;
    }
    live.sheets[2].notes.remove(&note_key);
    live.sheets[2].notes_dirty = true;
    live.sheets[1].threads.get_mut(&key).unwrap().resolved = false;
    live.sheets[1].threads_dirty = true;
    xlsx::save_atomic_with_receipt(&path, &live)
        .unwrap()
        .apply_to(&mut live);
    assert!(!live.sheets[1].threads_dirty && !live.sheets[2].notes_dirty);
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.pivots.len(), 2);
    assert!(!reopened.sheets[2].notes.contains_key(&note_key));
    assert!(!reopened.sheets[1].threads[&key].resolved);
    for p in &reopened.pivots {
        assert_eq!(
            reopened.sheets[1].value(p.rect.2, p.rect.3),
            Value::Number(106.)
        );
    }
    let updated = read_cfb_streams(&path);
    assert_eq!(
        updated.keys().filter(|k| k.contains("_SX_DB_CUR/")).count(),
        2
    );
    assert_ne!(updated["/_SX_DB_CUR/0001"], streams["/_SX_DB_CUR/0001"]);
    let before = sha256_file(&path);
    let mut invalid = reopened.clone();
    invalid.pivots[0].spec.source.2 = 65536;
    assert!(xlsx::save_atomic(&path, &invalid).is_err());
    assert_eq!(sha256_file(&path), before);
    let mut invalid = reopened.clone();
    invalid.pivots[0]
        .spec
        .filters
        .push(sheetcore::pivot_multi::FilterField {
            col: 0,
            keep: Vec::new(),
        });
    assert!(xlsx::save_atomic(&path, &invalid).is_err());
    assert_eq!(sha256_file(&path), before);
    let mut invalid = reopened.clone();
    invalid.protection_dirty = true;
    assert!(xlsx::save_atomic(&path, &invalid).is_err());
    assert_eq!(sha256_file(&path), before);
    let mut invalid = reopened.clone();
    invalid.pivots[0].last_meta.label_merges.push((7, 3, 7, 4));
    assert!(xlsx::save_atomic(&path, &invalid).is_err());
    assert_eq!(sha256_file(&path), before);
    let mut invalid = reopened.clone();
    invalid.pivots[1].id = invalid.pivots[0].id;
    assert!(xlsx::save_atomic(&path, &invalid).is_err());
    assert_eq!(sha256_file(&path), before);
    let copy = dir.path().join("副本.xls");
    xlsx::save_atomic(&copy, &reopened).unwrap();
    assert_eq!(sha256_file(&path), before);
    let mut from_copy = xlsx::load(&copy).unwrap();
    assert_eq!(from_copy.pivots.len(), 2);
    from_copy.pivots.clear();
    from_copy.sheets[1].threads.clear();
    xlsx::save_atomic(&copy, &from_copy).unwrap();
    let removed = xlsx::load(&copy).unwrap();
    assert!(removed.pivots.is_empty() && removed.sheets[1].threads.is_empty());
    assert!(!removed.sheets[1].notes.contains_key(&key));
    assert!(
        !read_cfb_streams(&copy)
            .keys()
            .any(|k| k.contains("_SX_DB_CUR/") || k.ends_with("CELLAN.BIFF8"))
    );
    let mut damaged = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut damaged, b"other").unwrap();
    drop(damaged);
    let changed = sha256_file(&path);
    assert!(xlsx::save_atomic(&path, &reopened).is_err());
    assert_eq!(sha256_file(&path), changed);
}

#[test]
fn fail_closed_guards_leave_original_sha256_unchanged() {
    assert!(!sheetcore::office_compat::enabled());
    let dir = tempfile::tempdir().unwrap();

    // 1. Metadata fixture: grid overflow, invalid notes, unsupported new sheet, modern formula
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
            "add note beyond the grid",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].notes.insert(
                    CellRef::new(65536, 5),
                    Note {
                        r: 65536,
                        c: 5,
                        author: "Tester".into(),
                        text: "新增批注".into(),
                    },
                );
            }),
        ),
        (
            "delete note with unsupported protection edit",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets[0].notes.clear();
                w.protection_dirty = true;
            }),
        ),
        (
            "add new sheet with invalid name",
            Box::new(|w: &mut sheetcore::model::Workbook| {
                w.sheets.push(Sheet::new("Extra/Sheet"));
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

fn etextdata_crc_and_xf_count(path: &Path) -> Option<(u32, usize)> {
    let streams = read_cfb_streams(path);
    let et = streams
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("/ETExtData"))?
        .1
        .as_slice();
    let mut pos = 0usize;
    while pos + 4 <= et.len() {
        let tag = u16::from_le_bytes([et[pos], et[pos + 1]]);
        let len = usize::from(u16::from_le_bytes([et[pos + 2], et[pos + 3]]));
        let body = &et[pos + 4..pos + 4 + len];
        pos += 4 + len;
        if tag == 0x0FFB && body.len() >= 6 {
            let crc = u32::from_le_bytes(body[0..4].try_into().unwrap());
            let xfs = usize::from(u16::from_le_bytes([body[4], body[5]]));
            return Some((crc, xfs));
        }
    }
    None
}

fn read_revision_log_stream(path: &Path) -> Option<Vec<u8>> {
    let streams = read_cfb_streams(path);
    streams
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("/Revision Log"))
        .map(|(_, v)| v)
}

fn with_probe_copies(
    parent: &Path,
    sources: [&Path; 2],
    check: impl FnOnce([&Path; 2]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let temp = tempfile::tempdir_in(parent)?;
    let copies = ["summary.xls", "tracking.xls"].map(|name| temp.path().join(name));
    for (src, copy) in sources.into_iter().zip(&copies) {
        std::fs::copy(src, copy)?;
    }
    let result = check([&copies[0], &copies[1]]);
    temp.close()?;
    result
}

/// Optional WPS 12 business workbooks. Only the two temporary copies are edited.
/// Run in an isolated process (`--ignored`) because it turns on `office_compat::enable()` to
/// prove pure-Rust BIFF8 open + incremental/CF12 save NEVER spawns Office COM even when
/// Office compatibility mode is enabled.
#[test]
#[ignore = "requires two explicitly supplied WPS 12 workbooks in CELLAN_WPS12_DIR"]
fn real_wps12_business_workbooks_seamless_open_and_e2e_incremental_save() {
    let inputs = std::path::PathBuf::from(
        std::env::var_os("CELLAN_WPS12_DIR").expect("set CELLAN_WPS12_DIR to the read-only inputs"),
    );
    assert!(inputs.is_absolute() && inputs.is_dir());
    with_probe_copies(
        &std::env::temp_dir(),
        [&inputs.join("汇总附表.xls"), &inputs.join("货柜跟踪表.xls")],
        |copies| {
            check_wps12_copies(copies);
            Ok(())
        },
    ).expect("verify two WPS copies and release temporary files");
    eprintln!("WPS 12: both workbooks verified, private copies removed");
}

fn check_wps12_copies([summary, tracking]: [&Path; 2]) {
    use sheetcore::office_compat;
    use sheetcore::office_compat::biff8_cfb_inspect;

    office_compat::enable();
    assert!(office_compat::enabled());

    // ── Part A: 汇总附表.xls ───────────────────────────────────────────────────────
    {
        let dst = summary.to_owned();
        let orig_revlog = read_revision_log_stream(&dst);
        let (orig_xfs, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&dst));
        let orig_et = etextdata_crc_and_xf_count(&dst);
        if let Some((_, et_xfs)) = orig_et {
            assert_eq!(et_xfs, orig_xfs);
        }

        let (mut wb, diag) = xlsx::load_diag(&dst).expect("load 汇总附表.xls");
        assert!(
            wb.office_source.is_none(),
            "汇总附表.xls must open in pure Rust without spawning Office COM"
        );
        assert!(wb.biff8_source.is_some());
        assert!(
            xlsx::is_biff8_seamless_open(&wb, &diag),
            "汇总附表.xls must qualify for seamless open (zero banner/modal): {diag:?}"
        );
        let orig_sheet_count = wb.sheets.len();
        let orig_total_notes: usize = wb.sheets.iter().map(|s| s.notes.len()).sum();

        let target_si = wb
            .sheets
            .iter()
            .position(|s| s.protection.is_none())
            .expect("expected an unprotected sheet in 汇总附表.xls");
        let max_row = wb.sheets[target_si]
            .iter_views()
            .map(|(p, _)| p.row)
            .max()
            .unwrap_or(10);
        let edit_row = (max_row + 3).min(60_000);
        let excel_row = edit_row + 1;

        let mut custom_st = CellStyle {
            bold: true,
            italic: true,
            color: [255, 0, 0],
            fill: Some([255, 255, 0]),
            format: "#,##0.000".into(),
            ..Default::default()
        };
        custom_st.set_all_borders(1, [0, 0, 255]);
        let sid = wb.styles.intern(custom_st);

        wb.sheets[target_si].set(
            edit_row,
            0,
            Cell {
                value: Value::Number(8888.5),
                formula: None,
            },
        );
        wb.sheets[target_si].set(
            edit_row,
            1,
            Cell {
                value: Value::Text("汇总附表-纯Rust增量原位写回超长中文验证文本2026Q4".into()),
                formula: None,
            },
        );
        wb.sheets[target_si].set(
            edit_row,
            2,
            Cell {
                value: Value::Number(10044.01),
                formula: Some(format!("=ROUND(A{excel_row}*1.13,2)").into()),
            },
        );
        wb.sheets[target_si].set_style(edit_row, 0, sid);
        wb.sheets[target_si].set_style(edit_row, 2, sid);
        wb.sheets[target_si].rows.set(edit_row, 34.0);

        let edited_note = wb
            .sheets
            .iter()
            .enumerate()
            .find_map(|(si, s)| {
                if s.protection.is_none() {
                    s.notes.keys().next().copied().map(|k| (si, k))
                } else {
                    None
                }
            });
        if let Some((nsi, nkey)) = edited_note {
            wb.sheets[nsi].notes.get_mut(&nkey).unwrap().text =
                "汇总附表-既有批注纯Rust原位更新验证".into();
        }

        let r1 = xlsx::save_atomic_with_receipt(&dst, &wb)
            .expect("汇总附表.xls pure-Rust incremental save must succeed");
        r1.apply_to(&mut wb);

        let new_wb_stream = read_workbook_stream(&dst);
        let (new_xfs, xfcrc) = globals_xf_count_and_xfcrc(&new_wb_stream);
        assert!(new_xfs > orig_xfs, "new style must append XF");
        if let Some((cxfs, _)) = xfcrc {
            assert_eq!(usize::from(cxfs), new_xfs);
        }
        biff8_cfb_inspect::check_relocatable_cfb_file(&dst, Some(new_xfs), Some(orig_sheet_count))
            .expect("汇总附表.xls post-save CFB/ETExtData/Revision Log must remain strictly valid");
        if orig_et.is_some() {
            let (et_crc, et_xfs) =
                etextdata_crc_and_xf_count(&dst).expect("ETExtData must survive");
            assert_eq!(et_xfs, new_xfs);
            assert_eq!(
                et_crc,
                biff8_cfb_inspect::compute_wps_style_checksum(&new_wb_stream).unwrap(),
                "ETExtData 0x0FFB[0..4] JamCRC must match updated Globals style tables"
            );
        }
        assert_eq!(
            read_revision_log_stream(&dst),
            orig_revlog,
            "/Revision Log must stay byte-identical"
        );

        let (re, re_diag) = xlsx::load_diag(&dst).expect("reopen saved 汇总附表.xls");
        assert!(xlsx::is_biff8_seamless_open(&re, &re_diag));
        assert_eq!(re.sheets.len(), orig_sheet_count);
        assert_eq!(
            re.sheets.iter().map(|s| s.notes.len()).sum::<usize>(),
            orig_total_notes
        );
        assert_eq!(re.sheets[target_si].value(edit_row, 0), Value::Number(8888.5));
        assert_eq!(
            re.sheets[target_si].value(edit_row, 1),
            Value::Text("汇总附表-纯Rust增量原位写回超长中文验证文本2026Q4".into())
        );
        assert_eq!(
            re.sheets[target_si]
                .get(edit_row, 2)
                .and_then(|c| c.formula.clone())
                .as_deref(),
            Some(format!("=ROUND(A{excel_row}*1.13,2)").as_str())
        );
        let st = re.styles.get(re.sheets[target_si].style_of(edit_row, 2));
        assert!(st.bold && st.italic && st.color == [255, 0, 0] && st.fill == Some([255, 255, 0]));
        assert_eq!(st.format, "#,##0.000");
        assert!((re.sheets[target_si].rows.size(edit_row) - 34.0).abs() <= 1.5);
        if let Some((nsi, nkey)) = edited_note {
            assert_eq!(
                re.sheets[nsi].notes.get(&nkey).unwrap().text,
                "汇总附表-既有批注纯Rust原位更新验证"
            );
        }
    }

    // ── Part B: 货柜跟踪表.xls (10 sheets, ~7229 notes, CF12 on Sheet 0, Revision Log, WPS 12) ──
    {
        let dst = tracking.to_owned();
        let orig_revlog = read_revision_log_stream(&dst).expect("货柜跟踪表.xls has /Revision Log");
        let (orig_xfs, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&dst));
        let (_, orig_et_xfs) = etextdata_crc_and_xf_count(&dst).expect("货柜跟踪表.xls has /ETExtData");
        assert_eq!(orig_et_xfs, orig_xfs);

        let (mut wb, diag) = xlsx::load_diag(&dst).expect("load 货柜跟踪表.xls");
        assert!(
            wb.office_source.is_none(),
            "货柜跟踪表.xls must open in pure Rust without spawning Office COM"
        );
        assert!(wb.biff8_source.is_some());
        assert!(
            xlsx::is_biff8_seamless_open(&wb, &diag),
            "货柜跟踪表.xls must qualify for seamless open (zero banner/modal): {diag:?}"
        );
        assert_eq!(wb.sheets.len(), 10, "货柜跟踪表.xls must have 10 sheets");
        let orig_total_notes: usize = wb.sheets.iter().map(|s| s.notes.len()).sum();
        assert!(
            orig_total_notes >= 7000,
            "expected >=7000 notes in 货柜跟踪表.xls, got {orig_total_notes}"
        );

        // Save #1: constant, long text, formula (_xlfn.IFERROR), new cell style (XF + ETExtData JamCRC),
        // row height, and existing note text edit.
        let s0_max_row = wb.sheets[0]
            .iter_views()
            .map(|(p, _)| p.row)
            .max()
            .unwrap_or(100);
        let edit_row = (s0_max_row + 3).min(60_000);
        let excel_row = edit_row + 1;

        let new_st = CellStyle {
            bold: true,
            color: [255, 0, 0],
            fill: Some([255, 255, 0]),
            format: "#,##0.000".into(),
            ..Default::default()
        };
        let sid = wb.styles.intern(new_st);

        wb.sheets[0].set(
            edit_row,
            0,
            Cell {
                value: Value::Number(12345.67),
                formula: None,
            },
        );
        wb.sheets[0].set(
            edit_row,
            1,
            Cell {
                value: Value::Text("货柜跟踪表-Phase2纯Rust原位增量写回超长中文测试文本2026".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            edit_row,
            2,
            Cell {
                value: Value::Number(24691.34),
                formula: Some(format!("=IFERROR(A{excel_row}*2,0)").into()),
            },
        );
        wb.sheets[0].set_style(edit_row, 0, sid);
        wb.sheets[0].set_style(edit_row, 2, sid);
        wb.sheets[0].rows.set(edit_row, 36.0);

        let (note_si, note_key) = wb
            .sheets
            .iter()
            .enumerate()
            .find_map(|(si, s)| {
                if s.protection.is_none() {
                    s.notes.keys().next().copied().map(|k| (si, k))
                } else {
                    None
                }
            })
            .expect("expected an existing note on an unprotected sheet of 货柜跟踪表.xls");
        let orig_note_author = wb.sheets[note_si].notes.get(&note_key).unwrap().author.clone();
        wb.sheets[note_si].notes.get_mut(&note_key).unwrap().text =
            "货柜跟踪表-既有批注纯Rust无损更新验证-不改Escher锚点".into();

        let r1 = xlsx::save_atomic_with_receipt(&dst, &wb)
            .expect("货柜跟踪表.xls Save #1 (Phase 2 incremental) must succeed");
        r1.apply_to(&mut wb);

        let wb_stream1 = read_workbook_stream(&dst);
        let (xfs1, xfcrc1) = globals_xf_count_and_xfcrc(&wb_stream1);
        assert!(xfs1 > orig_xfs, "Save #1 must append XF");
        if let Some((cxfs, _)) = xfcrc1 {
            assert_eq!(usize::from(cxfs), xfs1);
        }
        let (et_crc1, et_xfs1) = etextdata_crc_and_xf_count(&dst).expect("ETExtData survived");
        assert_eq!(et_xfs1, xfs1);
        assert_eq!(
            et_crc1,
            biff8_cfb_inspect::compute_wps_style_checksum(&wb_stream1).unwrap(),
            "货柜跟踪表.xls ETExtData JamCRC must match updated style tables"
        );
        biff8_cfb_inspect::check_relocatable_cfb_file(&dst, Some(xfs1), Some(10))
            .expect("货柜跟踪表.xls Save #1 CFB/Revision Log/ETExtData must stay strictly valid");
        assert_eq!(
            read_revision_log_stream(&dst).as_deref(),
            Some(orig_revlog.as_slice()),
            "/Revision Log must remain byte-for-byte identical"
        );

        let (mut wb2, diag2) = xlsx::load_diag(&dst).expect("reopen 货柜跟踪表.xls after Save #1");
        assert!(xlsx::is_biff8_seamless_open(&wb2, &diag2));
        assert_eq!(wb2.sheets.len(), 10);
        assert_eq!(
            wb2.sheets.iter().map(|s| s.notes.len()).sum::<usize>(),
            orig_total_notes
        );
        assert_eq!(wb2.sheets[0].value(edit_row, 0), Value::Number(12345.67));
        assert_eq!(
            wb2.sheets[0].value(edit_row, 1),
            Value::Text("货柜跟踪表-Phase2纯Rust原位增量写回超长中文测试文本2026".into())
        );
        assert_eq!(
            wb2.sheets[0]
                .get(edit_row, 2)
                .and_then(|c| c.formula.clone())
                .as_deref(),
            Some(format!("=IFERROR(A{excel_row}*2,0)").as_str())
        );
        let st1 = wb2.styles.get(wb2.sheets[0].style_of(edit_row, 2));
        assert!(st1.bold && st1.color == [255, 0, 0] && st1.fill == Some([255, 255, 0]));
        assert_eq!(st1.format, "#,##0.000");
        assert!((wb2.sheets[0].rows.size(edit_row) - 36.0).abs() <= 1.5);
        let n1 = wb2.sheets[note_si].notes.get(&note_key).expect("edited note survived");
        assert_eq!(n1.author, orig_note_author);
        assert_eq!(n1.text, "货柜跟踪表-既有批注纯Rust无损更新验证-不改Escher锚点");

        // Save #2: Structural InsertRows on Sheet 0 (which has CF12 + bottom-pinned r2==65535 CONDFMT!).
        let ins_at = (25..edit_row)
            .find(|&r| {
                !wb2.sheets[0]
                    .merges
                    .iter()
                    .any(|&(r1, _, r2, _)| r1 < r && r <= r2)
            })
            .expect("expected a non-merge-splitting row inside Sheet 0 CF12 band");
        apply_structural_wb(&mut wb2, 0, &Structural::InsertRows { at: ins_at, n: 1 });
        let ins_excel_row = ins_at + 1;
        wb2.sheets[0].set(
            ins_at,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        wb2.sheets[0].set(
            ins_at,
            1,
            Cell {
                value: Value::Text("CF12表插行纯Rust验证".into()),
                formula: None,
            },
        );
        wb2.sheets[0].set(
            ins_at,
            2,
            Cell {
                value: Value::Number(84.0),
                formula: Some(format!("=A{ins_excel_row}*2").into()),
            },
        );
        let r2 = xlsx::save_atomic_with_receipt(&dst, &wb2)
            .expect("货柜跟踪表.xls Save #2 (CF12 Sheet 0 InsertRows) must succeed");
        r2.apply_to(&mut wb2);

        let (xfs2, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&dst));
        biff8_cfb_inspect::check_relocatable_cfb_file(&dst, Some(xfs2), Some(10))
            .expect("货柜跟踪表.xls Save #2 CFB/Revision Log/ETExtData must stay strictly valid");
        assert_eq!(
            read_revision_log_stream(&dst).as_deref(),
            Some(orig_revlog.as_slice())
        );

        let (re2, diag3) = xlsx::load_diag(&dst).expect("reopen 货柜跟踪表.xls after Save #2");
        assert!(xlsx::is_biff8_seamless_open(&re2, &diag3));
        assert_eq!(re2.sheets.len(), 10);
        assert_eq!(
            re2.sheets.iter().map(|s| s.notes.len()).sum::<usize>(),
            orig_total_notes
        );
        assert_eq!(re2.sheets[0].value(ins_at, 0), Value::Number(42.0));
        assert_eq!(
            re2.sheets[0].value(ins_at, 1),
            Value::Text("CF12表插行纯Rust验证".into())
        );
        assert_eq!(
            re2.sheets[0]
                .get(ins_at, 2)
                .and_then(|c| c.formula.clone())
                .as_deref(),
            Some(format!("=A{ins_excel_row}*2").as_str())
        );
        // Save #1 edits shifted down by +1 row cleanly!
        assert_eq!(re2.sheets[0].value(edit_row + 1, 0), Value::Number(12345.67));
        assert_eq!(
            re2.sheets[0].value(edit_row + 1, 1),
            Value::Text("货柜跟踪表-Phase2纯Rust原位增量写回超长中文测试文本2026".into())
        );
    }
}

#[test]
fn biff8_page_setup_roundtrip_preserves_streams_handles_pls_and_fnopls_across_resaves() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();

    // --- Part 1: Real WPS 12 fixture (with /ETExtData, drawings, notes) Save #1 -> Save #2 ---
    {
        let path = dir.path().join("invoice_pagesetup.xls");
        std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
        let orig_streams = read_cfb_streams(&path);
        let (orig_xfs, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&path));

        let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(wb.biff8_source.is_some());
        assert!(xlsx::is_biff8_seamless_open(&wb, &diag));
        let orig_notes = wb.sheets[0].notes.clone();

        // Save #1: Exercise every supported worksheet-level PageSetup field (including unsorted breaks).
        {
            let sh = &mut wb.sheets[0];
            sh.page.landscape = true;
            sh.page.paper = 8; // A3
            sh.page.scale = 75;
            sh.page.fit_to_page = true;
            sh.page.fit_width = 2;
            sh.page.fit_height = 0;
            sh.page.margins = [0.45, 0.55, 0.85, 0.95, 0.25, 0.35];
            sh.page.gridlines = true;
            sh.page.headings = true;
            sh.page.center_h = true;
            sh.page.center_v = true;
            sh.page.header = "&L财务部&C出差申请表&R第 &P 页".into();
            sh.page.footer = "&C机密 &D &T".into();
            sh.page.row_breaks = vec![20, 5, 20];
            sh.page.col_breaks = vec![4, 2];
            sh.page.page_order_over_then_down = true;
            sh.page.first_page_number = Some(3);
            sh.page.black_and_white = true;
            sh.page.draft = true;
            sh.page.print_comments = 1; // atEnd
            sh.page.print_errors = 2; // --
            sh.page_dirty = true;
        }
        wb.dirty = true;

        let r1 = xlsx::save_atomic_with_receipt(&path, &wb).expect("Save #1 PageSetup must succeed");
        wb.dirty = false;
        r1.apply_to(&mut wb);
        assert!(!wb.dirty && !wb.sheets[0].page_dirty, "receipt must clear page_dirty and keep wb clean");

        // No XFs appended -> EVERY sibling CFB stream (including /ETExtData) stays byte-for-byte intact.
        let (xfs1, _) = globals_xf_count_and_xfcrc(&read_workbook_stream(&path));
        assert_eq!(xfs1, orig_xfs);
        let streams1 = read_cfb_streams(&path);
        for (k, orig_v) in &orig_streams {
            if !k.eq_ignore_ascii_case("/Workbook") && !k.eq_ignore_ascii_case("/Book") {
                assert_eq!(streams1.get(k), Some(orig_v), "sibling stream {k} drifted");
            }
        }

        let (mut re1, diag1) = xlsx::load_diag(&path).unwrap();
        assert!(xlsx::is_biff8_seamless_open(&re1, &diag1));
        assert_eq!(re1.sheets[0].notes, orig_notes);
        let mut expected1 = wb.sheets[0].page.clone();
        expected1.row_breaks = vec![5, 20];
        expected1.col_breaks = vec![2, 4];
        assert_eq!(re1.sheets[0].page, expected1);
        // Standalone worksheet-level metadata reader must agree on all worksheet-level records.
        let mut expected1_ws = expected1.clone();
        expected1_ws.print_area = None;
        expected1_ws.title_rows = None;
        expected1_ws.title_cols = None;
        let meta1 = sheetcore::xls_layout::read(&path).unwrap();
        assert_eq!(meta1.sheets[0].page, expected1_ws);

        // Save #2: Consecutive save flipping back to Portrait/A4/100%, clearing header/footer/breaks + cell edit.
        {
            let sh = &mut re1.sheets[0];
            sh.page.landscape = false;
            sh.page.paper = 9;
            sh.page.scale = 100;
            sh.page.fit_to_page = false;
            sh.page.fit_width = 1;
            sh.page.fit_height = 1;
            sh.page.gridlines = false;
            sh.page.headings = false;
            sh.page.center_h = false;
            sh.page.center_v = false;
            sh.page.header.clear();
            sh.page.footer.clear();
            sh.page.row_breaks.clear();
            sh.page.col_breaks.clear();
            sh.page.page_order_over_then_down = false;
            sh.page.first_page_number = None;
            sh.page.black_and_white = false;
            sh.page.draft = false;
            sh.page.print_comments = 2; // asDisplayed
            sh.page.print_errors = 3; // #N/A
            sh.page_dirty = true;
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("打印设置二次写回验证".into()),
                    formula: None,
                },
            );
        }
        re1.dirty = true;
        let r2 = xlsx::save_atomic_with_receipt(&path, &re1).expect("Save #2 must succeed");
        r2.apply_to(&mut re1);

        let (re2, _) = xlsx::load_diag(&path).unwrap();
        assert_eq!(re2.sheets[0].page, re1.sheets[0].page);
        assert_eq!(re2.sheets[0].value(0, 0), Value::Text("打印设置二次写回验证".into()));
        let mut expected2_ws = re1.sheets[0].page.clone();
        expected2_ws.print_area = None;
        expected2_ws.title_rows = None;
        expected2_ws.title_cols = None;
        let meta2 = sheetcore::xls_layout::read(&path).unwrap();
        assert_eq!(meta2.sheets[0].page, expected2_ws);
    }

    // --- Part 2: Real Excel fixture with fNoPls=1 + known-safe MsoDataStore storage ---
    {
        let path = dir.path().join("real_excel_fnopls_pagesetup.xls");
        std::fs::copy(FIXTURE_REAL_EXCEL, &path).unwrap();
        {
            let mut cf = cfb::open_rw(&path).unwrap();
            cf.create_storage("/MsoDataStore").unwrap();
            cf.create_stream("/MsoDataStore/item")
                .unwrap()
                .write_all(b"opaque-pagesetup-test")
                .unwrap();
            cf.flush().unwrap();
        }
        let (mut wb, _) = xlsx::load_diag(&path).unwrap();
        assert!(wb.biff8_source.is_some(), "MsoDataStore storage must arm biff8_source");
        assert!(!wb.sheets[0].page.landscape);
        assert_eq!(wb.sheets[0].page.paper, 9);
        assert_eq!(wb.sheets[0].page.scale, 100);

        wb.sheets[0].page.landscape = true;
        wb.sheets[0].page.paper = 1; // Letter
        wb.sheets[0].page.scale = 85;
        wb.sheets[0].page.margins[0] = 0.35;
        wb.sheets[0].page.header = "&CExcel fNoPls 升级测试".into();
        wb.sheets[0].page_dirty = true;
        xlsx::save_atomic(&path, &wb).expect("fNoPls Excel PageSetup save must succeed");

        let (re, _) = xlsx::load_diag(&path).unwrap();
        assert_eq!(re.sheets[0].page, wb.sheets[0].page);
        assert_eq!(sheetcore::xls_layout::read(&path).unwrap().sheets[0].page, wb.sheets[0].page);
        let streams = read_cfb_streams(&path);
        assert_eq!(
            streams.get("/MsoDataStore/item").map(Vec::as_slice),
            Some(b"opaque-pagesetup-test".as_slice())
        );
    }

    // --- Part 3: Combined InsertRows + PageSetup edit + existing Print_Area/Print_Titles + added sheet ---
    {
        let path = dir.path().join("combined_structural_and_pagesetup.xls");
        std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
        let (mut wb, _) = xlsx::load_diag(&path).unwrap();
        let orig_pa = wb.sheets[0].page.print_area;
        let orig_tr = wb.sheets[0].page.title_rows;

        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 3, n: 1 });
        wb.sheets[0].set(
            3,
            0,
            Cell {
                value: Value::Text("插行兼改打印设置".into()),
                formula: None,
            },
        );
        wb.sheets[0].page.landscape = !wb.sheets[0].page.landscape;
        wb.sheets[0].page.fit_to_page = true;
        wb.sheets[0].page.fit_width = 1;
        wb.sheets[0].page.fit_height = 0;
        wb.sheets[0].page.center_h = true;
        wb.sheets[0].page_dirty = true;

        let r = xlsx::save_atomic_with_receipt(&path, &wb)
            .expect("InsertRows + PageSetup in one save must succeed");
        r.apply_to(&mut wb);

        let (mut re, _) = xlsx::load_diag(&path).unwrap();
        assert_eq!(re.sheets[0].value(3, 0), Value::Text("插行兼改打印设置".into()));
        assert_eq!(re.sheets[0].page, wb.sheets[0].page);
        assert_eq!(
            orig_pa.map(|(r1, c1, r2, c2)| (r1, c1, r2 + 1, c2)),
            re.sheets[0].page.print_area,
            "existing Print_Area must shift cleanly alongside InsertRows + PageSetup patch"
        );
        assert_eq!(
            orig_tr.map(|(r1, r2)| (r1, r2 + 1)),
            re.sheets[0].page.title_rows,
            "existing Print_Titles must shift cleanly alongside InsertRows + PageSetup patch"
        );

        // Now also test biff8_objects path: append a new sheet AND edit PageSetup on sheet 0 in one save.
        re.sheets[0].page.scale = 90;
        re.sheets[0].page.fit_to_page = false;
        re.sheets[0].page.header = "&C对象扩展路径页眉".into();
        re.sheets[0].page_dirty = true;
        let mut added = Sheet::new("打印附录");
        added.set(
            0,
            0,
            Cell {
                value: Value::Text("新增表".into()),
                formula: None,
            },
        );
        added.page.landscape = true;
        re.sheets.push(added);
        xlsx::save_atomic(&path, &re)
            .expect("biff8_objects added-sheet + existing-sheet PageSetup must succeed");

        let (re2, _) = xlsx::load_diag(&path).unwrap();
        assert_eq!(re2.sheets.len(), re.sheets.len());
        assert_eq!(re2.sheets[0].page, re.sheets[0].page);
        assert!(re2.sheets.last().unwrap().page.landscape);
    }
}

#[test]
fn biff8_page_setup_fail_closed_guards_leave_original_sha256_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invoice_fail_closed_page.xls");
    std::fs::copy(FIXTURE_INVOICE, &path).unwrap();
    let orig_sha = sha256_file(&path);
    let (base, _) = xlsx::load_diag(&path).unwrap();
    assert!(base.biff8_source.is_some());

    let cases: &[(&str, &str, fn(&mut Sheet))] = &[
        ("watermark", "水印", |sh| {
            sh.page.watermark.text = "内部机密".into();
        }),
        ("different_first_page", "首页不同", |sh| {
            sh.page.different_first_page = true;
            sh.page.first_header = "&C首页".into();
        }),
        ("different_odd_even", "奇偶页", |sh| {
            sh.page.different_odd_even = true;
            sh.page.even_footer = "&C偶数页".into();
        }),
        ("print_area", "打印区域", |sh| {
            sh.page.print_area = Some((0, 0, 5, 3));
        }),
        ("title_rows", "重复打印标题", |sh| {
            sh.page.title_rows = Some((0, 1));
        }),
        ("title_cols", "重复打印标题", |sh| {
            sh.page.title_cols = Some((0, 0));
        }),
        ("scale_oob", "10..=400", |sh| {
            sh.page.scale = 500;
        }),
        ("margin_neg", "页边距", |sh| {
            sh.page.margins[0] = -0.5;
        }),
        ("margin_nan", "页边距", |sh| {
            sh.page.margins[2] = f32::NAN;
        }),
        ("row_break_zero", "水平分页符", |sh| {
            sh.page.row_breaks = vec![0];
        }),
        ("row_break_oob", "水平分页符", |sh| {
            sh.page.row_breaks = vec![70_000];
        }),
        ("col_break_oob", "垂直分页符", |sh| {
            sh.page.col_breaks = vec![256];
        }),
        ("header_too_long", "页眉长度", |sh| {
            sh.page.header = "中".repeat(4097);
        }),
    ];

    for &(label, needle, mutate) in cases {
        let mut wb = base.clone();
        mutate(&mut wb.sheets[0]);
        wb.sheets[0].page_dirty = true;
        let err = xlsx::save_atomic(&path, &wb)
            .expect_err(&format!("case `{label}` must fail closed"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains(needle),
            "case `{label}` error should mention `{needle}`, got: {msg}"
        );
        assert_eq!(
            sha256_file(&path),
            orig_sha,
            "case `{label}` must leave disk file untouched"
        );
    }

    // Protected sheet guard: FIXTURE_RECON has protected worksheet(s).
    let recon = dir.path().join("recon_protected_page.xls");
    std::fs::copy(FIXTURE_RECON, &recon).unwrap();
    let recon_sha = sha256_file(&recon);
    let (mut rwb, _) = xlsx::load_diag(&recon).unwrap();
    if let Some(psi) = rwb.sheets.iter().position(|s| s.protection.is_some()) {
        rwb.sheets[psi].page.landscape = !rwb.sheets[psi].page.landscape;
        rwb.sheets[psi].page_dirty = true;
        let err = xlsx::save_atomic(&recon, &rwb)
            .expect_err("protected worksheet must reject BIFF8 PageSetup patch");
        assert!(format!("{err:#}").contains("受保护"), "{err:#}");
        assert_eq!(sha256_file(&recon), recon_sha);
    }
}

#[test]
fn paired_probe_copies_preserve_both_originals_and_clean_early_exit() {
    use sheetcore::model::Workbook;
    let input_dir = tempfile::tempdir().unwrap();
    let a = input_dir.path().join("first/source.xls");
    let b = input_dir.path().join("second/source.xls");
    let originals = [&a, &b];
    for (i, p) in originals.iter().enumerate() {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0 + i as f64), formula: None });
        sheetcore::xls_write::write(p, &wb).unwrap();
    }
    let before = originals.map(|p| std::fs::read(p).unwrap());
    let temp = tempfile::tempdir().unwrap();
    let outputs = temp.path().join("xls-e2e-verify");
    std::fs::create_dir(&outputs).unwrap();
    let stale = ["huizong_e2e.xls", "huogui_e2e.xls"].map(|name| outputs.join(name));
    for path in &stale {
        std::fs::write(path, b"prior-failure").unwrap();
    }
    let mut previous = None;
    for stop_early in [false, true] {
        let mut visited = None;
        let result = with_probe_copies(&outputs, [a.as_path(), b.as_path()], |copies| {
            assert_ne!(copies[0], copies[1], "same source names need distinct copies");
            let folder = copies[0].parent().unwrap().to_owned();
            assert_eq!(copies[1].parent(), Some(folder.as_path()));
            assert_eq!(folder.parent(), Some(outputs.as_path()));
            assert_ne!(folder, std::env::temp_dir());
            assert_ne!(previous.as_ref(), Some(&folder));
            visited = Some(folder);
            for (i, copy) in copies.into_iter().enumerate() {
                assert!(!copy.starts_with(input_dir.path()));
                assert_eq!(std::fs::read(copy).unwrap(), before[i]);
                let mut book = xlsx::load_diag(copy).unwrap().0;
                assert!(sheetcore::crypto::has_magic(copy, &[0xd0, 0xcf, 0x11, 0xe0]));
                let changed = Value::Number(40.0 + i as f64);
                book.sheets[0].set(0, 0, Cell { value: changed.clone(), formula: None });
                xlsx::save_atomic_with_receipt(copy, &book).unwrap();
                assert_eq!(xlsx::load_diag(copy).unwrap().0.sheets[0].get(0, 0).unwrap().value, changed);
                if stop_early {
                    return Err(std::io::Error::other("synthetic stop after first copy"));
                }
            }
            Ok(())
        });
        assert_eq!(result.is_err(), stop_early);
        let used = visited.expect("callback must run");
        assert!(!used.exists(), "owned copies must be released on return");
        previous = Some(used);
        assert_eq!(originals.map(|p| std::fs::read(p).unwrap()), before);
        for path in &stale {
            assert_eq!(std::fs::read(path).unwrap(), b"prior-failure");
        }
    }
    let panic = std::panic::catch_unwind(|| {
        let _ = with_probe_copies(&outputs, [a.as_path(), b.as_path()], |_| panic!("aborted check"));
    });
    assert!(panic.is_err());
    assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), 2);
    let missing = input_dir.path().join("not-provided.xls");
    assert!(with_probe_copies(&outputs, [a.as_path(), missing.as_path()], |_| panic!("missing source accepted")).is_err());
    assert_eq!(originals.map(|p| std::fs::read(p).unwrap()), before);
    assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), 2);
}
