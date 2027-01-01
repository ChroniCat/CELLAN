//! Comprehensive unit & regression tests for Problem 1a (shared formula template storage &
//! template-level structural rewrite) and Problem 1b (`NumberSlab` sparse state,
//! `NumericWithExceptions` compact representation + fast numeric paths, and `DictText` tuning).

use super::*;
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::refs::{Axis as TxAxis, SharedFormulaTemplate};
use crate::structural::{Structural, apply_structural_wb, delete_row_intervals_wb};
use crate::transform::CoordTransform;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

fn frm(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(Arc::from(f)),
    }
}

fn temp_file(tag: &str, ext: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "cellan_p1_slab_{}_{}_{}.{}",
        std::process::id(),
        n,
        tag,
        ext
    ))
}

fn write_minimal_xlsx(path: &std::path::Path, sheet_xml: &str) {
    let file = std::fs::File::create(path).expect("create xlsx");
    let mut zw = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    zw.start_file("[Content_Types].xml", opts).unwrap();
    zw.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#,
    )
    .unwrap();

    zw.start_file("_rels/.rels", opts).unwrap();
    zw.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
    )
    .unwrap();

    zw.start_file("xl/workbook.xml", opts).unwrap();
    zw.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#,
    )
    .unwrap();

    zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
    zw.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
    )
    .unwrap();

    zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
    zw.write_all(sheet_xml.as_bytes()).unwrap();
    zw.finish().unwrap();
}

fn assert_all_sheets_formulas_equal(label: &str, shared_wb: &Workbook, oracle_wb: &Workbook) {
    assert_eq!(
        shared_wb.sheets.len(),
        oracle_wb.sheets.len(),
        "{label}: sheet count mismatch"
    );
    for (si, (sh_s, sh_o)) in shared_wb.sheets.iter().zip(&oracle_wb.sheets).enumerate() {
        assert_eq!(
            sh_s.formula_count(),
            sh_o.formula_count(),
            "{label}: sheet[{si}] '{}' formula count mismatch",
            sh_s.name
        );
        let mut s_cells: Vec<(u32, u32, String)> = sh_s
            .formula_cells()
            .map(|(k, v)| (k.row, k.col, v.formula_ref().unwrap().as_cow().into_owned()))
            .collect();
        let mut o_cells: Vec<(u32, u32, String)> = sh_o
            .formula_cells()
            .map(|(k, v)| (k.row, k.col, v.formula_ref().unwrap().as_cow().into_owned()))
            .collect();
        s_cells.sort_unstable();
        o_cells.sort_unstable();
        assert_eq!(
            s_cells.len(),
            o_cells.len(),
            "{label}: sheet[{si}] formula vec len mismatch"
        );
        for (a, b) in s_cells.iter().zip(&o_cells) {
            if a != b {
                panic!(
                    "{label}: sheet[{si}] '{}' mismatch at shared={a:?} vs oracle={b:?}",
                    sh_s.name
                );
            }
        }
    }
}

fn assert_no_shared_materialization(label: &str, wb: &Workbook) {
    for sh in &wb.sheets {
        for (_, page) in sh.cells.iter_pages() {
            for col in page.cols.iter_nonempty_cols(0, crate::sync::MAX_COLS - 1) {
                let slab = page.cols.get(col).unwrap();
                if let ColSlab::Mixed(cs) = slab.as_ref() {
                    if let MixedSlabRepr::Shared(shared) = &cs.repr {
                        assert!(
                            !shared.has_materialized_formulas(),
                            "{label}: SharedFormulaSlab on sheet '{}' materialized formula_cache!",
                            sh.name
                        );
                    }
                }
            }
        }
    }
}

fn assert_f64_near(label: &str, got: Option<f64>, expected: f64) {
    let g = got.unwrap_or_else(|| panic!("{label}: expected Number({expected}), got None"));
    assert!(
        (g - expected).abs() <= 1e-6 * expected.abs().max(1.0),
        "{label}: expected {expected}, got {g}"
    );
}

/// Sum deduplicated heap payload bytes across all pure `ColSlab::Numbers` slabs in one or more stores.
/// Unlike `Store::total_cell_heap_bytes()` (which only counts string/formula bytes and returns 0
/// for numeric slabs), this directly measures `NumberSlab` payload allocations and deduplicates
/// CoW-shared `Arc<ColSlab>` instances by pointer identity.
fn deduplicated_numeric_slab_payload_bytes(stores: &[&Store]) -> usize {
    let mut seen = std::collections::HashSet::<usize>::new();
    let mut total = 0usize;
    for store in stores {
        for (_, page) in store.iter_pages() {
            for (_, slab) in page.cols.iter_entries() {
                if seen.insert(Arc::as_ptr(slab) as usize) {
                    if let ColSlab::Numbers(ns) = slab.as_ref() {
                        total += ns.heap_payload_bytes();
                    }
                }
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// 1b-1. NumberSlab sparse state & transition lifecycle
// ---------------------------------------------------------------------------

#[test]
fn p1b_number_slab_sparse_and_transitions() {
    // 1) Writing 1 number at row offset 255 stays Sparse and allocates <= 64 B (NOT 2,048 B!).
    let mut store = Store::default();
    store.set(255, 0, num(42.5));
    let slab = store.page(0).unwrap().cols.get(0).unwrap();
    match slab.as_ref() {
        ColSlab::Numbers(ns) => {
            assert!(ns.is_sparse(), "1 number at offset 255 must stay Sparse");
            assert!(!ns.is_materialized());
            assert!(
                ns.heap_payload_bytes() <= 64,
                "sparse 1-cell NumberSlab must use <= 64 B, got {} B",
                ns.heap_payload_bytes()
            );
            assert_eq!(ns.get_present(255), 42.5);
            assert_eq!(ns.contiguous_slice(255, 256), Some(&[42.5][..]));
        }
        other => panic!("expected ColSlab::Numbers, got {other:?}"),
    }

    // 2) 512 single-cell offset-255 slabs allocate way less than 1 MiB dense (512 * 2048 B = 1 MiB).
    let mut wide = Store::default();
    let mut dense_control = Store::default();
    for p in 0..8u32 {
        for c in 0..64u32 {
            let base = p * PAGE_ROWS;
            wide.set(base + 255, c, num((p * 64 + c) as f64));
            // Dense control: 33 items per slab (offsets 0..32 + 255) -> upgrades to 256-slot Dense f64 Vec.
            for off in 0..32u32 {
                dense_control.set(base + off, c, num((p * 64 + c + off) as f64));
            }
            dense_control.set(base + 255, c, num((p * 64 + c) as f64));
        }
    }
    let sparse_payload = deduplicated_numeric_slab_payload_bytes(&[&wide]);
    let dense_payload = deduplicated_numeric_slab_payload_bytes(&[&dense_control]);
    assert!(
        sparse_payload > 0 && sparse_payload < 64 * 1024,
        "512 sparse 1-cell NumberSlabs heap payload should be in (0, 64 KiB), got {sparse_payload} B"
    );
    assert!(
        dense_payload >= 512 * 2048,
        "512 dense 33-item NumberSlabs control should allocate >= 1 MiB (512 * 2048 B), got {dense_payload} B"
    );
    assert!(
        dense_payload >= sparse_payload * 16,
        "dense control ({dense_payload} B) must be >= 16x larger than sparse ({sparse_payload} B)"
    );

    // 3) Up to 32 numbers stays Sparse; 33rd upgrades to Dense; deleting down to 16 demotes back.
    let mut rows: Vec<u32> = (0..31).map(|i| i * 8).collect();
    rows.push(255); // already set, total 32 unique rows
    for &r in &rows {
        store.set(r, 0, num(r as f64 + 0.25));
    }
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Numbers(ns) => {
            assert!(ns.is_sparse(), "32 numbers must stay Sparse");
            assert!(!ns.is_materialized());
            for &r in &rows {
                assert_eq!(ns.get_present(r as usize), r as f64 + 0.25);
            }
        }
        other => panic!("expected Numbers, got {other:?}"),
    }

    // 33rd number upgrades to Dense
    store.set(1, 0, num(1.25));
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Numbers(ns) => {
            assert!(ns.is_dense(), "33rd number must upgrade to Dense");
            assert_eq!(ns.get_present(1), 1.25);
            assert_eq!(ns.get_present(255), 255.25);
        }
        other => panic!("expected Numbers, got {other:?}"),
    }

    // Delete 16 numbers -> 17 left -> hysteresis keeps Dense
    for &r in &rows[..16] {
        store.remove(r, 0);
    }
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Numbers(ns) => {
            assert!(ns.is_dense(), "17 numbers should keep Dense (hysteresis)");
        }
        other => panic!("expected Numbers, got {other:?}"),
    }

    // Delete 1 more -> 16 left -> demotes back to Sparse
    store.remove(rows[16], 0);
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Numbers(ns) => {
            assert!(ns.is_sparse(), "16 numbers must demote back to Sparse");
            assert!(!ns.is_materialized());
            assert_eq!(ns.get_present(1), 1.25);
            for &r in &rows[17..] {
                assert_eq!(ns.get_present(r as usize), r as f64 + 0.25);
            }
        }
        other => panic!("expected Numbers, got {other:?}"),
    }

    // Remove remaining -> slab disappears cleanly
    store.remove(1, 0);
    for &r in &rows[17..] {
        store.remove(r, 0);
    }
    assert!(store.is_empty());
}

// ---------------------------------------------------------------------------
// 1b-2. NumericWithExceptions lifecycle & memory compactness
// ---------------------------------------------------------------------------

#[test]
fn p1b_numeric_with_exceptions_value_and_mixed_slab_lifecycle() {
    let mut store = Store::default();
    for r in 0..256u32 {
        store.set(r, 0, num(r as f64 + 1.0));
    }
    assert!(matches!(
        store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
        ColSlab::Numbers(_)
    ));

    // Row 0 header string -> ValueSlab::NumericWithExceptions (NOT ValueSlab::Dense 6,144 B!)
    store.set(0, 0, txt("Amount"));
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Values(vs) => {
            assert!(
                matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_)),
                "expected ValueSlabRepr::NumericWithExceptions, got {:?}",
                vs.repr
            );
            assert!(!vs.is_materialized());
            assert!(
                vs.heap_payload_bytes() < 2_600,
                "Value NumericWithExceptions payload must stay compact (< 2,600 B), got {}",
                vs.heap_payload_bytes()
            );
            assert_eq!(vs.get_val_cow(0).unwrap().as_ref(), &Value::text("Amount"));
            assert_eq!(vs.get_f64(1), Some(2.0));
            assert_eq!(vs.get_f64(255), Some(256.0));
        }
        other => panic!("expected ColSlab::Values, got {other:?}"),
    }

    // Row 255 subtotal formula -> MixedSlab::NumericWithExceptions (NOT MixedSlab::Dense 10,240 B!)
    store.set(255, 0, frm("=SUM(A2:A255)"));
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Mixed(cs) => {
            assert!(
                matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_)),
                "expected MixedSlabRepr::NumericWithExceptions, got {:?}",
                cs.repr
            );
            assert!(!cs.is_materialized());
            assert!(
                cs.heap_payload_bytes() < 3_200,
                "Mixed NumericWithExceptions payload must stay compact (< 3,200 B), got {}",
                cs.heap_payload_bytes()
            );
            assert_eq!(cs.formula_ref_of(255).unwrap().as_cow(), "=SUM(A2:A255)");
            assert_eq!(cs.get_f64(1), Some(2.0));
            assert_eq!(cs.get_f64(254), Some(255.0));
        }
        other => panic!("expected ColSlab::Mixed, got {other:?}"),
    }

    // Add 14 more text exceptions (total 16) -> still NumericWithExceptions
    for i in 1..=14u32 {
        store.set(i * 10, 0, txt(&format!("Sub{i}")));
    }
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Mixed(cs) => {
            assert!(
                matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_)),
                "16 exceptions must stay NumericWithExceptions"
            );
        }
        other => panic!("expected ColSlab::Mixed, got {other:?}"),
    }

    // 17th exception -> upgrades smoothly to MixedSlabRepr::Dense
    store.set(155, 0, txt("Overflow17"));
    match store.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Mixed(cs) => {
            assert!(
                matches!(cs.repr, MixedSlabRepr::Dense(_)),
                "17th exception must upgrade to Dense"
            );
            assert_eq!(cs.get_f64(1), Some(2.0));
            assert_eq!(cs.formula_ref_of(255).unwrap().as_cow(), "=SUM(A2:A255)");
        }
        other => panic!("expected ColSlab::Mixed, got {other:?}"),
    }

    // Replace all non-number exceptions with numbers -> demotes cleanly back to ColSlab::Numbers!
    store.set(0, 0, num(1.0));
    store.set(255, 0, num(256.0));
    store.set(155, 0, num(156.0));
    for i in 1..=14u32 {
        store.set(i * 10, 0, num((i * 10 + 1) as f64));
    }
    assert!(
        matches!(
            store.page(0).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Numbers(_)
        ),
        "clearing all exceptions must demote slab back to ColSlab::Numbers"
    );
}

// ---------------------------------------------------------------------------
// 1b-3. NumericWithExceptions fast numeric paths (agg, SUMPRODUCT, COUNTIF, lookup, array)
// ---------------------------------------------------------------------------

#[test]
fn p1b_numeric_with_exceptions_fast_paths_and_parity() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Col A: row 0 text header + rows 1..=254 numbers (1..=254) + row 255 formula =SUM(A2:A255)
        sh.set(0, 0, txt("Amount"));
        for r in 1..=254u32 {
            sh.set(r, 0, num(r as f64));
        }
        sh.set(255, 0, frm("=SUM(A2:A255)"));

        // Col B: row 0 text header + rows 1..=254 numbers (2*r) + row 255 number 10.0 -> ValueSlab::NumericWithExceptions
        sh.set(0, 1, txt("Weight"));
        for r in 1..=254u32 {
            sh.set(r, 1, num((r * 2) as f64));
        }
        sh.set(255, 1, num(10.0));

        // Col C (lookup keys): row 0 "Key", rows 1..=254 = 1000+r, row 255 = "Total" -> ValueSlab::NumericWithExceptions
        // Col D (lookup vals): row 0 "Val", rows 1..=254 = 10*r, row 255 = 0.0 -> ValueSlab::NumericWithExceptions
        sh.set(0, 2, txt("Key"));
        sh.set(0, 3, txt("Val"));
        for r in 1..=254u32 {
            sh.set(r, 2, num((1000 + r) as f64));
            sh.set(r, 3, num((10 * r) as f64));
        }
        sh.set(255, 2, txt("Total"));
        sh.set(255, 3, num(0.0));

        // Col E: 20,000 rows (79 pages > 64-page parallel COUNTIF threshold!) with header at row 0 and formula at row 19999
        sh.set(0, 4, txt("BigAmt"));
        for r in 1..=19_998u32 {
            sh.set(r, 4, num(r as f64));
        }
        sh.set(19_999, 4, frm("=SUM(E2:E19999)"));

        // Formulas testing every fast path in Col G (col 6)
        sh.set(0, 6, frm("=SUM(A1:A255)"));
        sh.set(1, 6, frm("=SUM(A2:A255)"));
        sh.set(2, 6, frm("=SUM(A1:A256)"));
        sh.set(3, 6, frm("=AVERAGE(A1:A255)"));
        sh.set(4, 6, frm("=AVERAGE(A1:A256)"));
        sh.set(5, 6, frm("=MIN(A1:A255)"));
        sh.set(6, 6, frm("=MAX(A1:A256)"));
        sh.set(7, 6, frm("=COUNT(A1:A256)"));
        sh.set(8, 6, frm("=COUNTA(A1:A256)"));
        sh.set(9, 6, frm("=PRODUCT(B2:B6)"));
        sh.set(10, 6, frm("=SUMPRODUCT(A2:A255,B2:B255)"));
        sh.set(11, 6, frm("=SUMPRODUCT(A1:A256,B1:B256)"));
        sh.set(12, 6, frm("=COUNTIF(A1:A256,\">100\")"));
        sh.set(13, 6, frm("=COUNTIF(A1:A256,\"Amount\")"));
        sh.set(14, 6, frm("=COUNTIF(B1:B255,\"<=20\")"));
        sh.set(15, 6, frm("=COUNTIF(E1:E20000,\">5000\")"));
        sh.set(16, 6, frm("=COUNTIF(E1:E20000,\"BigAmt\")"));
        sh.set(17, 6, frm("=VLOOKUP(1150,C1:D256,2,FALSE)"));
        sh.set(18, 6, frm("=MATCH(1150,C1:C256,0)"));
        sh.set(19, 6, frm("=SUMIFS(B1:B255,C1:C255,\">1100\")"));
        sh.set(20, 6, frm("=SUM((A2:A255>100)*B2:B255)"));
        sh.set(21, 6, frm("=SUM((B1:B255>100)*1)"));
    }

    // Verify compact slab representations BEFORE recalc
    {
        let p0 = wb.sheets[0].cells.page(0).unwrap();
        assert!(matches!(
            p0.cols.get(0).unwrap().as_ref(),
            ColSlab::Mixed(cs) if matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_))
        ));
        assert!(matches!(
            p0.cols.get(1).unwrap().as_ref(),
            ColSlab::Values(vs) if matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_))
        ));
        assert!(matches!(
            p0.cols.get(2).unwrap().as_ref(),
            ColSlab::Values(vs) if matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_))
        ));
        assert!(matches!(
            p0.cols.get(4).unwrap().as_ref(),
            ColSlab::Values(vs) if matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_))
        ));
    }

    crate::formula::recalc_all(&mut wb);

    let sh = &wb.sheets[0];
    let sum_1_254: f64 = (1..=254u64).sum::<u64>() as f64; // 32_385
    let sum_sq_x2: f64 = (1..=254u64).map(|r| r * (2 * r)).sum::<u64>() as f64;
    let sum_b_gt100: f64 = (101..=254u64).map(|r| 2 * r).sum::<u64>() as f64;
    let sum_b_c_gt1100: f64 = (101..=254u64).map(|r| 2 * r).sum::<u64>() as f64;

    assert_f64_near("A256 subtotal", sh.get_f64(255, 0), sum_1_254);
    assert_f64_near("SUM(A1:A255)", sh.get_f64(0, 6), sum_1_254);
    assert_f64_near("SUM(A2:A255)", sh.get_f64(1, 6), sum_1_254);
    assert_f64_near("SUM(A1:A256)", sh.get_f64(2, 6), sum_1_254 * 2.0);
    assert_f64_near("AVERAGE(A1:A255)", sh.get_f64(3, 6), sum_1_254 / 254.0);
    assert_f64_near(
        "AVERAGE(A1:A256)",
        sh.get_f64(4, 6),
        (sum_1_254 * 2.0) / 255.0,
    );
    assert_f64_near("MIN(A1:A255)", sh.get_f64(5, 6), 1.0);
    assert_f64_near("MAX(A1:A256)", sh.get_f64(6, 6), sum_1_254);
    assert_f64_near("COUNT(A1:A256)", sh.get_f64(7, 6), 255.0);
    assert_f64_near("COUNTA(A1:A256)", sh.get_f64(8, 6), 256.0);
    assert_f64_near("PRODUCT(B2:B6)", sh.get_f64(9, 6), 2.0 * 4.0 * 6.0 * 8.0 * 10.0);
    assert_f64_near("SUMPRODUCT(A2:A255,B2:B255)", sh.get_f64(10, 6), sum_sq_x2);
    assert_f64_near(
        "SUMPRODUCT(A1:A256,B1:B256)",
        sh.get_f64(11, 6),
        sum_sq_x2 + sum_1_254 * 10.0,
    );
    // Rows 101..=254 (154 numbers) + row 255 (=32385 > 100) = 155
    assert_f64_near("COUNTIF(A1:A256,\">100\")", sh.get_f64(12, 6), 155.0);
    assert_f64_near("COUNTIF(A1:A256,\"Amount\")", sh.get_f64(13, 6), 1.0);
    // Col B values are 2,4,...,20 -> 10 matches
    assert_f64_near("COUNTIF(B1:B255,\"<=20\")", sh.get_f64(14, 6), 10.0);
    // Col E rows 5001..=19998 (14,998 numbers) + row 19999 subtotal (>5000) = 14,999
    assert_f64_near("COUNTIF(E1:E20000,\">5000\")", sh.get_f64(15, 6), 14_999.0);
    assert_f64_near("COUNTIF(E1:E20000,\"BigAmt\")", sh.get_f64(16, 6), 1.0);
    assert_f64_near("VLOOKUP(1150,C1:D256,2,FALSE)", sh.get_f64(17, 6), 1500.0);
    assert_f64_near("MATCH(1150,C1:C256,0)", sh.get_f64(18, 6), 151.0);
    assert_f64_near("SUMIFS(B1:B255,C1:C255,\">1100\")", sh.get_f64(19, 6), sum_b_c_gt1100);
    assert_f64_near("SUM((A2:A255>100)*B2:B255)", sh.get_f64(20, 6), sum_b_gt100);
    // B1="Weight" (>100 in Excel string > number comparison!) + B52..=B255 (rows 51..=254 => 204 numbers > 100) = 205
    assert_f64_near("SUM((B1:B255>100)*1)", sh.get_f64(21, 6), 205.0);

    // Verify ZERO materialization on every NumericWithExceptions slab after running ALL fast paths!
    let p0 = sh.cells.page(0).unwrap();
    for col in [0u32, 1, 2, 3, 4] {
        match p0.cols.get(col).unwrap().as_ref() {
            ColSlab::Mixed(cs) => {
                assert!(
                    matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_)),
                    "col {col} must remain Mixed NumericWithExceptions"
                );
                assert!(
                    !cs.is_materialized(),
                    "col {col} Mixed NumericWithExceptions must NOT materialize during fast paths"
                );
            }
            ColSlab::Values(vs) => {
                assert!(
                    matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_)),
                    "col {col} must remain Value NumericWithExceptions"
                );
                assert!(
                    !vs.is_materialized(),
                    "col {col} Value NumericWithExceptions must NOT materialize during fast paths"
                );
            }
            other => panic!("unexpected slab at col {col}: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 1b-4. DictText threshold (192) & bounded capacity (never doubles to 256)
// ---------------------------------------------------------------------------

#[test]
fn p1b_dict_text_threshold_and_bounded_capacity() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Fill 256 rows with 192 unique strings (codes 1..=192)
        for r in 0..256u32 {
            let k = r % 192;
            sh.set(r, 0, txt(&format!("CAT-{k:03}")));
            sh.set(r, 1, num((r + 1) as f64));
        }
        sh.set(0, 3, frm("=COUNTIF(A1:A256,\"CAT-191\")"));
        sh.set(1, 3, frm("=COUNTIF(A1:A256,\"CAT-000\")"));
        sh.set(2, 3, frm("=MATCH(\"CAT-180\",A1:A256,0)"));
        sh.set(3, 3, frm("=SUMIFS(B1:B256,A1:A256,\"CAT-010\")"));
    }

    // Verify Dict representation with 192 unique values and bounded capacity <= 193 (NEVER 256!)
    match wb.sheets[0].cells.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Values(vs) => match &vs.repr {
            ValueSlabRepr::Dict { codes, dict } => {
                assert_eq!(codes.len(), 256);
                assert_eq!(dict.len(), 193, "slot 0 Empty + 192 unique texts");
                assert!(
                    dict.capacity() <= DICT_TEXT_TABLE_LEN,
                    "DictText capacity must stay bounded <= {DICT_TEXT_TABLE_LEN}, got {}",
                    dict.capacity()
                );
                assert_eq!(codes[191], 192);
            }
            other => panic!("expected ValueSlabRepr::Dict at 192 uniques, got {other:?}"),
        },
        other => panic!("expected ColSlab::Values, got {other:?}"),
    }

    crate::formula::recalc_all(&mut wb);
    // CAT-191 appears once (row 191); CAT-000 appears twice (rows 0 and 192); CAT-010 at rows 10 and 202 (vals 11 + 203 = 214)
    assert_f64_near("COUNTIF CAT-191", wb.sheets[0].get_f64(0, 3), 1.0);
    assert_f64_near("COUNTIF CAT-000", wb.sheets[0].get_f64(1, 3), 2.0);
    assert_f64_near("MATCH CAT-180", wb.sheets[0].get_f64(2, 3), 181.0);
    assert_f64_near("SUMIFS CAT-010", wb.sheets[0].get_f64(3, 3), 214.0);

    // Verify sort_filter unique_values works cleanly with codes 129..=192
    let collected = crate::sort_filter::unique_values(&wb.sheets[0], (0, 0, 255, 0), 0);
    assert_eq!(collected.len(), 192);

    // 193rd unique string upgrades cleanly to Dense with zero data loss
    wb.sheets[0].set(255, 0, txt("CAT-192-OVERFLOW"));
    match wb.sheets[0].cells.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Values(vs) => {
            assert!(
                matches!(vs.repr, ValueSlabRepr::Dense(_)),
                "193rd unique text must upgrade to Dense"
            );
            assert_eq!(
                vs.get_val_cow(191).unwrap().as_ref(),
                &Value::text("CAT-191")
            );
            assert_eq!(
                vs.get_val_cow(255).unwrap().as_ref(),
                &Value::text("CAT-192-OVERFLOW")
            );
        }
        other => panic!("expected ColSlab::Values, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1a-1. Large shared-formula XLSX memory reduction, recalc, save, reload, edit/undo
// ---------------------------------------------------------------------------

#[test]
fn p1a_shared_formula_xlsx_memory_recalc_save_roundtrip() {
    // 5 columns (C..G) x 10,000 rows = 50,000 shared formula cells (fast in debug, huge memory gap!)
    const DATA_ROWS: u32 = 10_000;
    const COLS: usize = 5;
    let total_formulas = DATA_ROWS as usize * COLS;

    let mut xml = String::with_capacity(DATA_ROWS as usize * 180);
    xml.push_str(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
    );
    xml.push_str(
        r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Qty</t></is></c><c r="B1" t="inlineStr"><is><t>Price</t></is></c><c r="H1"><v>10</v></c></row>"#,
    );
    let col_letters = ['C', 'D', 'E', 'F', 'G'];
    for i in 0..DATA_ROWS {
        let r = i + 2; // 1-based Excel row 2..=10001
        use std::fmt::Write as _;
        let _ = write!(
            xml,
            r#"<row r="{r}"><c r="A{r}"><v>{}</v></c><c r="B{r}"><v>{}</v></c>"#,
            i + 1,
            (i % 7) + 2
        );
        for (ci, &cl) in col_letters.iter().enumerate() {
            if i == 0 && ci == 0 {
                let _ = write!(
                    xml,
                    r#"<c r="C2"><f t="shared" ref="C2:G{}" si="0">A2*B2+$H$1</f></c>"#,
                    DATA_ROWS + 1
                );
            } else {
                let _ = write!(xml, r#"<c r="{cl}{r}"><f t="shared" si="0"/></c>"#);
            }
        }
        xml.push_str("</row>");
    }
    xml.push_str("</sheetData></worksheet>");

    let src_path = temp_file("shared_src", "xlsx");
    let out_path = temp_file("shared_out", "xlsx");
    write_minimal_xlsx(&src_path, &xml);

    // 1) Stream-load via xlsx_read_stream.rs -> verify SharedFormulaSlab + ZERO materialization
    let mut wb = crate::xlsx::load(&src_path).expect("load shared xlsx");
    assert_eq!(wb.sheets[0].formula_count(), total_formulas);

    let mut shared_slab_count = 0usize;
    for (_, page) in wb.sheets[0].cells.iter_pages() {
        for col in 2..=6u32 {
            if let Some(slab) = page.cols.get(col) {
                match slab.as_ref() {
                    ColSlab::Mixed(cs) => match &cs.repr {
                        MixedSlabRepr::Shared(sh) => {
                            shared_slab_count += 1;
                            assert!(
                                !sh.has_materialized_formulas(),
                                "load must not materialize shared formula_cache"
                            );
                        }
                        other => panic!("expected MixedSlabRepr::Shared at col {col}, got {other:?}"),
                    },
                    other => panic!("expected ColSlab::Mixed at col {col}, got {other:?}"),
                }
            }
        }
    }
    assert!(shared_slab_count > 100);

    // Compare heap memory vs an equivalent per-cell Arc<str> dense Store
    let shared_heap = wb.sheets[0].cells.total_cell_heap_bytes();
    let mut dense_baseline = Store::default();
    for i in 0..DATA_ROWS {
        let r = i + 1;
        dense_baseline.set(r, 0, num((i + 1) as f64));
        dense_baseline.set(r, 1, num(((i % 7) + 2) as f64));
        for ci in 0..COLS as u32 {
            let lhs = (b'A' + ci as u8) as char;
            let rhs = (b'A' + (ci + 1) as u8) as char;
            let f = format!("={lhs}{}*{rhs}{}+$H$1", r + 1, r + 1);
            dense_baseline.set(
                r,
                2 + ci,
                Cell {
                    value: Value::Empty,
                    formula: Some(Arc::from(f)),
                },
            );
        }
    }
    let dense_heap = dense_baseline.total_cell_heap_bytes();
    assert!(
        shared_heap * 4 < dense_heap,
        "shared formula heap ({shared_heap} B) should be >4x smaller than per-cell Arc<str> dense ({dense_heap} B)"
    );

    // 2) Recalc ALL 50,000 formulas -> verify exact results AND ZERO materialization!
    crate::formula::recalc_all(&mut wb);
    assert_no_shared_materialization("after recalc_all", &wb);
    for &i in &[0u32, 1, 254, 255, 256, 5_000, DATA_ROWS - 1] {
        let r = i + 1;
        let a = (i + 1) as f64;
        let b = ((i % 7) + 2) as f64;
        let c = a * b + 10.0; // C = A*B+$H$1
        let d = b * c + 10.0; // D = B*C+$H$1
        assert_f64_near(&format!("C{}", r + 1), wb.sheets[0].get_f64(r, 2), c);
        assert_f64_near(&format!("D{}", r + 1), wb.sheets[0].get_f64(r, 3), d);
    }

    // 3) Save fresh XLSX -> verify ZERO materialization AND `<f t="shared"` emitted!
    crate::xlsx::save(&out_path, &wb).expect("save shared xlsx");
    assert_no_shared_materialization("after xlsx::save", &wb);

    {
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out_path).unwrap()).unwrap();
        let mut saved_xml = String::new();
        z.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut saved_xml)
            .unwrap();
        assert!(
            saved_xml.contains(r#"t="shared""#),
            "saved sheet1.xml must emit shared formulas"
        );
    }

    // 4) Reload saved XLSX -> verify SharedFormulaSlab + ZERO materialization + exact parity
    let wb2 = crate::xlsx::load(&out_path).expect("reload saved xlsx");
    assert_eq!(wb2.sheets[0].formula_count(), total_formulas);
    assert_no_shared_materialization("after reload", &wb2);
    for &i in &[0u32, 255, 256, 4_999, DATA_ROWS - 1] {
        let r = i + 1;
        assert_eq!(
            wb2.sheets[0].formula_ref_of(r, 2).unwrap().as_cow(),
            format!("=A{}*B{}+$H$1", r + 1, r + 1)
        );
        assert_eq!(wb2.sheets[0].get_f64(r, 2), wb.sheets[0].get_f64(r, 2));
        assert_eq!(wb2.sheets[0].get_f64(r, 3), wb.sheets[0].get_f64(r, 3));
    }

    // 5) Single-cell edit (override formula, overwrite plain number, delete) + undo round-trip
    let snap = crate::undo::capture(&wb.sheets[0], 0, &[(10, 2), (11, 2), (12, 2)]);
    wb.sheets[0].set(10, 2, frm("=A11+999"));
    wb.sheets[0].set(11, 2, num(777.0));
    wb.sheets[0].set(12, 2, Cell::default());
    crate::formula::recalc_all(&mut wb);
    assert_f64_near("override formula", wb.sheets[0].get_f64(10, 2), 10.0 + 999.0);
    assert_f64_near("override number", wb.sheets[0].get_f64(11, 2), 777.0);
    assert!(wb.sheets[0].get_view(12, 2).is_none());

    // Undo restores original shared cells' formulas & values identically
    for d in &snap {
        wb.sheets[0].set(d.row, d.col, d.before.clone());
    }
    crate::formula::recalc_all(&mut wb);
    for r in 10..=12u32 {
        assert_eq!(
            wb.sheets[0].formula_ref_of(r, 2).unwrap().as_cow(),
            format!("=A{}*B{}+$H$1", r + 1, r + 1)
        );
        assert_eq!(wb.sheets[0].get_f64(r, 2), wb2.sheets[0].get_f64(r, 2));
    }

    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&out_path);
}

// ---------------------------------------------------------------------------
// 1a-2. Forward shared formulas (follower before master) & BIFF8 SHRFMLA round-trip
// ---------------------------------------------------------------------------

#[test]
fn p1a_forward_shared_formula_and_biff8_shrfmla() {
    // Forward shared formula: B2 references si="0" BEFORE master at B3!
    let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
  <row r="1"><c r="A1"><v>10</v></c></row>
  <row r="2"><c r="A2"><v>20</v></c><c r="B2"><f t="shared" si="0"/></c></row>
  <row r="3"><c r="A3"><v>30</v></c><c r="B3"><f t="shared" ref="B2:B5" si="0">A3*2</f></c></row>
  <row r="4"><c r="A4"><v>40</v></c><c r="B4"><f t="shared" si="0"/></c></row>
  <row r="5"><c r="A5"><v>50</v></c><c r="B5"><f t="shared" si="0"/></c></row>
</sheetData></worksheet>"#;

    let fwd_path = temp_file("fwd_shared", "xlsx");
    write_minimal_xlsx(&fwd_path, xml);
    let mut wb = crate::xlsx::load(&fwd_path).expect("load forward shared xlsx");
    assert_eq!(wb.sheets[0].formula_count(), 4);
    assert_no_shared_materialization("forward shared load", &wb);
    crate::formula::recalc_all(&mut wb);
    assert_no_shared_materialization("forward shared recalc", &wb);

    for r in 1..=4u32 {
        assert_eq!(
            wb.sheets[0].formula_ref_of(r, 1).unwrap().as_cow(),
            format!("=A{}*2", r + 1)
        );
        assert_f64_near(&format!("B{}", r + 1), wb.sheets[0].get_f64(r, 1), ((r + 1) * 20) as f64);
    }
    let _ = std::fs::remove_file(&fwd_path);

    // BIFF8 (.xls) round-trip with dragged formulas
    let mut xls_wb = Workbook::new_blank();
    for r in 0..300u32 {
        xls_wb.sheets[0].set(r, 0, num((r + 1) as f64));
        xls_wb.sheets[0].set(r, 1, num(3.0));
        xls_wb.sheets[0].set(r, 2, frm(&format!("=A{}+B{}", r + 1, r + 1)));
    }
    crate::formula::recalc_all(&mut xls_wb);
    let xls_path = temp_file("biff8_shared", "xls");
    crate::xls_write::write(&xls_path, &xls_wb).expect("write xls");
    let mut xls_back = crate::xls_read::load(&xls_path).expect("load xls");
    assert_eq!(xls_back.sheets[0].formula_count(), 300);
    crate::formula::recalc_all(&mut xls_back);
    for &r in &[0u32, 1, 127, 255, 256, 299] {
        assert_eq!(
            xls_back.sheets[0].formula_ref_of(r, 2).unwrap().as_cow(),
            format!("=A{}+B{}", r + 1, r + 1)
        );
        assert_f64_near("xls recalc", xls_back.sheets[0].get_f64(r, 2), (r + 4) as f64);
    }
    let _ = std::fs::remove_file(&xls_path);
}

// ---------------------------------------------------------------------------
// 1a-3. Template-level structural rewrite equivalence vs per-cell oracle
// ---------------------------------------------------------------------------

fn build_shared_and_oracle_pair() -> (Workbook, Workbook) {
    let mut wb_shared = Workbook::new_blank();
    wb_shared.sheets[0].name = "Sheet1".into();
    wb_shared.sheets.push(Sheet::new("Sheet2"));
    wb_shared.sheets.push(Sheet::new("Sheet3"));

    let mut wb_oracle = wb_shared.clone();

    // Seed numeric inputs on all 3 sheets across 400 rows (spans page 0 and page 1)
    for si in 0..3 {
        for r in 0..400u32 {
            for c in 0..2u32 {
                let v = num(((si + 1) * 1000 + r as usize * 3 + c as usize) as f64);
                wb_shared.sheets[si].set(r, c, v.clone());
                wb_oracle.sheets[si].set(r, c, v);
            }
        }
    }

    // 10 diverse formula columns dragged across rows 1..=350 (spanning page 0 & page 1!)
    let masters: [(u32, &str); 10] = [
        (2, "=A2+B2"),                    // relative
        (3, "=A$1+B2"),                   // mixed row-abs
        (4, "=$A2+B$2"),                  // mixed col-abs
        (5, "=$A$1+$B$5"),                // fully absolute
        (6, "=SUM(A$2:A5)"),              // mixed abs/rel range
        (7, "=SUM(A2:B6)"),               // relative 2D range
        (8, "=SUM(2:5)"),                 // whole-row range
        (9, "=SUM(A:B)"),                 // whole-col range
        (10, "=Sheet2!A2+Sheet2!$B$5"),   // cross-sheet
        (11, "=SUM(Sheet1:Sheet3!A2)"),   // 3D sheet range
    ];

    for (col, master) in masters {
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized(master));
        let mut buf = String::new();
        for r in 1..=350u32 {
            let dr = (r - 1) as i32;
            wb_shared.sheets[0].load_shared_formula_template(r, col, Arc::clone(&tpl), dr, 0);
            tpl.render_into(i64::from(dr), 0, &mut buf);
            wb_oracle.sheets[0].set(r, col, frm(&buf));
        }
    }

    // Also add cross-sheet shared formulas on Sheet2 referencing Sheet1!
    let cross_tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=Sheet1!A2+Sheet1!$B$5"));
    let mut buf = String::new();
    for r in 1..=320u32 {
        let dr = (r - 1) as i32;
        wb_shared.sheets[1].load_shared_formula_template(r, 2, Arc::clone(&cross_tpl), dr, 0);
        cross_tpl.render_into(i64::from(dr), 0, &mut buf);
        wb_oracle.sheets[1].set(r, 2, frm(&buf));
    }

    assert_all_sheets_formulas_equal("initial pair", &wb_shared, &wb_oracle);
    (wb_shared, wb_oracle)
}

#[test]
fn p1a_structural_rewrite_oracle_equivalence() {
    let (base_shared, base_oracle) = build_shared_and_oracle_pair();

    // 1) Structural row/col insert & delete across before, INSIDE (split!), and after
    let ops: [(&str, usize, Structural); 10] = [
        ("insert_rows_before", 0, Structural::InsertRows { at: 0, n: 3 }),
        ("insert_rows_inside_p0", 0, Structural::InsertRows { at: 150, n: 4 }),
        ("insert_rows_inside_p1", 0, Structural::InsertRows { at: 300, n: 2 }),
        ("insert_rows_other_sheet", 1, Structural::InsertRows { at: 100, n: 5 }),
        ("delete_rows_before_ref_err", 0, Structural::DeleteRows { at: 0, n: 2 }),
        ("delete_rows_inside_split", 0, Structural::DeleteRows { at: 100, n: 10 }),
        ("delete_rows_after_noop", 0, Structural::DeleteRows { at: 500, n: 5 }),
        ("insert_cols_before", 0, Structural::InsertCols { at: 0, n: 2 }),
        ("insert_cols_inside", 0, Structural::InsertCols { at: 1, n: 3 }),
        ("delete_cols_ref_err", 0, Structural::DeleteCols { at: 0, n: 1 }),
    ];

    for (label, target_sheet, op) in ops {
        let mut s = base_shared.clone();
        let mut o = base_oracle.clone();
        apply_structural_wb(&mut s, target_sheet, &op);
        apply_structural_wb(&mut o, target_sheet, &op);
        assert_all_sheets_formulas_equal(label, &s, &o);
        assert_no_shared_materialization(label, &s);

        // Verify surviving shared formula slabs stay MixedSlabRepr::Shared (not degraded to Dense!)
        let mut shared_slabs = 0usize;
        for sh in &s.sheets {
            for (_, page) in sh.cells.iter_pages() {
                for col in page.cols.iter_nonempty_cols(0, crate::sync::MAX_COLS - 1) {
                    let slab = page.cols.get(col).unwrap();
                    if let ColSlab::Mixed(cs) = slab.as_ref() {
                        if matches!(cs.repr, MixedSlabRepr::Shared(_)) {
                            shared_slabs += 1;
                        }
                    }
                }
            }
        }
        assert!(
            shared_slabs >= 10,
            "{label}: surviving slabs should remain SharedFormulaSlab, got only {shared_slabs}"
        );
    }

    // 2) Multi-interval row deletion (disjoint intervals hitting page 0 & page 1)
    {
        let intervals = [(3u32, 4u32), (50, 55), (180, 182), (270, 275)];
        let mut s = base_shared.clone();
        let mut o = base_oracle.clone();
        delete_row_intervals_wb(&mut s, 0, &intervals);
        delete_row_intervals_wb(&mut o, 0, &intervals);
        assert_all_sheets_formulas_equal("delete_row_intervals", &s, &o);
        assert_no_shared_materialization("delete_row_intervals", &s);
    }

    // 3) AxisPermute (forward move AND backward move!) & MultiInsert
    {
        let perm_fwd = CoordTransform::from_axis_permute(0, TxAxis::Row, 20, 5, 40).unwrap();
        let perm_bwd = CoordTransform::from_axis_permute(0, TxAxis::Row, 60, 5, 10).unwrap();
        let multi_ins = CoordTransform::from_multi_insert(0, TxAxis::Row, vec![5, 50, 150, 280]);
        for (label, tx) in [
            ("permute_forward", perm_fwd),
            ("permute_backward", perm_bwd),
            ("multi_insert_rows", multi_ins),
        ] {
            let mut s = base_shared.clone();
            let mut o = base_oracle.clone();
            let target = s.sheets[0].name.clone();
            for si in 0..s.sheets.len() {
                tx.rewrite_sheet_cell_formulas(&mut s.sheets[si], &target);
                tx.rewrite_sheet_cell_formulas(&mut o.sheets[si], &target);
            }
            assert_all_sheets_formulas_equal(label, &s, &o);
            assert_no_shared_materialization(label, &s);
        }
    }

    // 4) Sheet rename (including space-quoted name) & sheet delete (incl. 3D endpoint retargeting & #REF!)
    {
        let mut s = base_shared.clone();
        let mut o = base_oracle.clone();
        assert!(crate::sheet_ops::rename_sheet(&mut s, 1, "Q1 Budget"));
        assert!(crate::sheet_ops::rename_sheet(&mut o, 1, "Q1 Budget"));
        assert_all_sheets_formulas_equal("rename_sheet2_quoted", &s, &o);
        assert_no_shared_materialization("rename_sheet2_quoted", &s);

        assert!(crate::sheet_ops::rename_sheet(&mut s, 0, "Main"));
        assert!(crate::sheet_ops::rename_sheet(&mut o, 0, "Main"));
        assert_all_sheets_formulas_equal("rename_sheet1", &s, &o);
        assert_no_shared_materialization("rename_sheet1", &s);

        // Delete Sheet3 (3D endpoint Sheet1:Sheet3 -> Main:'Q1 Budget'!)
        assert!(crate::sheet_ops::delete_sheet(&mut s, 2));
        assert!(crate::sheet_ops::delete_sheet(&mut o, 2));
        assert_all_sheets_formulas_equal("delete_sheet3_3d_endpoint", &s, &o);
        assert_no_shared_materialization("delete_sheet3_3d_endpoint", &s);

        // Delete Sheet2 (cross-sheet refs -> #REF!)
        assert!(crate::sheet_ops::delete_sheet(&mut s, 1));
        assert!(crate::sheet_ops::delete_sheet(&mut o, 1));
        assert_all_sheets_formulas_equal("delete_sheet2_ref_err", &s, &o);
        assert_no_shared_materialization("delete_sheet2_ref_err", &s);
    }
}

// ---------------------------------------------------------------------------
// Targeted regression tests for review findings #1–#8
// ---------------------------------------------------------------------------

#[test]
fn review_fix1_rewrite_formulas_in_place_no_double_rewrite_and_static_to_relative() {
    // 1) Non-idempotent rewrite over a SharedFormulaSlab containing relative runs,
    //    static runs, and pre-existing overrides must rewrite and log every cell ONCE.
    let mut store = Store::default();
    let rel_tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=A1+1"));
    let static_tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=$A$1+1"));
    for r in 0..4u32 {
        store.set_shared_formula(r, 2, Value::Number(r as f64), Arc::clone(&rel_tpl), r as i32, 0);
    }
    for r in 10..14u32 {
        store.set_shared_formula(r, 2, Value::Number(r as f64), Arc::clone(&static_tpl), r as i32, 0);
    }
    store.set(20, 2, frm("=A100+1"));

    let log =
        store.rewrite_formulas_parallel_collect(None, |old| Some(Arc::<str>::from(format!("{old}+7"))));
    // 4 relative + 4 static + 1 override = 9 distinct logged entries (NO double rewrite/log!)
    assert_eq!(log.len(), 9, "each formula must be logged exactly once, got {log:?}");
    for r in 0..4u32 {
        assert_eq!(
            store.formula_ref_of(r, 2).unwrap().as_cow(),
            format!("=A{}+1+7", r + 1),
            "relative row {r} must be rewritten exactly once"
        );
    }
    for r in 10..14u32 {
        assert_eq!(
            store.formula_ref_of(r, 2).unwrap().as_cow(),
            "=$A$1+1+7",
            "static row {r} must be rewritten exactly once"
        );
    }
    assert_eq!(store.formula_ref_of(20, 2).unwrap().as_cow(), "=A100+1+7");

    // 2) Rewriting a static run (`=$A$1+1+7`) into a formula containing relative refs (`=B2+9`)
    //    must NOT shift rows by stale `dr0`/`dc`!
    let log2 = store.rewrite_formulas_parallel_collect(None, |old| {
        (old == "=$A$1+1+7").then(|| Arc::<str>::from("=B2+9"))
    });
    assert_eq!(log2.len(), 4);
    for r in 10..14u32 {
        assert_eq!(
            store.formula_ref_of(r, 2).unwrap().as_cow(),
            "=B2+9",
            "static-to-relative rewrite at row {r} must not apply stale dr0/dc shift"
        );
    }
}

#[test]
fn review_fix2_template_rewrite_cache_pointer_aba_safety() {
    // 120 distinct single-column refcount-1 templates with identical ArcInner size;
    // multi-interval deletion & sheet rename drop intermediate templates across slabs.
    let mut wb_shared = Workbook::new_blank();
    wb_shared.sheets[0].name = "Sheet1".into();
    wb_shared.sheets.push(Sheet::new("Sheet2"));
    let mut wb_oracle = wb_shared.clone();

    for ci in 0..120u32 {
        let col = 2 + ci;
        let master = if ci % 2 == 0 {
            format!("=A$11+{}", 100 + ci)
        } else {
            format!("=A$12*{}", 200 + ci)
        };
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized(&master));
        for r in 0..8u32 {
            wb_shared.sheets[0].load_shared_formula_template(r, col, Arc::clone(&tpl), r as i32, 0);
            wb_oracle.sheets[0].set(r, col, frm(&master));
        }

        let xmaster = format!("=Sheet2!A$2+{}", 300 + ci);
        let xtpl = Arc::new(SharedFormulaTemplate::compile_normalized(&xmaster));
        for r in 0..8u32 {
            wb_shared.sheets[0].load_shared_formula_template(
                r,
                130 + ci,
                Arc::clone(&xtpl),
                r as i32,
                0,
            );
            wb_oracle.sheets[0].set(r, 130 + ci, frm(&xmaster));
        }
    }

    // Disjoint multi-interval delete triggers multi-step intermediate template allocations & drops.
    delete_row_intervals_wb(&mut wb_shared, 0, &[(1, 1), (5, 5)]);
    delete_row_intervals_wb(&mut wb_oracle, 0, &[(1, 1), (5, 5)]);
    assert_all_sheets_formulas_equal("aba_delete_intervals", &wb_shared, &wb_oracle);
    assert_no_shared_materialization("aba_delete_intervals", &wb_shared);

    // Sheet rename across 120 distinct refcount-1 cross-sheet templates.
    assert!(crate::sheet_ops::rename_sheet(&mut wb_shared, 1, "Renamed2"));
    assert!(crate::sheet_ops::rename_sheet(&mut wb_oracle, 1, "Renamed2"));
    assert_all_sheets_formulas_equal("aba_rename_sheet", &wb_shared, &wb_oracle);
    assert_no_shared_materialization("aba_rename_sheet", &wb_shared);
}

#[test]
fn review_fix3_horizontal_shared_relative_whole_column_refs() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Col A sum = 10, Col B sum = 200, Col C sum = 3000 (rows 5..=6)
        sh.set(5, 0, num(4.0));
        sh.set(6, 0, num(6.0));
        sh.set(5, 1, num(80.0));
        sh.set(6, 1, num(120.0));
        sh.set(5, 2, num(1000.0));
        sh.set(6, 2, num(2000.0));

        // Horizontal shared formula C1:E1 (cols 3, 4, 5 -> D1, E1, F1) with master `=SUM(A:A)`
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=SUM(A:A)"));
        for dc in 0..3i32 {
            sh.load_shared_formula_template(0, (3 + dc) as u32, Arc::clone(&tpl), 0, dc);
        }
        // Also mixed `$A:A` across D2:F2 (`=SUM($A:A)`, `=SUM($A:B)`, `=SUM($A:C)`)
        let tpl_mix = Arc::new(SharedFormulaTemplate::compile_normalized("=SUM($A:A)"));
        for dc in 0..3i32 {
            sh.load_shared_formula_template(1, (3 + dc) as u32, Arc::clone(&tpl_mix), 0, dc);
        }
    }

    crate::formula::recalc_all(&mut wb);
    assert_no_shared_materialization("horiz whole-col recalc", &wb);
    assert_f64_near("D1 = SUM(A:A)", wb.sheets[0].get_f64(0, 3), 10.0);
    assert_f64_near("E1 = SUM(B:B)", wb.sheets[0].get_f64(0, 4), 200.0);
    assert_f64_near("F1 = SUM(C:C)", wb.sheets[0].get_f64(0, 5), 3000.0);
    assert_f64_near("D2 = SUM($A:A)", wb.sheets[0].get_f64(1, 3), 10.0);
    assert_f64_near("E2 = SUM($A:B)", wb.sheets[0].get_f64(1, 4), 210.0);
    assert_f64_near("F2 = SUM($A:C)", wb.sheets[0].get_f64(1, 5), 3210.0);

    // Dependency graph must register B6 -> E1, E2, F2 and C6 -> F1, F2 (NOT just D1/D2)!
    let deps = crate::formula::deps::Deps::build(&wb);
    let b_closure = deps.edit_closure(&[(0, 5, 1)]);
    assert!(b_closure.contains(&(0, 0, 4)), "E1=SUM(B:B) must depend on B6");
    assert!(!b_closure.contains(&(0, 0, 3)), "D1=SUM(A:A) must not depend on B6");
    let c_closure = deps.edit_closure(&[(0, 5, 2)]);
    assert!(c_closure.contains(&(0, 0, 5)), "F1=SUM(C:C) must depend on C6");
    assert!(!c_closure.contains(&(0, 0, 4)), "E1=SUM(B:B) must not depend on C6");
}

#[test]
fn review_fix4_xlsx_fresh_mixed_range_shared_formula_emits_dynamic_meta() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("a"));
        sh.set(1, 0, txt("bb"));
        sh.set(2, 0, txt("ccc"));
        sh.set(3, 0, txt("dddd"));
        // Master at B1 (`dr=0`): `=SUM(LEN($A$1:A1))` (1x1 -> dynamic=false);
        // Children at B2:B4 (`dr=1..3`): `$A$1:A2..A4` (multi-row -> dynamic=true, needs cm="1" + metadata.xml!).
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=SUM(LEN($A$1:A1))"));
        assert!(tpl.has_mixed_range());
        for r in 0..4u32 {
            sh.load_shared_formula_template(r, 1, Arc::clone(&tpl), r as i32, 0);
        }
    }

    crate::formula::recalc_all(&mut wb);
    assert_f64_near("B1", wb.sheets[0].get_f64(0, 1), 1.0);
    assert_f64_near("B2", wb.sheets[0].get_f64(1, 1), 3.0);
    assert_f64_near("B3", wb.sheets[0].get_f64(2, 1), 6.0);
    assert_f64_near("B4", wb.sheets[0].get_f64(3, 1), 10.0);

    let out_path = temp_file("mixed_range_dyn", "xlsx");
    crate::xlsx::save(&out_path, &wb).expect("save mixed-range dynamic xlsx");
    {
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out_path).unwrap()).unwrap();
        assert!(
            z.by_name("xl/metadata.xml").is_ok(),
            "saved xlsx must include xl/metadata.xml for mixed-range shared children"
        );
        let mut sheet_xml = String::new();
        z.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sheet_xml)
            .unwrap();
        assert!(
            sheet_xml.contains(r#"r="B2""#) && sheet_xml.contains(r#"cm="1""#),
            "B2..B4 must carry cm=\"1\" dynamic metadata: {sheet_xml}"
        );
    }

    let mut back = crate::xlsx::load(&out_path).expect("reload mixed-range dynamic xlsx");
    crate::formula::recalc_all(&mut back);
    assert_f64_near("reload B1", back.sheets[0].get_f64(0, 1), 1.0);
    assert_f64_near("reload B2", back.sheets[0].get_f64(1, 1), 3.0);
    assert_f64_near("reload B3", back.sheets[0].get_f64(2, 1), 6.0);
    assert_f64_near("reload B4", back.sheets[0].get_f64(3, 1), 10.0);
    let _ = std::fs::remove_file(&out_path);
}

#[test]
fn review_fix5_lookup_cache_numeric_with_exceptions_sorted_posting_lists() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Col A (`ValueSlabRepr::NumericWithExceptions`, >= 256 rows so SharedCondColumn builds):
        // row 0 = `""`, rows 1..=80 & 101..=260 = numbers, rows 81..=100 = blank (20 blanks)
        sh.set(0, 0, txt(""));
        for r in 1..=80u32 {
            sh.set(r, 0, num(r as f64));
        }
        for r in 101..=260u32 {
            sh.set(r, 0, num(r as f64));
        }

        // Col B (`MixedSlabRepr::NumericWithExceptions`, >= 256 rows):
        // row 0 = calculated formula cached `""`, row 1 = `""`, rows 2..=80 & 101..=260 = numbers, rows 81..=100 = blank
        sh.set(
            0,
            1,
            Cell {
                value: Value::text(""),
                formula: Some(Arc::from("=IF(1=1,\"\",\"\")")),
            },
        );
        sh.set(1, 1, txt(""));
        for r in 2..=80u32 {
            sh.set(r, 1, num(r as f64));
        }
        for r in 101..=260u32 {
            sh.set(r, 1, num(r as f64));
        }

        // Col C: weights = 1.0 for SUMIFS
        for r in 0..=260u32 {
            sh.set(r, 2, num(1.0));
        }
        sh.set(0, 4, frm("=COUNTIFS(A1:A261,\"\")"));
        sh.set(1, 4, frm("=SUMIFS(C1:C261,A1:A261,\"\")"));
        sh.set(2, 4, frm("=COUNTIFS(B1:B261,\"\")"));
        sh.set(3, 4, frm("=SUMIFS(C1:C261,B1:B261,\"\")"));
    }

    // Confirm both slabs are indeed NumericWithExceptions
    {
        let p0 = wb.sheets[0].cells.page(0).unwrap();
        assert!(matches!(
            p0.cols.get(0).unwrap().as_ref(),
            ColSlab::Values(vs) if matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_))
        ));
        assert!(matches!(
            p0.cols.get(1).unwrap().as_ref(),
            ColSlab::Mixed(cs) if matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_))
        ));
    }

    // Directly inspect CondPage::typed_dict() & CondPage::text_dict() posting list sort order!
    let cache = crate::formula::lookup_cache::SharedLookup::default();
    let scope = crate::formula::lookup_cache::LookupEvalScope {
        trust_formula_caches: true,
        ..crate::formula::lookup_cache::LookupEvalScope::UNSCOPED
    };
    for col in [0i64, 1i64] {
        let (cond_col, _) = cache
            .get_or_build_cond_column(&wb.sheets[0], (0, 0, col, 260, col), &scope)
            .expect("cond column built");
        for page in &cond_col.pages {
            for (k, rows) in page.typed_dict() {
                assert!(
                    rows.is_sorted(),
                    "col {col} typed_dict[{k:?}] must be strictly sorted, got {rows:?}"
                );
            }
            for (k, rows) in page.text_dict() {
                assert!(
                    rows.is_sorted(),
                    "col {col} text_dict[{k:?}] must be strictly sorted, got {rows:?}"
                );
            }
        }
    }

    // End-to-end COUNTIFS/SUMIFS before & after an incremental edit on row 50 -> `""`
    crate::formula::recalc_all(&mut wb);
    // Col A: row 0 ("") + rows 81..=100 (20 blanks) = 21
    assert_f64_near("COUNTIFS A before", wb.sheets[0].get_f64(0, 4), 21.0);
    assert_f64_near("SUMIFS A before", wb.sheets[0].get_f64(1, 4), 21.0);
    // Col B: row 0 (=IF(1=1,"","") -> "") + row 1 ("") + rows 81..=100 (20 blanks) = 22
    assert_f64_near("COUNTIFS B before", wb.sheets[0].get_f64(2, 4), 22.0);
    assert_f64_near("SUMIFS B before", wb.sheets[0].get_f64(3, 4), 22.0);

    wb.sheets[0].set(50, 0, txt(""));
    wb.sheets[0].set(50, 1, txt(""));
    crate::formula::recalc_all(&mut wb);
    assert_f64_near("COUNTIFS A after", wb.sheets[0].get_f64(0, 4), 22.0);
    assert_f64_near("SUMIFS A after", wb.sheets[0].get_f64(1, 4), 22.0);
    assert_f64_near("COUNTIFS B after", wb.sheets[0].get_f64(2, 4), 23.0);
    assert_f64_near("SUMIFS B after", wb.sheets[0].get_f64(3, 4), 23.0);
}

#[test]
fn review_fix6_shared_slab_agg_summary_first_error_row_order() {
    use crate::formula::ErrKind;
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=C1+1"));
        // Fill full 256-row SharedFormulaSlab in Col A:
        // rows 1..=255 in shared run with row 50 cached as #VALUE!; row 0 is an override cached as #DIV/0!
        for r in 0..256u32 {
            let v = if r == 50 {
                Value::Error(ErrKind::Value)
            } else {
                Value::Number(r as f64)
            };
            sh.set_loaded_shared_formula(r, 0, v, Arc::clone(&tpl), r as i32, 0);
        }
        sh.set(
            0,
            0,
            Cell {
                value: Value::Error(ErrKind::Div0),
                formula: Some(Arc::from("=1/0")),
            },
        );
        // Seed inputs in Col C so recalc produces #VALUE! at row 50 and numbers elsewhere
        for r in 1..256u32 {
            if r == 50 {
                sh.set(r, 2, txt("bad"));
            } else {
                sh.set(r, 2, num(r as f64));
            }
        }
        sh.set(0, 4, frm("=SUM(A1:A256)"));
        sh.set(1, 4, frm("=AVERAGE(A1:A256)"));
        sh.set(2, 4, frm("=MIN(A1:A256)"));
        sh.set(3, 4, frm("=MAX(A1:A256)"));
    }

    // Confirm Col A page 0 is SharedFormulaSlab AND its agg_summary reports row 0 (#DIV/0!), NOT row 50 (#VALUE!)!
    match wb.sheets[0].cells.page(0).unwrap().cols.get(0).unwrap().as_ref() {
        ColSlab::Mixed(cs) => {
            assert!(matches!(cs.repr, MixedSlabRepr::Shared(_)));
            let agg = cs.agg_summary().expect("agg_summary");
            assert_eq!(agg.first_err, Some((0, ErrKind::Div0)));
        }
        other => panic!("expected Shared MixedSlab, got {other:?}"),
    }

    crate::formula::recalc_all(&mut wb);
    for (r, label) in [(0, "SUM"), (1, "AVERAGE"), (2, "MIN"), (3, "MAX")] {
        assert_eq!(
            wb.sheets[0].value_ref(r, 4).as_ref(),
            &Value::Error(ErrKind::Div0),
            "{label}(A1:A256) must report row-0 #DIV/0!, not row-50 #VALUE!"
        );
    }
}

#[test]
fn review_fix7_and_8_array_prefix_left_error_precedence_and_mar_range_qual() {
    use crate::formula::ErrKind;
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // Col A (`ValueSlabRepr::NumericWithExceptions`): A1=#DIV/0!, A2:A100=numbers
        sh.set(
            0,
            0,
            Cell {
                value: Value::Error(ErrKind::Div0),
                formula: None,
            },
        );
        for r in 1..100u32 {
            sh.set(r, 0, num(r as f64));
        }

        // Col B (`MixedSlabRepr::NumericWithExceptions`): B1=`=1/0`, B2:B100=numbers
        sh.set(0, 1, frm("=1/0"));
        for r in 1..100u32 {
            sh.set(r, 1, num(r as f64));
        }

        // C1 = #VALUE!
        sh.set(
            0,
            2,
            Cell {
                value: Value::Error(ErrKind::Value),
                formula: None,
            },
        );

        sh.set(0, 4, frm("=SUM(--(A1:A100=C1))"));
        sh.set(1, 4, frm("=SUM(--(B1:B100=C1))"));
        sh.set(2, 4, frm("=SUM(--(A2:A100=C1))"));
        sh.set(3, 4, frm("=SUM(--(B2:B100=C1))"));
    }

    {
        let p0 = wb.sheets[0].cells.page(0).unwrap();
        assert!(matches!(
            p0.cols.get(0).unwrap().as_ref(),
            ColSlab::Values(vs) if matches!(vs.repr, ValueSlabRepr::NumericWithExceptions(_))
        ));
        assert!(matches!(
            p0.cols.get(1).unwrap().as_ref(),
            ColSlab::Mixed(cs) if matches!(cs.repr, MixedSlabRepr::NumericWithExceptions(_))
        ));
    }

    crate::formula::recalc_all(&mut wb);
    assert_eq!(
        wb.sheets[0].value_ref(0, 4).as_ref(),
        &Value::Error(ErrKind::Div0),
        "Value NumericWithExceptions must preserve left-operand #DIV/0! over RHS #VALUE!"
    );
    assert_eq!(
        wb.sheets[0].value_ref(1, 4).as_ref(),
        &Value::Error(ErrKind::Div0),
        "Mixed NumericWithExceptions must preserve left-operand #DIV/0! over RHS #VALUE!"
    );
    assert_eq!(
        wb.sheets[0].value_ref(2, 4).as_ref(),
        &Value::Error(ErrKind::Value),
        "Value NumericWithExceptions without error in slice should propagate RHS #VALUE!"
    );
    assert_eq!(
        wb.sheets[0].value_ref(3, 4).as_ref(),
        &Value::Error(ErrKind::Value),
        "Mixed NumericWithExceptions without error in slice should propagate RHS #VALUE!"
    );

    // Fix #8: `=SUM(Mar!B2:Mar!C3)` must NOT misclassify `B2:Mar!` as a 3D qualifier
    // and must match `refs::translate` oracle!
    let tpl = SharedFormulaTemplate::compile_normalized("=SUM(Mar!B2:Mar!C3)");
    let mut rendered = String::new();
    tpl.render_into(2, 0, &mut rendered);
    let oracle = crate::refs::translate("=SUM(Mar!B2:Mar!C3)", 2, 0, "Sheet1");
    assert_eq!(rendered, oracle);
    assert!(
        !tpl.has_3d_qual(),
        "Mar!B2:Mar!C3 must not set has_3d_qual (B2:Mar! is not a 3D sheet span)"
    );
}

#[test]
fn m5p3d1_29_numeric_slab_payload_delta_and_dict_merge_overflow_above_192() {
    // 1) Deduplicated numeric slab payload counter measures real NumberSlab bytes (whereas
    //    `total_cell_heap_bytes()` only counts strings/formulas and returns 0 for pure numbers).
    let mut sparse = Store::default();
    let mut dense = Store::default();
    for p in 0..8u32 {
        for c in 0..64u32 {
            let base = p * PAGE_ROWS;
            sparse.set(base + 255, c, num((p * 64 + c) as f64));
            for off in 0..32u32 {
                dense.set(base + off, c, num((p * 64 + c + off) as f64));
            }
            dense.set(base + 255, c, num((p * 64 + c) as f64));
        }
    }
    assert_eq!(sparse.total_cell_heap_bytes(), 0);
    assert_eq!(dense.total_cell_heap_bytes(), 0);

    let sparse_bytes = deduplicated_numeric_slab_payload_bytes(&[&sparse]);
    let dense_bytes = deduplicated_numeric_slab_payload_bytes(&[&dense]);
    assert!(sparse_bytes >= 512 * std::mem::size_of::<f64>());
    assert!(sparse_bytes <= 512 * 64);
    assert!(dense_bytes >= 512 * 256 * std::mem::size_of::<f64>());
    assert!(dense_bytes - sparse_bytes >= 512 * (2048 - 64));

    // CoW-cloned store shares Arc<ColSlab> pointers: deduplicated count stays equal to one copy.
    let sparse_clone = sparse.clone();
    assert_eq!(
        deduplicated_numeric_slab_payload_bytes(&[&sparse, &sparse_clone]),
        sparse_bytes
    );

    // 2) Adjacent DictText slab merge during non-256-aligned row insert:
    //    - 90 + 90 (with 50+90=140 <= 192 on the split page) stays Dict;
    //    - 160 + 160 (with 50+160=210 > DICT_TEXT_MAX_UNIQUE=192) overflows to Dense cleanly.
    let mut store = Store::default();
    for r in 0..(PAGE_ROWS * 3) {
        let page_id = r / PAGE_ROWS;
        store.set(r, 0, txt(&format!("BELOW_P{page_id}_{}", r % 90)));
        store.set(r, 1, txt(&format!("OVER_P{page_id}_{}", r % 160)));
    }
    for col in [0u32, 1u32] {
        for p in 0..3u32 {
            assert!(
                matches!(
                    store.page(p).unwrap().cols.get(col).unwrap().as_ref(),
                    ColSlab::Values(vs) if vs.is_dict_text()
                ),
                "pre-remap page {p} col {col} must be Dict"
            );
        }
    }

    let mut cleared = CellJournal::default();
    store.remap_axis(true, 17, |r| Some(if r >= 17 { r + 50 } else { r }), &mut cleared);

    // New page 2 holds old rows 462..512 (50 rows from page 1) + old rows 512..718 (206 rows from page 2).
    // Col 0 has 50 + 90 = 140 <= 192 distinct values -> remains Dict.
    assert!(
        matches!(
            store.page(2).unwrap().cols.get(0).unwrap().as_ref(),
            ColSlab::Values(vs) if vs.is_dict_text()
        ),
        "col 0 (50 + 90 = 140 <= {DICT_TEXT_MAX_UNIQUE}) should remain Dict"
    );
    // Col 1 has 50 + 160 = 210 > 192 distinct values -> must fall back to Dense!
    assert!(
        matches!(
            store.page(2).unwrap().cols.get(1).unwrap().as_ref(),
            ColSlab::Values(vs) if !vs.is_dict_text() && !vs.is_sparse()
        ),
        "col 1 (50 + 160 = 210 > {DICT_TEXT_MAX_UNIQUE}) must overflow to Dense"
    );
    // Verify shifted values round-trip accurately across the split boundary on page 2.
    assert_eq!(
        store.get(512, 1).unwrap().value.clone(),
        Value::text(format!("OVER_P1_{}", 462 % 160))
    );
    assert_eq!(
        store.get(561, 1).unwrap().value.clone(),
        Value::text(format!("OVER_P1_{}", 511 % 160))
    );
    assert_eq!(
        store.get(562, 1).unwrap().value.clone(),
        Value::text(format!("OVER_P2_{}", 512 % 160))
    );
    assert_eq!(
        store.get(767, 1).unwrap().value.clone(),
        Value::text(format!("OVER_P2_{}", 717 % 160))
    );
}
