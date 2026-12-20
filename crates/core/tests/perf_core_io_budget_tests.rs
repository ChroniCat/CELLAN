//! Regression and contract tests for Phase 2 Core/IO & Undo optimizations:
//! 1. Multi-sheet OOXML parallel deflate + speculative parallel XML validation + delta/rebuild roundtrip
//! 2. BIFF8 parallel row-band write, short-string SST fast path, in-memory CFB patch, and filtered roundtrip
//! 3. Encrypted `.xlsx` parallel HMAC + zero-alloc KDF (SHA-1/256/384/512 + Standard) + async retain delta save
//! 4. Specialized `sort_order` paths (pure numeric, >8-byte ASCII prefix tiebreak, CJK Pinyin, mixed/blanks)
//! 5. Dense `capture`/`finish`/`push` parallel `CowBatch` & long-session 87-op undo/redo atomicity

use sheetcore::charts::{Chart, Series};
use sheetcore::crypto::{self, EncryptionSettings};
use sheetcore::formula::{self, ErrKind};
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{PivotLayout, PivotSpec2};
use sheetcore::sort_filter::sort_range;
use sheetcore::style::CellStyle;
use sheetcore::textbox::TextBox;
use sheetcore::tx::{TxCommit, TxDelta, TxEffects, RecalcScope};
use sheetcore::undo::{
    self, Action, CellDelta, ChartUndoEdit, PivotUndoEdit, ShapeEdit, UndoStack,
};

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

fn val_num(v: Value) -> f64 {
    match v {
        Value::Number(n) => n,
        other => panic!("expected Value::Number, got {other:?}"),
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

#[test]
fn ooxml_large_multisheet_delta_and_rebuild_roundtrip_fidelity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multisheet_large.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    wb.sheets.push(Sheet::new("Archive"));

    let mut bold_style = CellStyle::default();
    bold_style.bold = true;
    bold_style.format = "#,##0.00".into();
    let bold_sid = wb.styles.intern(bold_style);

    // Populate both sheets well above 1 MiB XML to exercise multi-sheet parallel deflate
    // and speculative parallel XML well-formedness verification in fresh, delta, and rebuild paths.
    for si in 0..2usize {
        let sh = &mut wb.sheets[si];
        for r in 0..4_500u32 {
            sh.set(r, 0, cell_text(&format!("ITEM-{si}-{r:05}-中文标签")));
            sh.set(r, 1, cell_num((r as f64) * 1.25 + (si as f64) * 100.0));
            sh.set(r, 2, cell_num((r % 97) as f64 + 0.5));
            sh.set(r, 3, cell_text(&format!("DESC-{si}-{r:05}-长文本校验字段")));
            sh.set(r, 4, cell_formula(&format!("=B{}+C{}", r + 1, r + 1)));
            if r % 50 == 0 {
                sh.set_style(r, 1, bold_sid);
            }
        }
    }
    formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // 1) Sparse delta edit on Sheet 0 only (Sheet 1 must remain verbatim & untouched)
    let (mut loaded, diag0) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag0.is_complete());
    loaded.sheets[0].set(10, 1, cell_num(99_999.75));
    loaded.sheets[0].set(4_499, 0, cell_text("UPDATED-TAIL-中文"));
    formula::recalc_all(&mut loaded);
    let receipt1 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    assert!(receipt1.used_cell_delta, "1-sheet sparse edit must use cell delta");

    let (mut loaded2, diag1) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag1.is_complete());
    assert_eq!(loaded2.sheets[0].value(10, 1), Value::Number(99_999.75));
    assert_eq!(
        loaded2.sheets[0].value(10, 4),
        Value::Number(99_999.75 + (10 % 97) as f64 + 0.5)
    );
    assert_eq!(
        loaded2.sheets[0].value(4_499, 0),
        Value::Text("UPDATED-TAIL-中文".into())
    );
    assert_eq!(
        loaded2.sheets[1].value(4_499, 3),
        Value::Text("DESC-1-04499-长文本校验字段".into())
    );

    // 2) Edit BOTH large sheets (exercises multi-sheet large delta parallel deflate)
    loaded2.sheets[0].set(2_000, 1, cell_num(12_345.5));
    loaded2.sheets[1].set(3_000, 1, cell_num(54_321.25));
    formula::recalc_all(&mut loaded2);
    let receipt2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded2).unwrap();
    assert!(receipt2.used_cell_delta, "2-sheet sparse edit must use cell delta");

    let (mut loaded3, diag2) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag2.is_complete());
    assert_eq!(loaded3.sheets[0].value(2_000, 1), Value::Number(12_345.5));
    assert_eq!(loaded3.sheets[1].value(3_000, 1), Value::Number(54_321.25));

    // 3) Force rebuild_from_base via date_system flip (exercises parallel StagedGrid deflate)
    let rebuilt_path = dir.path().join("multisheet_rebuilt.xlsx");
    loaded3.date_system = DateSystem::D1904;
    let receipt3 = sheetcore::xlsx::save_atomic_with_receipt(&rebuilt_path, &loaded3).unwrap();
    assert!(!receipt3.used_cell_delta, "date_system flip must exercise rebuild_from_base");

    let (reloaded_rebuilt, diag3) = sheetcore::xlsx::load_diag(&rebuilt_path).unwrap();
    assert!(diag3.is_complete());
    assert_eq!(reloaded_rebuilt.date_system, DateSystem::D1904);
    assert_eq!(reloaded_rebuilt.sheets[0].value(10, 1), Value::Number(99_999.75));
    assert_eq!(reloaded_rebuilt.sheets[0].value(2_000, 1), Value::Number(12_345.5));
    assert_eq!(reloaded_rebuilt.sheets[1].value(3_000, 1), Value::Number(54_321.25));
    assert_eq!(
        reloaded_rebuilt.styles.get(reloaded_rebuilt.sheets[0].style_of(100, 1)).bold,
        true
    );
}

#[test]
fn biff8_multisheet_inplace_patch_filtered_roundtrip_and_parallel_xls_write() {
    let dir = tempfile::tempdir().unwrap();
    let xls_path = dir.path().join("multisheet_biff8.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "PlainBig".into();
    wb.sheets.push(Sheet::new("EditTarget"));
    wb.sheets.push(Sheet::new("Untouched"));

    // Sheet 0: 20,000 unstyled plain cells (>= 16,384) exercising parallel row-band BIFF8
    // serializer and short-string SST fast path (RK, IEEE NUMBER, short/long ASCII & CJK, Bool, Error).
    {
        let s0 = &mut wb.sheets[0];
        for r in 0..4_000u32 {
            s0.set(r, 0, cell_num(r as f64)); // RK integer
            s0.set(r, 1, cell_num((r as f64) * 1.123456789)); // IEEE NUMBER
            s0.set(r, 2, cell_text(&format!("CAT-{}", r % 32))); // repeated short string
            s0.set(r, 3, cell_text(&format!("长名称-部门{}-详细说明字段-{:04}", r % 16, r % 64))); // >32B CJK
            let v = match r % 3 {
                0 => Value::Bool(r % 2 == 0),
                1 => Value::Error(ErrKind::Div0),
                _ => Value::Number(-0.25 * (r as f64)),
            };
            s0.set(r, 4, Cell { value: v, formula: None });
        }
    }

    // Sheet 1: styled formulas + merges (edit target for in-memory CFB patch)
    let mut accent = CellStyle::default();
    accent.bold = true;
    accent.format = "0.00".into();
    let accent_sid = wb.styles.intern(accent);
    {
        let s1 = &mut wb.sheets[1];
        s1.set(0, 0, cell_text("Revenue"));
        s1.set(0, 1, cell_num(1000.0));
        s1.set(0, 2, cell_formula("=B1*1.13"));
        s1.set_style(0, 1, accent_sid);
        s1.set(1, 0, cell_text("Cost"));
        s1.set(1, 1, cell_num(450.0));
        s1.set(1, 2, cell_formula("=B1-B2"));
        s1.merges.push((3, 0, 3, 2));
        s1.set(3, 0, cell_text("MergedHeader"));
    }

    // Sheet 2: untouched sheet with SST strings (including one unique string to later orphan-scrub)
    {
        let s2 = &mut wb.sheets[2];
        s2.set(0, 0, cell_text("KeepUntouched"));
        s2.set(1, 0, cell_text("UniqueOrphanCandidate-XYZ"));
        s2.set(2, 0, cell_num(777.0));
    }

    formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&xls_path, &wb).unwrap();

    // 1) Reload and verify parallel xls_write output across all 3 sheets
    let (mut loaded, diag0) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(diag0.is_complete());
    assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(0.0));
    assert_eq!(loaded.sheets[0].value(3_999, 0), Value::Number(3_999.0));
    assert!((val_num(loaded.sheets[0].value(123, 1)) - 123.0 * 1.123456789).abs() < 1e-9);
    assert_eq!(loaded.sheets[0].value(35, 2), Value::Text("CAT-3".into()));
    assert_eq!(loaded.sheets[0].value(0, 4), Value::Bool(true));
    assert_eq!(loaded.sheets[0].value(1, 4), Value::Error(ErrKind::Div0));
    assert_eq!(loaded.sheets[1].value(0, 2), Value::Number(1130.0));
    assert_eq!(loaded.sheets[2].value(0, 0), Value::Text("KeepUntouched".into()));

    // 2) Edit ONLY Sheet 1 (in-memory CFB patch + StyleEquiv + filtered roundtrip skipping Sheet 0 & 2)
    let mut new_style = CellStyle::default();
    new_style.italic = true;
    new_style.bold = true;
    let new_sid = loaded.styles.intern(new_style);
    loaded.sheets[1].set(0, 1, cell_num(2000.0));
    loaded.sheets[1].set(0, 3, cell_text("NewlyAppendedSST-中文"));
    loaded.sheets[1].set_style(0, 3, new_sid);
    formula::recalc_all(&mut loaded);

    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&xls_path, &loaded).unwrap();
    receipt.apply_to(&mut loaded);

    let (mut after_patch, diag1) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(diag1.is_complete());
    assert_eq!(after_patch.sheets[1].value(0, 1), Value::Number(2000.0));
    assert_eq!(after_patch.sheets[1].value(0, 2), Value::Number(2260.0));
    assert_eq!(after_patch.sheets[1].value(0, 3), Value::Text("NewlyAppendedSST-中文".into()));
    assert!(after_patch.styles.get(after_patch.sheets[1].style_of(0, 3)).italic);
    // Untouched Sheet 0 & Sheet 2 must survive intact
    assert_eq!(after_patch.sheets[0].value(3_999, 0), Value::Number(3_999.0));
    assert_eq!(after_patch.sheets[0].value(1, 4), Value::Error(ErrKind::Div0));
    assert_eq!(after_patch.sheets[2].value(0, 0), Value::Text("KeepUntouched".into()));

    // 3) Overwrite unique string on Sheet 2 and verify reload fidelity
    after_patch.sheets[2].set(1, 0, cell_num(888.0));
    let receipt2 = sheetcore::xlsx::save_atomic_with_receipt(&xls_path, &after_patch).unwrap();
    receipt2.apply_to(&mut after_patch);
    let (after_orphan, diag2) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(diag2.is_complete());
    assert_eq!(after_orphan.sheets[2].value(1, 0), Value::Number(888.0));
    assert_eq!(after_orphan.sheets[2].value(0, 0), Value::Text("KeepUntouched".into()));
    assert_eq!(after_orphan.sheets[0].value(2_500, 2), Value::Text("CAT-4".into()));

    // 4) Native BIFF8 in-memory CFB patcher + StyleEquiv + filtered roundtrip on real repo fixture
    let fixture = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/xls-m0/wps_invoice_ledger.xls"
    ));
    let patched_xls = dir.path().join("native_biff8_patch.xls");
    std::fs::copy(fixture, &patched_xls).unwrap();
    let mut native_wb = sheetcore::xlsx::load(&patched_xls).unwrap();
    assert!(
        native_wb.biff8_source.is_some(),
        "repo fixture must activate native BIFF8 container preservation"
    );
    let orig_last_sheet_cell = native_wb
        .sheets
        .last()
        .and_then(|s| s.get(0, 0))
        .map(|c| c.into_owned());
    let mut patch_style = CellStyle::default();
    patch_style.bold = true;
    patch_style.italic = true;
    let patch_sid = native_wb.styles.intern(patch_style);
    native_wb.sheets[0].set(40, 0, cell_text("BIFF8-InMemPatch-校验"));
    native_wb.sheets[0].set_style(40, 0, patch_sid);
    let r_native1 = sheetcore::xlsx::save_atomic_with_receipt(&patched_xls, &native_wb).unwrap();
    r_native1.apply_to(&mut native_wb);
    assert!(native_wb.biff8_source.is_some());

    // Consecutive Save #2 on patched native BIFF8 container
    native_wb.sheets[0].set(41, 0, cell_num(42_195.5));
    let r_native2 = sheetcore::xlsx::save_atomic_with_receipt(&patched_xls, &native_wb).unwrap();
    r_native2.apply_to(&mut native_wb);
    assert!(native_wb.biff8_source.is_some());

    let reopened_native = sheetcore::xlsx::load(&patched_xls).unwrap();
    assert_eq!(
        reopened_native.sheets[0].value(40, 0),
        Value::Text("BIFF8-InMemPatch-校验".into())
    );
    assert!(reopened_native.styles.get(reopened_native.sheets[0].style_of(40, 0)).italic);
    assert_eq!(reopened_native.sheets[0].value(41, 0), Value::Number(42_195.5));
    if let Some(expected_last) = orig_last_sheet_cell {
        if reopened_native.sheets.len() > 1 {
            assert_eq!(
                reopened_native.sheets.last().unwrap().value(0, 0),
                expected_last.value
            );
        }
    }
}

#[test]
fn crypto_agile_and_standard_parallel_hmac_kdf_and_async_retain_roundtrip() {
    // 1) Large (> 64 KiB) payload exercises parallel HMAC-SHA512 + parallel AES segment decrypt
    //    and zero-alloc KDF fast paths across SHA-1, SHA-256, SHA-384, SHA-512, and Standard AES-128.
    let plain: Vec<u8> = (0..160_000usize)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xFF) as u8)
        .collect();
    let pw = "Cellan#2026-密码";

    for (bits, hash) in [
        (128u32, "SHA1"),
        (192u32, "SHA256"),
        (256u32, "SHA384"),
        (256u32, "SHA512"),
    ] {
        let enc = crypto::encrypt_agile_bytes_with(&plain, pw, bits, hash, 1000).unwrap();
        let dec = crypto::decrypt_bytes(&enc, pw).unwrap();
        assert_eq!(dec, plain, "Agile AES-{bits}/{hash} roundtrip mismatch");
        assert!(
            crypto::decrypt_bytes(&enc, "wrong-password").is_err(),
            "Agile AES-{bits}/{hash} must reject wrong password"
        );
        // Flip 1 byte in encrypted payload region -> fail-closed HMAC check must reject!
        let mut tampered = enc.clone();
        let pos = tampered.len() - 4096;
        tampered[pos] ^= 0x01;
        assert!(
            crypto::decrypt_bytes(&tampered, pw).is_err(),
            "Agile AES-{bits}/{hash} must fail closed on tampered ciphertext"
        );
    }

    // Standard AES-128 / SHA-1 (50k spin KDF)
    let std_enc = crypto::encrypt_standard_bytes(&plain[..20_000], pw).unwrap();
    let std_dec = crypto::decrypt_bytes(&std_enc, pw).unwrap();
    assert_eq!(std_dec, &plain[..20_000]);
    assert!(crypto::decrypt_bytes(&std_enc, "wrong-password").is_err());

    // 2) End-to-end encrypted .xlsx load (async baseline retain) -> edit -> delta save -> reload
    let dir = tempfile::tempdir().unwrap();
    let enc_path = dir.path().join("encrypted_async_retain.xlsx");
    let mut wb = Workbook::new_blank();
    wb.encryption = Some(EncryptionSettings::new(pw));
    for r in 0..2_000u32 {
        wb.sheets[0].set(r, 0, cell_num(r as f64));
        wb.sheets[0].set(r, 1, cell_text(&format!("Row-{r:04}")));
        wb.sheets[0].set(r, 2, cell_formula(&format!("=A{}*3", r + 1)));
    }
    formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&enc_path, &wb).unwrap();

    let (mut loaded, diag0) = sheetcore::xlsx::load_with_password_diag(&enc_path, pw).unwrap();
    assert!(diag0.is_complete());
    assert_eq!(loaded.sheets[0].value(1_999, 2), Value::Number(5_997.0));

    loaded.sheets[0].set(500, 0, cell_num(10_000.0));
    formula::recalc_all(&mut loaded);
    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&enc_path, &loaded).unwrap();
    assert!(receipt.used_cell_delta, "encrypted edit after async retain must use delta save");

    let (reloaded, diag1) = sheetcore::xlsx::load_with_password_diag(&enc_path, pw).unwrap();
    assert!(diag1.is_complete());
    assert_eq!(reloaded.sheets[0].value(500, 0), Value::Number(10_000.0));
    assert_eq!(reloaded.sheets[0].value(500, 2), Value::Number(30_000.0));
    assert_eq!(reloaded.sheets[0].value(1_999, 1), Value::Text("Row-1999".into()));
}

#[test]
fn sort_order_specialized_paths_and_prefix_tiebreak_parity() {
    // 1) Pure numeric (asc + desc + negative zero + tie stability)
    {
        let mut sh = Sheet::new("Num");
        let vals = [10.0, -5.0, 0.0, 10.0, -0.0, 2.5, -100.0];
        for (i, &v) in vals.iter().enumerate() {
            sh.set(i as u32, 0, cell_num(v));
            sh.set(i as u32, 1, cell_num(i as f64));
        }
        sort_range(&mut sh, 0, 0, 6, 1, 0, true).unwrap();
        let got: Vec<f64> = (0..7).map(|r| val_num(sh.value(r, 0))).collect();
        assert_eq!(got, vec![-100.0, -5.0, 0.0, 0.0, 2.5, 10.0, 10.0]);
        // Stability check: original row 0 precedes original row 3 for tied 10.0
        assert_eq!(sh.value(5, 1), Value::Number(0.0));
        assert_eq!(sh.value(6, 1), Value::Number(3.0));

        sort_range(&mut sh, 0, 0, 6, 1, 0, false).unwrap();
        let got_desc: Vec<f64> = (0..7).map(|r| val_num(sh.value(r, 0))).collect();
        assert_eq!(got_desc, vec![10.0, 10.0, 2.5, 0.0, 0.0, -5.0, -100.0]);
    }

    // 2) Pure ASCII text >= 1,200 rows exercising text_reserved + byte-8 prefix tiebreak
    //    (including shared 8-byte prefixes, 7-byte vs 8-byte null-byte edge, case-insensitive ties)
    {
        let mut sh = Sheet::new("Ascii");
        let n = 1_200u32;
        for r in 0..n {
            let key = match r {
                0 => "PREFIX8-ZZZ".to_string(),
                1 => "PREFIX8-AAA".to_string(),
                2 => "prefix8-aaa".to_string(),
                3 => "PREFIX7".to_string(),
                4 => "PREFIX7\0".to_string(),
                _ => format!("PREFIX8-{:04}", n - r),
            };
            sh.set(r, 0, cell_text(&key));
            sh.set(r, 1, cell_num(r as f64));
        }
        sort_range(&mut sh, 0, 0, n - 1, 1, 0, true).unwrap();
        // PREFIX7 (7B) must precede PREFIX7\0 (8B), which precedes PREFIX8-*
        assert_eq!(sh.value(0, 0), Value::Text("PREFIX7".into()));
        assert_eq!(sh.value(1, 0), Value::Text("PREFIX7\0".into()));
        // Verify monotonically non-decreasing case-insensitive byte order across all 1,200 rows
        for r in 1..n {
            let prev = sh.value(r - 1, 0).as_str().unwrap().to_ascii_lowercase();
            let curr = sh.value(r, 0).as_str().unwrap().to_ascii_lowercase();
            assert!(prev <= curr, "unsorted at row {r}: {prev:?} > {curr:?}");
        }
        // Case-insensitive tie stability: row 1 ("PREFIX8-AAA") must precede row 2 ("prefix8-aaa")
        let pos1 = (0..n).find(|&r| sh.value(r, 1) == Value::Number(1.0)).unwrap();
        let pos2 = (0..n).find(|&r| sh.value(r, 1) == Value::Number(2.0)).unwrap();
        assert_eq!(pos1 + 1, pos2);
    }

    // 3) Mixed types + blanks (blanks always last for both asc and desc) + Chinese Pinyin
    {
        let mut sh = Sheet::new("Mixed");
        sh.set(0, 0, cell_text("张"));
        sh.set(1, 0, cell_num(42.0));
        // row 2 left empty
        sh.set(3, 0, cell_text("阿"));
        sh.set(4, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(5, 0, Cell { value: Value::Error(ErrKind::Na), formula: None });

        sort_range(&mut sh, 0, 0, 5, 0, 0, true).unwrap();
        assert_eq!(sh.value(0, 0), Value::Number(42.0));
        assert_eq!(sh.value(1, 0), Value::Text("阿".into()));
        assert_eq!(sh.value(2, 0), Value::Text("张".into()));
        assert_eq!(sh.value(3, 0), Value::Bool(true));
        assert_eq!(sh.value(4, 0), Value::Error(ErrKind::Na));
        assert_eq!(sh.value(5, 0), Value::Empty);

        sort_range(&mut sh, 0, 0, 5, 0, 0, false).unwrap();
        assert_eq!(sh.value(5, 0), Value::Empty, "blanks must stay last in descending sort");
        assert_eq!(sh.value(2, 0), Value::Text("张".into()));
        assert_eq!(sh.value(3, 0), Value::Text("阿".into()));
    }
}

#[test]
fn undo_dense_cow_batch_and_chain_d_87_op_session_roundtrip() {
    // Part A: Dense 20,000-cell (> COW_BATCH_THRESHOLD) capture/finish/push -> parallel CowBatch
    // tested on BOTH a blank starting sheet and a non-blank starting sheet.
    let mut wb = Workbook::new_blank();
    let rows = 2_000u32;
    let cols = 10u32;
    let keys = undo::rect_keys(0, 0, rows - 1, cols - 1);
    let mut stack = UndoStack::new();

    // A1: Blank sheet -> dense mixed paste
    let before1 = undo::capture(&wb.sheets[0], 0, &keys);
    for r in 0..rows {
        for c in 0..cols {
            let cell = match c % 4 {
                0 => cell_num((r * cols + c) as f64),
                1 => cell_text(&format!("T{r}_{c}")),
                2 => cell_formula(&format!("=A{}+1", r + 1)),
                _ => cell_num(-(r as f64) * 0.5),
            };
            wb.sheets[0].set(r, c, cell);
            if r % 20 == 0 && c == 0 {
                wb.sheets[0].set_style(r, c, 1);
            }
        }
    }
    let deltas1 = undo::finish(before1, &wb.sheets[0]);
    assert_eq!(deltas1.len(), (rows * cols) as usize);
    stack.push(Action {
        label: "DensePasteBlank".into(),
        deltas: deltas1,
        focus: (0, 0, 0),
        snap_before: None,
        snap_after: None,
        by_site: 0,
        shapes: None,
        pictures: None,
        merges: None,
        refresh_sizes: None,
    });

    // A2: Non-blank sheet -> dense overwrite + partial clears
    let before2 = undo::capture(&wb.sheets[0], 0, &keys);
    for r in 0..rows {
        for c in 0..cols {
            if (r + c) % 5 == 0 {
                wb.sheets[0].set(r, c, Cell::default());
            } else {
                wb.sheets[0].set(r, c, cell_num((r * 100 + c) as f64));
            }
        }
    }
    let deltas2 = undo::finish(before2, &wb.sheets[0]);
    stack.push(Action {
        label: "DenseOverwrite".into(),
        deltas: deltas2,
        focus: (0, 0, 0),
        snap_before: None,
        snap_after: None,
        by_site: 0,
        shapes: None,
        pictures: None,
        merges: None,
        refresh_sizes: None,
    });

    // Undo A2 -> verify A1 state restored bit-exact
    let u2 = stack.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
    assert_eq!(u2.label, "DenseOverwrite");
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(0.0));
    assert_eq!(wb.sheets[0].value(100, 1), Value::Text("T100_1".into()));
    assert_eq!(wb.sheets[0].formula_of(500, 2), Some("=A501+1"));
    assert_eq!(wb.sheets[0].style_of(20, 0), 1);

    // Undo A1 -> verify blank sheet restored bit-exact
    let u1 = stack.undo(&mut wb.sheets, |_, _, _, _| true).unwrap();
    assert_eq!(u1.label, "DensePasteBlank");
    assert_eq!(wb.sheets[0].len(), 0);
    assert_eq!(wb.sheets[0].style_of(20, 0), 0);

    // Redo A1 & A2 -> verify final state restored bit-exact
    stack.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
    assert_eq!(wb.sheets[0].value(100, 1), Value::Text("T100_1".into()));
    stack.redo(&mut wb.sheets, |_, _, _, _| true).unwrap();
    assert!(wb.sheets[0].get(0, 0).is_none());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(1.0));

    // Part B: Full 87-op Chain-D-like session (6 Pivot + 4 Chart + 64 Shape + 13 Cell)
    let mut wb_d = Workbook::new_blank();
    for i in 0..24u32 {
        let mut tb = TextBox::default();
        tb.id = i + 2;
        tb.name = format!("Shape-{i}");
        tb.text = format!("Text-{i}");
        wb_d.sheets[0].textboxes.push(tb);
    }
    for i in 0..4usize {
        let mut ch = Chart::default();
        ch.title = format!("C{i}");
        ch.series.push(Series {
            name: format!("S{i}"),
            cats: vec!["A".into(), "B".into()],
            vals: vec![1.0 + i as f64, 2.0 + i as f64],
            ..Default::default()
        });
        wb_d.sheets[0].charts.push(ch);
    }
    let spec = PivotSpec2 {
        source: (0, 0, 500, 3),
        rows: Vec::new(),
        cols: Vec::new(),
        values: Vec::new(),
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let pivot = PivotTableModel::new("P1".into(), "Sheet1".into(), None, 0, (10, 0), spec);
    wb_d.pivots.push(pivot.clone());

    let init_shapes = wb_d.sheets[0].textboxes.clone();
    let init_charts = wb_d.sheets[0].charts.clone();
    let mut stack_d = UndoStack::new();
    let mut pivot_step_indices = Vec::new();

    // 6 Pivot ops (each 400 cell deltas)
    for p in 0..6u32 {
        let mut deltas = Vec::with_capacity(400);
        for r in 10..410u32 {
            let before = wb_d.sheets[0].get(r, 0).map(|c| c.into_owned()).unwrap_or_default();
            let after = cell_num((p * 1000 + r) as f64);
            wb_d.sheets[0].set(r, 0, after.clone());
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: 0,
                before,
                after,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
        }
        let edit = PivotUndoEdit {
            relocation: None,
            target_sheet: 0,
            inserted_sheets: Vec::new(),
            deltas,
            col_widths: Vec::new(),
            linked_charts: Vec::new(),
            pivots_before: vec![pivot.clone()],
            pivots_after: vec![pivot.clone()],
            removed_before: Vec::new(),
            removed_after: Vec::new(),
        };
        let commit = TxCommit::from_delta(
            format!("Pivot-{p}"),
            (0, 10, 0),
            TxDelta::Pivot(Box::new(edit)),
            TxEffects {
                recalc: RecalcScope::Full,
                invalidate_deps: false,
                invalidate_render_caches: true,
                coord_changed: false,
                structural: false,
                detached_sources: false,
                revision_deltas: Default::default(),
                touched_sheets: vec![0],
                new_focus: None,
                external_ref_changes: Vec::new(),
            },
            0,
        );
        stack_d.push_tx(commit);
        pivot_step_indices.push(stack_d.depth().0 - 1);
    }

    // 4 Chart ops
    for i in 0..4usize {
        let before = wb_d.sheets[0].charts.clone();
        wb_d.sheets[0].charts[i].title = format!("C{i}-edited");
        let after = wb_d.sheets[0].charts.clone();
        stack_d.push_chart_edit(
            format!("Chart-{i}"),
            (0, 0, 0),
            ChartUndoEdit {
                sheet: 0,
                charts_before: before,
                charts_after: after,
                deleted_before: Vec::new(),
                deleted_after: Vec::new(),
            },
        );
    }

    // 64 Shape ops
    for i in 0..64usize {
        let before = wb_d.sheets[0].textboxes.clone();
        wb_d.sheets[0].textboxes[i % 24].from.1 += 1000;
        let after = wb_d.sheets[0].textboxes.clone();
        stack_d.push(Action {
            label: format!("Shape-{i}"),
            deltas: Vec::new(),
            focus: (0, 0, 0),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: Some(ShapeEdit { sheet: 0, before, after }),
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
    }

    // 13 Cell ops
    for i in 0..13u32 {
        let before = wb_d.sheets[0].get(i, 5).map(|c| c.into_owned()).unwrap_or_default();
        let after = cell_text(&format!("Note-{i}"));
        wb_d.sheets[0].set(i, 5, after.clone());
        stack_d.push(Action {
            label: format!("Cell-{i}"),
            deltas: vec![CellDelta {
                sheet: 0,
                row: i,
                col: 5,
                before,
                after,
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            focus: (0, i, 5),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
    }

    assert_eq!(stack_d.depth(), (87, 0));
    let final_shapes = wb_d.sheets[0].textboxes.clone();
    let final_charts = wb_d.sheets[0].charts.clone();

    // Full 87-step undo + peek_pivot_undo verification
    for step in (0..87usize).rev() {
        if pivot_step_indices.contains(&step) {
            assert!(stack_d.peek_pivot_undo(false).is_some());
        }
        stack_d.undo_workbook(&mut wb_d, |_, _, _, _| true).unwrap();
    }
    assert_eq!(stack_d.depth(), (0, 87));
    assert_eq!(wb_d.sheets[0].textboxes, init_shapes);
    assert_eq!(wb_d.sheets[0].charts, init_charts);
    assert!(wb_d.sheets[0].get(10, 0).is_none());
    assert!(wb_d.sheets[0].get(0, 5).is_none());

    // Full 87-step redo + peek_pivot_undo verification
    for step in 0..87usize {
        if pivot_step_indices.contains(&step) {
            assert!(stack_d.peek_pivot_undo(true).is_some());
        }
        stack_d.redo_workbook(&mut wb_d, |_, _, _, _| true).unwrap();
    }
    assert_eq!(stack_d.depth(), (87, 0));
    assert_eq!(wb_d.sheets[0].textboxes, final_shapes);
    assert_eq!(wb_d.sheets[0].charts, final_charts);
    assert_eq!(wb_d.sheets[0].value(10, 0), Value::Number(5010.0));
    assert_eq!(wb_d.sheets[0].value(12, 5), Value::Text("Note-12".into()));
}
