//! Comprehensive regression tests for OCR Formula Acceleration & Parallel Dependency fixes:
//! `C1`, `C2`, `H20–H28`, `M14–M20`, `L7`, plus `NOW_SNAPSHOT` propagation to pool workers.

use sheetcore::formula::{
    ErrKind, FValue, eval_formula, recalc_all_force,
};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::table::Table;
use sheetcore::xlinks::{ExternalBook, ExternalCache};

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn bcell(b: bool) -> Cell {
    Cell {
        value: Value::Bool(b),
        formula: None,
    }
}

fn fcell(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

fn make_ext_book(index: usize, name: &str) -> ExternalBook {
    ExternalBook {
        index,
        part: format!("xl/externalLinks/externalLink{index}.xml"),
        target: name.into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: vec![],
        cache: ExternalCache::new(),
        refreshed: true,
    }
}

fn assert_num_close(got: &Value, expected: f64, ctx: &str) {
    match got {
        Value::Number(n) => {
            let tol = if expected == 0.0 {
                1e-15
            } else {
                1e-9 * expected.abs()
            };
            assert!(
                (*n - expected).abs() <= tol,
                "{ctx}: expected {expected}, got {n}"
            );
        }
        other => panic!("{ctx}: expected Number({expected}), got {other:?}"),
    }
}

fn as_array_fval(v: FValue) -> (usize, usize, Vec<FValue>) {
    match v {
        FValue::Array(a) => (a.rows, a.cols, a.data.as_ref().clone()),
        other => panic!("expected Array, got {other:?}"),
    }
}

// ============================================================================
// C1: SharedCondColumn >15-digit numeric text uses Excel truncation (not f64 rounding)
// ============================================================================
#[test]
fn ocr_c1_long_numeric_text_15_sig_digit_truncation_parity() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, txt("1234567890123456"));
        sh.set(0, 1, num(500.0));
        sh.set(0, 2, num(20.0));
        sh.set(1, 0, txt("123456789012345.9"));
        sh.set(1, 1, num(75.0));
        sh.set(1, 2, num(20.0));
        for r in 2..300u32 {
            sh.set(r, 0, txt("100"));
            sh.set(r, 1, num(1.0));
            sh.set(r, 2, num(20.0));
        }

        // Local fast-path (>= 256 rows) queries
        sh.set(0, 4, fcell(r#"=COUNTIFS(A1:A300,"1234567890123456")"#));
        sh.set(1, 4, fcell(r#"=SUMIFS(B1:B300,A1:A300,"1234567890123456")"#));
        sh.set(2, 4, fcell(r#"=AVERAGEIF(A1:A300,"1234567890123456",B1:B300)"#));
        sh.set(3, 4, fcell(r#"=COUNTIFS(A1:A300,"1234567890123460")"#));
        sh.set(4, 4, fcell(r#"=COUNTIF(A1:A300,"1234567890123456")"#));
        sh.set(5, 4, fcell(r#"=SUMIF(A1:A300,"1234567890123456",B1:B300)"#));
        sh.set(6, 4, fcell(r#"=MINIFS(B1:B300,A1:A300,"1234567890123456")"#));
        sh.set(7, 4, fcell(r#"=MAXIFS(B1:B300,A1:A300,"1234567890123456")"#));
        // BuiltGroupedOrdered path: exact numeric text col + ordered numeric col
        sh.set(8, 4, fcell(r#"=SUMIFS(B1:B300,A1:A300,"1234567890123456",C1:C300,">=10")"#));
        sh.set(9, 4, fcell(r#"=COUNTIFS(A1:A300,"123456789012345.0")"#));
        sh.set(10, 4, fcell(r#"=COUNTIFS(A1:A300,"123456789012346.0")"#));

        // Scalar oracle (2 rows) for direct parity
        sh.set(0, 5, fcell(r#"=COUNTIFS(A1:A2,"1234567890123456")"#));
        sh.set(1, 5, fcell(r#"=SUMIFS(B1:B2,A1:A2,"1234567890123456")"#));
        sh.set(2, 5, fcell(r#"=AVERAGEIF(A1:A2,"1234567890123456",B1:B2)"#));
        sh.set(3, 5, fcell(r#"=COUNTIFS(A1:A2,"1234567890123460")"#));
    }

    // External single-column SharedCondColumn (5 rows triggers ext fast path)
    let mut ext = make_ext_book(1, "ext_c1.xlsx");
    ext.cache.insert((0, 0, 0), Value::Text("1234567890123456".into()));
    ext.cache.insert((0, 0, 1), Value::Number(500.0));
    for r in 1..5u32 {
        ext.cache.insert((0, r, 0), Value::Text("100".into()));
        ext.cache.insert((0, r, 1), Value::Number(1.0));
    }
    wb.links.push(ext);
    wb.sheet_mut(0)
        .set(11, 4, fcell(r#"=COUNTIFS('[1]Sheet1'!A1:A5,"1234567890123456")"#));
    wb.sheet_mut(0)
        .set(12, 4, fcell(r#"=COUNTIFS('[1]Sheet1'!A1:A5,"1234567890123460")"#));
    wb.sheet_mut(0)
        .set(13, 4, fcell(r#"=SUMIFS('[1]Sheet1'!B1:B5,'[1]Sheet1'!A1:A5,"1234567890123456")"#));

    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 4), Value::Number(1.0));
    assert_eq!(sh.value(1, 4), Value::Number(500.0));
    assert_eq!(sh.value(2, 4), Value::Number(500.0));
    assert_eq!(sh.value(3, 4), Value::Number(0.0));
    assert_eq!(sh.value(4, 4), Value::Number(1.0));
    assert_eq!(sh.value(5, 4), Value::Number(500.0));
    assert_eq!(sh.value(6, 4), Value::Number(500.0));
    assert_eq!(sh.value(7, 4), Value::Number(500.0));
    assert_eq!(sh.value(8, 4), Value::Number(500.0));
    assert_eq!(sh.value(9, 4), Value::Number(1.0));
    assert_eq!(sh.value(10, 4), Value::Number(0.0));

    // Parity with scalar oracle
    for r in 0..4u32 {
        assert_eq!(sh.value(r, 4), sh.value(r, 5), "row {r} fast vs scalar parity");
    }

    // External link parity
    assert_eq!(sh.value(11, 4), Value::Number(1.0));
    assert_eq!(sh.value(12, 4), Value::Number(0.0));
    assert_eq!(sh.value(13, 4), Value::Number(500.0));
}

// ============================================================================
// C2: SumProductGroupIndex::GroupedOrdered double-double + overflow/cancellation guard
// ============================================================================
#[test]
fn ocr_c2_sumproduct_grouped_ordered_cancellation_and_overflow_parity() {
    // Case 1: Catastrophic cancellation from unmatched 1e16 row
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, txt("Sales"));
        sh.set(0, 1, num(1.0));
        sh.set(0, 2, num(1e16));
        for r in 1..300u32 {
            sh.set(r, 0, txt("Sales"));
            sh.set(r, 1, num(10.0));
            sh.set(r, 2, num(0.1));
        }
        sh.set(0, 4, fcell(r#"=SUMPRODUCT((A1:A300="Sales")*(B1:B300>=10)*C1:C300)"#));
    }
    recalc_all_force(&mut wb);
    assert_num_close(&wb.sheet(0).value(0, 4), 29.9, "C2 cancellation");

    // Case 2: Unmatched 1e308 rows causing Inf - Inf = NaN
    let mut wb2 = Workbook::new_blank();
    {
        let sh = wb2.sheet_mut(0);
        for r in 0..2u32 {
            sh.set(r, 0, txt("Sales"));
            sh.set(r, 1, num(1.0));
            sh.set(r, 2, num(1e308));
        }
        for r in 2..300u32 {
            sh.set(r, 0, txt("Sales"));
            sh.set(r, 1, num(10.0));
            sh.set(r, 2, num(5.0));
        }
        sh.set(0, 4, fcell(r#"=SUMPRODUCT((A1:A300="Sales")*(B1:B300>=10)*C1:C300)"#));
    }
    recalc_all_force(&mut wb2);
    assert_num_close(&wb2.sheet(0).value(0, 4), 298.0 * 5.0, "C2 inf poison");

    // Case 3: Unmatched 1e12 + 1e-5 + matched 1e-25 (sub-dd AND sub-ULP f64 abs absorption)
    // Also verify all-zero matched slice in a high-magnitude group stays exact 0.0.
    let mut wb3 = Workbook::new_blank();
    {
        let sh = wb3.sheet_mut(0);
        sh.set(0, 0, txt("Sales"));
        sh.set(0, 1, num(1.0));
        sh.set(0, 2, num(1e12));
        sh.set(1, 0, txt("Sales"));
        sh.set(1, 1, num(2.0));
        sh.set(1, 2, num(1e-5));
        sh.set(2, 0, txt("Sales"));
        sh.set(2, 1, num(10.0));
        sh.set(2, 2, num(1e-25));
        sh.set(3, 0, txt("ZeroGroup"));
        sh.set(3, 1, num(1.0));
        sh.set(3, 2, num(1e12));
        sh.set(4, 0, txt("ZeroGroup"));
        sh.set(4, 1, num(10.0));
        sh.set(4, 2, num(0.0));
        for r in 5..300u32 {
            sh.set(r, 0, txt("Other"));
            sh.set(r, 1, num(10.0));
            sh.set(r, 2, num(1.0));
        }
        sh.set(0, 4, fcell(r#"=SUMPRODUCT((A1:A300="Sales")*(B1:B300>=10)*C1:C300)"#));
        sh.set(1, 4, fcell(r#"=SUMPRODUCT((A1:A300="ZeroGroup")*(B1:B300>=10)*C1:C300)"#));
    }
    recalc_all_force(&mut wb3);
    assert_num_close(&wb3.sheet(0).value(0, 4), 1e-25, "C2 sub-ULP 1e-25 vs 1e12+1e-5");
    assert_num_close(&wb3.sheet(0).value(1, 4), 0.0, "C2 all-zero slice");
}

// ============================================================================
// H20: extract_wildcard_anchors drops `~` on non-wildcard escapes and trailing lone `~`
// ============================================================================
#[test]
fn ocr_h20_wildcard_anchors_tilde_escape_and_trailing_tilde_parity() {
    let mut wb = Workbook::new_blank();
    let samples = ["ab1", "xyzabc", "a~b1", "abc~", "a~*z", "a*z", "~foo"];
    {
        let sh = wb.sheet_mut(0);
        for (i, s) in samples.iter().enumerate() {
            sh.set(i as u32, 0, txt(s));
            sh.set(i as u32, 1, num(10.0 * (i as f64 + 1.0)));
        }
        for r in samples.len() as u32..300 {
            sh.set(r, 0, txt("other"));
            sh.set(r, 1, num(1.0));
        }

        let patterns = [
            "a~b*",
            "*abc~",
            "a~~b*",
            "a~~~*z",
            "a~*z",
            "~~*",
            "*~",
        ];
        for (i, pat) in patterns.iter().enumerate() {
            let r = i as u32;
            // Fast path (300 rows)
            sh.set(r, 3, fcell(&format!(r#"=COUNTIF(A1:A300,"{pat}")"#)));
            sh.set(r, 4, fcell(&format!(r#"=SUMIF(A1:A300,"{pat}",B1:B300)"#)));
            sh.set(r, 5, fcell(&format!(r#"=COUNTIFS(A1:A300,"{pat}")"#)));
            // Scalar oracle (7 rows, excludes "other")
            sh.set(r, 6, fcell(&format!(r#"=COUNTIF(A1:A7,"{pat}")"#)));
            sh.set(r, 7, fcell(&format!(r#"=SUMIF(A1:A7,"{pat}",B1:B7)"#)));
        }
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    // Patterns 0..6 don't match "other"
    for r in 0..6u32 {
        assert_eq!(sh.value(r, 3), sh.value(r, 6), "pattern #{r} COUNTIF parity");
        assert_eq!(sh.value(r, 4), sh.value(r, 7), "pattern #{r} SUMIF parity");
        assert_eq!(sh.value(r, 5), sh.value(r, 6), "pattern #{r} COUNTIFS parity");
    }
    // Check explicit expected hits for key patterns
    assert_eq!(sh.value(0, 3), Value::Number(2.0)); // "a~b*" -> "ab1", "abc~"
    assert_eq!(sh.value(1, 3), Value::Number(1.0)); // "*abc~" -> "xyzabc"
    assert_eq!(sh.value(2, 3), Value::Number(1.0)); // "a~~b*" -> "a~b1"
    assert_eq!(sh.value(3, 3), Value::Number(1.0)); // "a~~~*z" -> "a~*z"
    assert_eq!(sh.value(4, 3), Value::Number(1.0)); // "a~*z" -> "a*z"
    assert_eq!(sh.value(5, 3), Value::Number(1.0)); // "~~*" -> "~foo"
    assert_eq!(sh.value(6, 3), Value::Number(300.0)); // "*~" -> all 300 text cells
}

// ============================================================================
// H21: High-cardinality (>=131,072 unique keys) pure numeric-text wildcard & relational scan
// ============================================================================
#[test]
fn ocr_h21_high_cardinality_numeric_text_wildcard_and_relational() {
    const N: u32 = 135_000;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..N {
            sh.set(r, 0, txt(&format!("{:06}", r + 1)));
        }
        sh.set(0, 2, fcell(r#"=COUNTIFS(A1:A135000,"000*")"#));
        sh.set(1, 2, fcell(r#"=COUNTIFS(A1:A135000,"*")"#));
        sh.set(2, 2, fcell(r#"=COUNTIFS(A1:A135000,"<>000*")"#));
        // Non-numeric text relational criterion (pure numeric ">134990" matches strict numbers only in Excel!)
        sh.set(3, 2, fcell(r#"=COUNTIFS(A1:A135000,">134990a")"#));
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 2), Value::Number(999.0));
    assert_eq!(sh.value(1, 2), Value::Number(N as f64));
    assert_eq!(sh.value(2, 2), Value::Number((N - 999) as f64));
    assert_eq!(sh.value(3, 2), Value::Number(10.0));
}

// ============================================================================
// H22: BuiltGroupedOrdered magnitude cap, overflow check, and cancellation fallback
// ============================================================================
#[test]
fn ocr_h22_built_grouped_ordered_magnitude_overflow_and_cancellation() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        // Group "G1": unmatched 1e35 + matched 1.0
        sh.set(0, 0, txt("G1"));
        sh.set(0, 1, num(1.0));
        sh.set(0, 2, num(1e35));
        sh.set(1, 0, txt("G1"));
        sh.set(1, 1, num(10.0));
        sh.set(1, 2, num(1.0));
        // Group "G2": two unmatched 1e308 + matched 5.0
        sh.set(2, 0, txt("G2"));
        sh.set(2, 1, num(1.0));
        sh.set(2, 2, num(1e308));
        sh.set(3, 0, txt("G2"));
        sh.set(3, 1, num(2.0));
        sh.set(3, 2, num(1e308));
        // Group "G3": unmatched 1e12 + 1e-5 + matched 1e-25 (sub-dd AND sub-ULP f64 abs absorption)
        sh.set(4, 0, txt("G3"));
        sh.set(4, 1, num(1.0));
        sh.set(4, 2, num(1e12));
        sh.set(5, 0, txt("G3"));
        sh.set(5, 1, num(2.0));
        sh.set(5, 2, num(1e-5));
        sh.set(6, 0, txt("G3"));
        sh.set(6, 1, num(10.0));
        sh.set(6, 2, num(1e-25));
        // Group "G4": unmatched 1e12 + matched 0.0
        sh.set(7, 0, txt("G4"));
        sh.set(7, 1, num(1.0));
        sh.set(7, 2, num(1e12));
        sh.set(8, 0, txt("G4"));
        sh.set(8, 1, num(10.0));
        sh.set(8, 2, num(0.0));
        for r in 9..300u32 {
            sh.set(r, 0, txt("G2"));
            sh.set(r, 1, num(10.0));
            sh.set(r, 2, num(5.0));
        }

        sh.set(0, 4, fcell(r#"=SUMIFS(C1:C300,A1:A300,"G1",B1:B300,">=10")"#));
        sh.set(1, 4, fcell(r#"=AVERAGEIFS(C1:C300,A1:A300,"G1",B1:B300,">=10")"#));
        sh.set(2, 4, fcell(r#"=SUMIFS(C1:C300,A1:A300,"G2",B1:B300,">=10")"#));
        sh.set(3, 4, fcell(r#"=SUMIFS(C1:C300,A1:A300,"G3",B1:B300,">=10")"#));
        sh.set(4, 4, fcell(r#"=COUNTIFS(A1:A300,"G2",B1:B300,">=10")"#));
        sh.set(6, 4, fcell(r#"=AVERAGEIFS(C1:C300,A1:A300,"G3",B1:B300,">=10")"#));
        sh.set(7, 4, fcell(r#"=SUMIFS(C1:C300,A1:A300,"G4",B1:B300,">=10")"#));
    }

    // External 5-row BuiltGroupedOrdered overflow repro
    let mut ext = make_ext_book(1, "ext_h22.xlsx");
    for (r, (b, c)) in [
        (1.0, 1e308),
        (2.0, 1e308),
        (10.0, 5.0),
        (11.0, 6.0),
        (12.0, 7.0),
    ]
    .into_iter()
    .enumerate()
    {
        ext.cache.insert((0, r as u32, 0), Value::Text("Sales".into()));
        ext.cache.insert((0, r as u32, 1), Value::Number(b));
        ext.cache.insert((0, r as u32, 2), Value::Number(c));
    }
    wb.links.push(ext);
    wb.sheet_mut(0).set(
        5,
        4,
        fcell(r#"=SUMIFS('[1]Sheet1'!C1:C5,'[1]Sheet1'!A1:A5,"Sales",'[1]Sheet1'!B1:B5,">=10")"#),
    );

    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_num_close(&sh.value(0, 4), 1.0, "H22 G1 1e35");
    assert_num_close(&sh.value(1, 4), 1.0, "H22 G1 AVG");
    assert_num_close(&sh.value(2, 4), 291.0 * 5.0, "H22 G2 1e308");
    assert_num_close(&sh.value(3, 4), 1e-25, "H22 G3 sub-ULP 1e-25 vs 1e12+1e-5");
    assert_eq!(sh.value(4, 4), Value::Number(291.0));
    assert_num_close(&sh.value(5, 4), 18.0, "H22 external 1e308");
    assert_num_close(&sh.value(6, 4), 1e-25, "H22 G3 AVG sub-ULP 1e-25");
    assert_num_close(&sh.value(7, 4), 0.0, "H22 G4 all-zero slice");

    // Single-column SortedFloat sub-ULP absorption parity (query_fn + query_interval)
    let mut wb_sf = Workbook::new_blank();
    {
        let sh = wb_sf.sheet_mut(0);
        sh.set(0, 0, num(1.0));
        sh.set(0, 1, num(1e12));
        sh.set(1, 0, num(2.0));
        sh.set(1, 1, num(1e-5));
        sh.set(2, 0, num(10.0));
        sh.set(2, 1, num(1e-25));
        for r in 3..300u32 {
            sh.set(r, 0, num(100.0));
            sh.set(r, 1, num(0.0));
        }
        sh.set(0, 3, fcell(r#"=SUMIF(A1:A300,">=10",B1:B300)"#));
        sh.set(1, 3, fcell(r#"=SUMIFS(B1:B300,A1:A300,">=10",A1:A300,"<=50")"#));
        sh.set(2, 3, fcell(r#"=AVERAGEIF(A1:A300,">=10",B1:B300)"#));
        sh.set(3, 3, fcell(r#"=SUMIF(A1:A300,">=100",B1:B300)"#));
    }
    recalc_all_force(&mut wb_sf);
    let sh_sf = wb_sf.sheet(0);
    assert_num_close(&sh_sf.value(0, 3), 1e-25, "SortedFloat query_fn sub-ULP 1e-25");
    assert_num_close(&sh_sf.value(1, 3), 1e-25, "SortedFloat query_interval sub-ULP 1e-25");
    assert_num_close(&sh_sf.value(2, 3), 1e-25 / 298.0, "SortedFloat AVERAGEIF sub-ULP 1e-25");
    assert_num_close(&sh_sf.value(3, 3), 0.0, "SortedFloat all-zero slice");
}

// ============================================================================
// H23: mixed_ifs_args preserves trimmed blank tail count for COUNTIFS
// ============================================================================
#[test]
fn ocr_h23_mixed_ifs_whole_column_blank_tail_count() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, txt("x"));
    let mut ext = make_ext_book(1, "ext_h23.xlsx");
    ext.cache.insert((0, 0, 0), Value::Text("x".into()));
    wb.links.push(ext);

    {
        let sh = wb.sheet_mut(0);
        // Mixed local + external whole-column COUNTIFS matching blanks
        sh.set(0, 3, fcell(r#"=COUNTIFS(A:A,"",'[1]Sheet1'!A:A,"")"#));
        // Multi-column external whole-column COUNTIFS matching blanks
        sh.set(1, 3, fcell(r#"=COUNTIFS('[1]Sheet1'!A:B,"")"#));
        // Mixed where one criterion does NOT match blanks -> must NOT add skipped tail
        sh.set(2, 3, fcell(r#"=COUNTIFS(A:A,"",'[1]Sheet1'!A:A,"x")"#));
        // Mixed with non-empty mismatch criterion
        sh.set(3, 3, fcell(r#"=COUNTIFS(A:A,"x",'[1]Sheet1'!A:A,"x")"#));
        // Array-lifted criteria on mixed whole-column COUNTIFS
        sh.set(4, 3, fcell(r#"=COUNTIFS(A:A,{"","x"},'[1]Sheet1'!A:A,"")"#));
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 3), Value::Number(1_048_575.0));
    assert_eq!(sh.value(1, 3), Value::Number(2.0 * 1_048_576.0 - 1.0));
    assert_eq!(sh.value(2, 3), Value::Number(0.0));
    assert_eq!(sh.value(3, 3), Value::Number(1.0));
    assert_eq!(sh.value(4, 3), Value::Number(1_048_575.0));
    assert_eq!(sh.value(4, 4), Value::Number(0.0));
}

// ============================================================================
// H24: PIVOTBY with omitted row_fields and whole-column filter_array
// ============================================================================
#[test]
fn ocr_h24_pivotby_omitted_row_fields_whole_column_filter_array() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 1, txt("Q1"));
        sh.set(0, 2, num(10.0));
        sh.set(0, 3, bcell(true));
        sh.set(1, 1, txt("Q2"));
        sh.set(1, 2, num(20.0));
        sh.set(1, 3, bcell(true));
        sh.set(2, 1, txt("Q1"));
        sh.set(2, 2, num(5.0));
        sh.set(2, 3, bcell(false));
        sh.set(3, 1, txt("Q2"));
        sh.set(3, 2, num(30.0));
        sh.set(3, 3, bcell(true));
    }

    let whole = eval_formula(&wb, 0, "=PIVOTBY(, B:B, C:C, SUM, 0, 0, , 0, , D:D)");
    let bounded = eval_formula(&wb, 0, "=PIVOTBY(, B1:B4, C1:C4, SUM, 0, 0, , 0, , D1:D4)");
    assert_eq!(whole, bounded, "PIVOTBY whole-col vs bounded parity");
    let (rows, cols, data) = as_array_fval(whole);
    assert_eq!((rows, cols), (2, 2));
    assert_eq!(data[0], FValue::text("Q1"));
    assert_eq!(data[1], FValue::text("Q2"));
    assert_eq!(data[2], FValue::Number(10.0));
    assert_eq!(data[3], FValue::Number(50.0));

    // Mismatched filter height must still return #VALUE!
    let mismatch = eval_formula(&wb, 0, "=PIVOTBY(, B:B, C:C, SUM, 0, 0, , 0, , D1:D4)");
    assert_eq!(mismatch, FValue::Error(ErrKind::Value));
}

// ============================================================================
// H25: text_could_be_formatted_criteria_number recognizes fullwidth digits
// ============================================================================
#[test]
fn ocr_h25_fullwidth_digit_text_in_criteria_fast_paths() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, txt("１００"));
        sh.set(0, 1, num(50.0));
        sh.set(1, 0, txt("５０％"));
        sh.set(1, 1, num(25.0));
        sh.set(2, 0, txt("（１，２３４）"));
        sh.set(2, 1, num(10.0));
        for r in 3..300u32 {
            sh.set(r, 0, txt("header"));
            sh.set(r, 1, num(1.0));
        }

        sh.set(0, 3, fcell("=COUNTIF(A1:A300, 100)"));
        sh.set(1, 3, fcell("=SUMIF(A1:A300, 100, B1:B300)"));
        sh.set(2, 3, fcell("=AVERAGEIF(A1:A300, 100, B1:B300)"));
        sh.set(3, 3, fcell("=COUNTIFS(A1:A300, 0.5)"));
        sh.set(4, 3, fcell("=SUMIFS(B1:B300, A1:A300, -1234)"));
    }

    let mut ext = make_ext_book(1, "ext_h25.xlsx");
    ext.cache.insert((0, 0, 0), Value::Text("１００".into()));
    ext.cache.insert((0, 0, 1), Value::Number(50.0));
    for r in 1..5u32 {
        ext.cache.insert((0, r, 0), Value::Text("header".into()));
        ext.cache.insert((0, r, 1), Value::Number(1.0));
    }
    wb.links.push(ext);
    wb.sheet_mut(0)
        .set(5, 3, fcell("=SUMIF('[1]Sheet1'!A1:A5, 100, '[1]Sheet1'!B1:B5)"));

    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 3), Value::Number(1.0));
    assert_eq!(sh.value(1, 3), Value::Number(50.0));
    assert_eq!(sh.value(2, 3), Value::Number(50.0));
    assert_eq!(sh.value(3, 3), Value::Number(1.0));
    assert_eq!(sh.value(4, 3), Value::Number(10.0));
    assert_eq!(sh.value(5, 3), Value::Number(50.0));
}

// ============================================================================
// H26: SumProductGroupIndex 2-ULP Excel float equality and ordering
// ============================================================================
#[test]
fn ocr_h26_sumproduct_index_2ulp_float_equality_and_ordering() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..300u32 {
            // Mix 0.1+0.2 (0x3fd3333333333334) and exact 0.3 (0x3fd3333333333333)
            if r < 250 {
                sh.set(r, 0, fcell("=0.1+0.2"));
            } else {
                sh.set(r, 0, num(0.3));
            }
            sh.set(r, 1, num(10.0));
            sh.set(r, 2, txt("Sales"));
        }
        sh.set(0, 4, fcell("=SUMPRODUCT((A1:A300=0.3)*B1:B300)"));
        sh.set(1, 4, fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300>0.3)*B1:B300)"#));
        sh.set(2, 4, fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300<=0.3)*B1:B300)"#));
        sh.set(3, 4, fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300<0.3)*B1:B300)"#));
        sh.set(4, 4, fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300>=0.3)*B1:B300)"#));
        sh.set(5, 4, fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300<>0.3)*B1:B300)"#));
        // Overlapping 2-ULP multi-bound interval: >= 0.1+0.2 AND <= 0.3
        sh.set(
            6,
            4,
            fcell(r#"=SUMPRODUCT((C1:C300="Sales")*(A1:A300>=0.1+0.2)*(A1:A300<=0.3)*B1:B300)"#),
        );
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_num_close(&sh.value(0, 4), 3000.0, "H26 eq");
    assert_num_close(&sh.value(1, 4), 0.0, "H26 gt");
    assert_num_close(&sh.value(2, 4), 3000.0, "H26 le");
    assert_num_close(&sh.value(3, 4), 0.0, "H26 lt");
    assert_num_close(&sh.value(4, 4), 3000.0, "H26 ge");
    assert_num_close(&sh.value(5, 4), 0.0, "H26 neq");
    assert_num_close(&sh.value(6, 4), 3000.0, "H26 multi-bound 2-ULP");
}

// ============================================================================
// H27: dependency_batch passes has_tables (not may_use_table_ref) + worker cycle TLS merge
// ============================================================================
#[test]
fn ocr_h27_dependency_batch_defined_name_table_ref_and_worker_cycle_merge() {
    // Part A: Iterative self-cycle through defined name referencing a structured table column
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 100;
    wb.calc_max_change = 1e-12;
    wb.sheets[0].name = "Sheet1".into();
    wb.sheets[0].tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 320, 1), // A1:B321 (header row 0, data rows 1..=320)
        columns: vec!["Item".into(), "Amount".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    wb.names
        .push(("TotalAmt".into(), None, "=SUM(Sales[Amount])".into()));

    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, txt("Item"));
        sh.set(0, 1, txt("Amount"));
        // Row 1 is self-referential via `TotalAmt` (no `[` in the cell's own formula text!)
        sh.set(1, 0, txt("Cycle"));
        sh.set(1, 1, fcell("=TotalAmt*0.1+100"));
        // 319 other formula cells in Sales[Amount] + 320 downstream formulas -> triggers parallel dependency_batch
        for r in 2..=320u32 {
            sh.set(r, 0, txt(&format!("I{r}")));
            sh.set(r, 1, fcell("=0+0"));
        }
        for r in 1..=320u32 {
            sh.set(r, 3, fcell(&format!("=B{}+1", r + 1)));
        }
    }
    recalc_all_force(&mut wb);
    let expected = 100.0 / 0.9;
    assert_num_close(&wb.sheet(0).value(1, 1), expected, "H27 iterative convergence");
    assert!(
        wb.runtime_cycle_cells.contains(&(0, 1, 1)),
        "H27 cycle cell (0,1,1) must be recorded in runtime_cycle_cells, got {:?}",
        wb.runtime_cycle_cells
    );

    // Part B: Non-iterative mode reports Circular and records runtime_cycle_cells
    let mut wb_non_iter = wb.clone();
    wb_non_iter.calc_iterate = false;
    recalc_all_force(&mut wb_non_iter);
    assert_eq!(
        wb_non_iter.sheet(0).value(1, 1),
        Value::Error(ErrKind::Circular)
    );
    assert!(wb_non_iter.runtime_cycle_cells.contains(&(0, 1, 1)));

    // Part C: Acyclic dependency order through defined name referencing table column in parallel batch
    let mut wb_acyc = Workbook::new_blank();
    wb_acyc.sheets[0].name = "Sheet1".into();
    wb_acyc.sheets[0].tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 320, 1),
        columns: vec!["Item".into(), "Amount".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    wb_acyc
        .names
        .push(("TotalAmt".into(), None, "=SUM(Sales[Amount])".into()));
    {
        let sh = wb_acyc.sheet_mut(0);
        sh.set(0, 0, txt("Item"));
        sh.set(0, 1, txt("Amount"));
        for r in 1..=320u32 {
            sh.set(r, 0, num(r as f64));
            sh.set(r, 1, fcell(&format!("=A{}*2", r + 1)));
            // Depends on `TotalAmt` without any `[` in formula text
            sh.set(r, 3, fcell(&format!("=TotalAmt+{}", r)));
        }
    }
    recalc_all_force(&mut wb_acyc);
    let total = (1..=320u64).sum::<u64>() as f64 * 2.0;
    assert_num_close(&wb_acyc.sheet(0).value(1, 3), total + 1.0, "H27 acyclic parallel order");
    assert_num_close(&wb_acyc.sheet(0).value(320, 3), total + 320.0, "H27 acyclic parallel tail");
}

// ============================================================================
// H28: 1-arg CELL("contents") / CELL("type") rejected from parallel plan & cycles recorded
// ============================================================================
#[test]
fn ocr_h28_one_arg_cell_contents_and_type_self_cycle_in_parallel_batch() {
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 10;
    wb.calc_max_change = 0.0;
    wb.names
        .push(("SelfViaName".into(), None, r#"=CELL("contents")+1"#.into()));
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, fcell(r#"=CELL("contents")+1"#));
        sh.set(1, 0, fcell("=SelfViaName"));
        sh.set(2, 0, fcell(r#"=IF(CELL("type")="v",1,0)"#));
        // Pad with 350 formulas so parallel dependency_batch triggers
        for r in 3..360u32 {
            sh.set(r, 1, num(r as f64));
            sh.set(r, 0, fcell(&format!("=B{}+1", r + 1)));
        }
    }
    recalc_all_force(&mut wb);
    assert_num_close(&wb.sheet(0).value(0, 0), 10.0, "H28 direct CELL(contents)");
    assert_num_close(&wb.sheet(0).value(1, 0), 10.0, "H28 named CELL(contents) worker merge");
    assert!(
        wb.runtime_cycle_cells.contains(&(0, 0, 0)),
        "H28 (0,0,0) must be in runtime_cycle_cells: {:?}",
        wb.runtime_cycle_cells
    );
    assert!(
        wb.runtime_cycle_cells.contains(&(0, 1, 0)),
        "H28 (0,1,0) via defined name must be in runtime_cycle_cells: {:?}",
        wb.runtime_cycle_cells
    );
    assert!(
        wb.runtime_cycle_cells.contains(&(0, 2, 0)),
        "H28 (0,2,0) CELL(type) must be in runtime_cycle_cells: {:?}",
        wb.runtime_cycle_cells
    );

    // Non-iterative mode: must report Circular and record runtime_cycle_cells
    let mut wb_non_iter = wb.clone();
    wb_non_iter.calc_iterate = false;
    recalc_all_force(&mut wb_non_iter);
    assert_eq!(
        wb_non_iter.sheet(0).value(0, 0),
        Value::Error(ErrKind::Circular)
    );
    assert_eq!(
        wb_non_iter.sheet(0).value(1, 0),
        Value::Error(ErrKind::Circular)
    );
    assert!(wb_non_iter.runtime_cycle_cells.contains(&(0, 0, 0)));
    assert!(wb_non_iter.runtime_cycle_cells.contains(&(0, 1, 0)));
}

// ============================================================================
// M14: External SUMIF / AVERAGEIF offset sum anchor clips to sheet edge (1_048_575)
// ============================================================================
#[test]
fn ocr_m14_external_sumif_averageif_offset_anchor_clipping() {
    let mut wb = Workbook::new_blank();
    let mut ext = make_ext_book(1, "ext_m14.xlsx");
    for r in 0..5u32 {
        let cond = if r % 2 == 0 { 10.0 } else { -5.0 };
        let amt = (r + 1) as f64 * 100.0;
        wb.sheet_mut(0).set(r, 0, num(cond));
        wb.sheet_mut(0).set(r, 1, num(amt));
        ext.cache.insert((0, r, 0), Value::Number(cond));
        ext.cache.insert((0, r, 1), Value::Number(amt));
    }
    wb.links.push(ext);

    {
        let sh = wb.sheet_mut(0);
        // Local reference results
        sh.set(0, 3, fcell(r#"=SUMIF(A:A,">0",B2)"#));
        sh.set(1, 3, fcell(r#"=AVERAGEIF(A:A,">0",B2)"#));
        sh.set(2, 3, fcell(r#"=AVERAGEIF(A:A,">0",B2:D5)"#));
        // External equivalents
        sh.set(0, 4, fcell(r#"=SUMIF('[1]Sheet1'!A:A,">0",'[1]Sheet1'!B2)"#));
        sh.set(1, 4, fcell(r#"=AVERAGEIF('[1]Sheet1'!A:A,">0",'[1]Sheet1'!B2)"#));
        sh.set(2, 4, fcell(r#"=AVERAGEIF('[1]Sheet1'!A:A,">0",'[1]Sheet1'!B2:D5)"#));
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    // Rows 0, 2, 4 match ">0" -> shifted by +1 -> B2(200), B4(400), B6(empty) -> sum=600, avg=300
    assert_num_close(&sh.value(0, 3), 600.0, "M14 local SUMIF");
    assert_num_close(&sh.value(1, 3), 300.0, "M14 local AVERAGEIF");
    assert_eq!(sh.value(0, 4), sh.value(0, 3), "M14 ext SUMIF parity");
    assert_eq!(sh.value(1, 4), sh.value(1, 3), "M14 ext AVERAGEIF parity");
    assert_eq!(sh.value(2, 4), sh.value(2, 3), "M14 ext multi-col anchor AVERAGEIF parity");
}

// ============================================================================
// M15: ErrKind::Circular matches "#REF!" across all criteria indexes & cache keys
// ============================================================================
#[test]
fn ocr_m15_criteria_err_circular_matches_ref_and_cache_no_poison() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        // Row 0: Circular error; Row 1: Ref error; Rows 2..300: plain numbers
        sh.set(0, 0, fcell("=A1"));
        sh.set(0, 1, num(100.0));
        sh.set(1, 0, fcell("=#REF!"));
        sh.set(1, 1, num(250.0));
        for r in 2..300u32 {
            sh.set(r, 0, num(r as f64));
            sh.set(r, 1, num(1.0));
        }

        // Single-col fast paths (COUNTIF, SUMIF, COUNTIFS, SUMIFS, <>)
        sh.set(0, 3, fcell(r##"=COUNTIF(A1:A300,"#REF!")"##));
        sh.set(1, 3, fcell("=COUNTIF(A1:A300,A1)")); // Circular criterion
        sh.set(2, 3, fcell("=COUNTIF(A1:A300,A2)")); // Ref criterion
        sh.set(3, 3, fcell(r##"=SUMIF(A1:A300,"#REF!",B1:B300)"##));
        sh.set(4, 3, fcell("=SUMIF(A1:A300,A1,B1:B300)"));
        sh.set(5, 3, fcell(r##"=COUNTIFS(A1:A300,"#REF!")"##));
        sh.set(6, 3, fcell(r##"=COUNTIFS(A1:A300,"<>#REF!")"##));
        sh.set(7, 3, fcell(r##"=SUMIFS(B1:B300,A1:A300,"#REF!")"##));
        // Expanding SUMIF/COUNTIF
        sh.set(8, 3, fcell(r##"=COUNTIF($A$1:A300,"#REF!")"##));
        sh.set(9, 3, fcell(r##"=SUMIF($A$1:A300,"#REF!",$B$1:B300)"##));
        // Array-lifted criteria (>= 16 entries -> scan_sparse_ifs_many_typed hash buckets!)
        sh.set(
            10,
            3,
            fcell(
                r##"=COUNTIF(A1:A300,{"#REF!","#DIV/0!","x1","x2","x3","x4","x5","x6","x7","x8","x9","x10","x11","x12","x13","x14"})"##,
            ),
        );
        // Scalar 2-row oracle
        sh.set(0, 4, fcell(r##"=COUNTIF(A1:A2,"#REF!")"##));
        sh.set(3, 4, fcell(r##"=SUMIF(A1:A2,"#REF!",B1:B2)"##));
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::Error(ErrKind::Circular));
    assert_eq!(sh.value(1, 0), Value::Error(ErrKind::Ref));

    assert_eq!(sh.value(0, 3), Value::Number(2.0));
    assert_eq!(sh.value(1, 3), Value::Number(2.0));
    assert_eq!(sh.value(2, 3), Value::Number(2.0));
    assert_eq!(sh.value(3, 3), Value::Number(350.0));
    assert_eq!(sh.value(4, 3), Value::Number(350.0));
    assert_eq!(sh.value(5, 3), Value::Number(2.0));
    assert_eq!(sh.value(6, 3), Value::Number(298.0));
    assert_eq!(sh.value(7, 3), Value::Number(350.0));
    assert_eq!(sh.value(8, 3), Value::Number(2.0));
    assert_eq!(sh.value(9, 3), Value::Number(350.0));
    assert_eq!(sh.value(10, 3), Value::Number(2.0));
    assert_eq!(sh.value(0, 3), sh.value(0, 4));
    assert_eq!(sh.value(3, 3), sh.value(3, 4));
}

// ============================================================================
// M16: scan_sparse_ifs_many_typed consistent collation key for zero-weight chars
// ============================================================================
#[test]
fn ocr_m16_sparse_ifs_many_zero_weight_unicode_collation_parity() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        // Row 0 contains zero-weight Unicode char U+200C (ZWNJ) and row 1 contains U+00AD (SHY),
        // both of which collate equal to "ab" under Windows zh-CN LCMapStringEx!
        sh.set(0, 0, txt("a\u{200C}b"));
        sh.set(0, 1, txt("g1"));
        sh.set(0, 2, num(60.0));
        sh.set(1, 0, txt("a\u{00AD}b"));
        sh.set(1, 1, txt("g1"));
        sh.set(1, 2, num(40.0));
        for r in 2..300u32 {
            sh.set(r, 0, txt("zz"));
            sh.set(r, 1, txt("g1"));
            sh.set(r, 2, num(1.0));
        }

        // Scalar 2-row oracle (uses compare_text / formula_text_key directly)
        sh.set(0, 4, fcell(r#"=SUMIFS(C1:C2,A1:A2,"ab")"#));
        // Whole-column array-lifted >= 16 pure ASCII-alphanumeric criteria -> hits scan_sparse_ifs_many_typed hash buckets!
        sh.set(
            1,
            4,
            fcell(
                r#"=SUMIFS(C:C,A:A,{"ab","k1","k2","k3","k4","k5","k6","k7","k8","k9","k10","k11","k12","k13","k14","k15"})"#,
            ),
        );
        // Multi-condition version (hits multi_buckets)
        sh.set(
            2,
            4,
            fcell(
                r#"=SUMIFS(C:C,A:A,{"ab","k1","k2","k3","k4","k5","k6","k7","k8","k9","k10","k11","k12","k13","k14","k15"},B:B,"g1")"#,
            ),
        );
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    let scalar_expected = sh.value(0, 4);
    assert_eq!(sh.value(1, 4), scalar_expected, "M16 single-cond hash bucket parity");
    assert_eq!(sh.value(2, 4), scalar_expected, "M16 multi-cond hash bucket parity");
    // On Windows LCMapStringEx collation, U+200C and U+00AD are zero-weight -> 60 + 40 = 100.0
    #[cfg(windows)]
    assert_eq!(scalar_expected, Value::Number(100.0));
}

// ============================================================================
// M18: SUMPRODUCT deferred scale overflow, unmatched val overflow, Inf*0=NaN
// ============================================================================
#[test]
fn ocr_m18_sumproduct_deferred_scale_overflow_and_inf_times_zero() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        // Case 1: Deferred `* 1e200` scale masks row-level overflow (1e200 * 1e200 = Inf)
        sh.set(0, 0, txt("x"));
        sh.set(0, 1, num(1e200));
        sh.set(1, 0, txt("x"));
        sh.set(1, 1, num(-1e200));
        for r in 2..300u32 {
            sh.set(r, 0, txt("y"));
            sh.set(r, 1, num(1.0));
        }
        sh.set(0, 10, fcell(r#"=SUMPRODUCT((A1:A300="x")*B1:B300*1e200)"#));
        // Scalar oracle (2 rows)
        sh.set(0, 11, fcell(r#"=SUMPRODUCT((A1:A2="x")*B1:B2*1e200)"#));

        // Case 2: Unmatched row overflow in val_cols (`(A="x")*C*D` vs `C*D*(A="x")`)
        sh.set(0, 2, txt("y")); // unmatched
        sh.set(0, 3, num(1e200));
        sh.set(0, 4, num(1e200));
        for r in 1..300u32 {
            sh.set(r, 2, txt("x"));
            sh.set(r, 3, num(2.0));
            sh.set(r, 4, num(3.0));
        }
        sh.set(1, 10, fcell(r#"=SUMPRODUCT((C1:C300="x")*D1:D300*E1:E300)"#));
        sh.set(2, 10, fcell(r#"=SUMPRODUCT(D1:D300*E1:E300*(C1:C300="x"))"#));

        // Case 3: Chunked SUMPRODUCT `1e200 * 1e200 * 0 = Inf * 0 = NaN (#NUM!)`
        // Cols F, G, H (300 dense rows): row 0 has 1e200, 1e200, 0 (rest 0)
        sh.set(0, 5, num(1e200));
        sh.set(0, 6, num(1e200));
        sh.set(0, 7, num(0.0));
        for r in 1..300u32 {
            sh.set(r, 5, num(1.0));
            sh.set(r, 6, num(1.0));
            sh.set(r, 7, num(0.0));
        }
        sh.set(3, 10, fcell("=SUMPRODUCT(F1:F300,G1:G300,H1:H300)"));
        // Reversed order: 0 * 1e200 * 1e200 = 0
        sh.set(4, 10, fcell("=SUMPRODUCT(H1:H300,F1:F300,G1:G300)"));
        // AllEmpty third arg (col I completely empty)
        sh.set(5, 10, fcell("=SUMPRODUCT(F1:F300,G1:G300,I1:I300)"));

        // Case 4: Sparse SUMPRODUCT (only row 0 occupied out of 500 rows): `1e200 * 1e200 * "" = #NUM!`
        let mut s2 = Sheet::new("Sparse");
        s2.set(0, 0, num(1e200));
        s2.set(0, 1, num(1e200));
        s2.set(0, 2, txt("not_a_num"));
        s2.set(0, 4, fcell("=SUMPRODUCT(A1:A500,B1:B500,C1:C500)"));
        s2.set(1, 4, fcell("=SUMPRODUCT(C1:C500,A1:A500,B1:B500)"));
        wb.sheets.push(s2);
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 10), Value::Error(ErrKind::Num));
    assert_eq!(sh.value(0, 10), sh.value(0, 11));
    assert_num_close(&sh.value(1, 10), 299.0 * 6.0, "M18 unmatched row in (A=x)*D*E");
    assert_eq!(sh.value(2, 10), Value::Error(ErrKind::Num));
    assert_eq!(sh.value(3, 10), Value::Error(ErrKind::Num));
    assert_num_close(&sh.value(4, 10), 0.0, "M18 reversed 0*1e200*1e200");
    assert_eq!(sh.value(5, 10), Value::Error(ErrKind::Num));

    let s2 = wb.sheet(1);
    assert_eq!(s2.value(0, 4), Value::Error(ErrKind::Num));
    assert_num_close(&s2.value(1, 4), 0.0, "M18 sparse reversed");
}

// ============================================================================
// M19: sparse_vec_shape / build_sparse_vec_expr validates sheet exists in ROW(...)
// ============================================================================
#[test]
fn ocr_m19_filter_row_missing_sheet_returns_ref() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..300u32 {
            sh.set(r, 0, num((r + 1) as f64));
        }
    }
    assert_eq!(
        eval_formula(&wb, 0, "=FILTER(A1:A300, ROW(MissingSheet!A1:A300)=5)"),
        FValue::Error(ErrKind::Ref)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=FILTER(A1:A300, ROW(MissingSheet!A1:A300)<=5)"),
        FValue::Error(ErrKind::Ref)
    );
}

// ============================================================================
// M20: eval_row_seq_indices honors 2-ULP Excel float equality tolerance
// ============================================================================
#[test]
fn ocr_m20_filter_row_seq_2ulp_float_tolerance() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..300u32 {
            sh.set(r, 0, num(101.0 + r as f64));
        }
    }
    // (0.1 + 0.2) * 10 = 3.0000000000000004 (1 ULP above 3.0)
    let (eq_rows, eq_cols, eq_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)=(0.1+0.2)*10)",
    ));
    assert_eq!((eq_rows, eq_cols), (1, 1));
    assert_eq!(eq_data, vec![FValue::Number(103.0)]);

    let (_, _, lt_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)<(0.1+0.2)*10)",
    ));
    assert_eq!(lt_data, vec![FValue::Number(101.0), FValue::Number(102.0)]);

    let (_, _, le_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)<=(0.1+0.2)*10)",
    ));
    assert_eq!(
        le_data,
        vec![FValue::Number(101.0), FValue::Number(102.0), FValue::Number(103.0)]
    );

    let (gt_rows, _, gt_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)>(0.1+0.2)*10)",
    ));
    assert_eq!(gt_rows, 297);
    assert_eq!(gt_data[0], FValue::Number(104.0));

    let (ge_rows, _, ge_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)>=(0.1+0.2)*10)",
    ));
    assert_eq!(ge_rows, 298);
    assert_eq!(ge_data[0], FValue::Number(103.0));

    let (ne_rows, _, ne_data) = as_array_fval(eval_formula(
        &wb,
        0,
        "=FILTER(A1:A300, ROW(A1:A300)<>(0.1+0.2)*10)",
    ));
    assert_eq!(ne_rows, 299);
    assert_eq!(ne_data[0], FValue::Number(101.0));
    assert_eq!(ne_data[1], FValue::Number(102.0));
    assert_eq!(ne_data[2], FValue::Number(104.0));
}

// ============================================================================
// L7: Wildcard SUMIF fast path guards against dictionary-order cancellation drift
// ============================================================================
#[test]
fn ocr_l7_wildcard_sumif_row_order_cancellation_parity() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        let mut rows = [("a1", 1e16_f64), ("c1", 1.), ("b1", -1e16)];
        let original = rows.iter().fold(0., |v, (_, x)| v + *x);
        for (r, (name, amount)) in rows.iter().enumerate() {
            sh.set(r as u32, 0, txt(name));
            sh.set(r as u32, 1, num(*amount));
        }
        rows.sort_by_key(|r| r.0);
        let sorted = rows.iter().fold(0., |v, (_, x)| v + *x);
        assert_eq!((original, sorted), (0., 1.), "fixture must distinguish row and key order");
        for r in 3..300u32 {
            sh.set(r, 0, txt("zzz"));
            sh.set(r, 1, num(0.0));
        }

        // Fast path (300 rows) vs scalar oracle (3 rows)
        sh.set(0, 3, fcell(r#"=SUMIF(A1:A300,"??",B1:B300)"#));
        sh.set(1, 3, fcell(r#"=SUMIF(A1:A3,"??",B1:B3)"#));
    }
    recalc_all_force(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(1, 3), Value::Number(0.0));
    assert_eq!(
        sh.value(0, 3),
        sh.value(1, 3),
        "L7 wildcard SUMIF fast path must preserve source row-order cancellation parity"
    );
}
