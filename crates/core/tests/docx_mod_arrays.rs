//! Phase 2 Bucket 3 (`codex/docx-mod-arrays`) comprehensive integration tests for
//! all 12 confirmed P0/P1/P2 bugs from the `常用函数.docx` deep audit (#89):
//! P0-3, P0-4, P0-5, P0-6, P1-4, P1-5b, P1-6, P1-7, P1-8, P1-9, P2-4, P2-6a, P2-7a, P2-7c-mod.

use sheetcore::formula::deps::Deps;
use sheetcore::formula::{
    eval_formula, recalc_all_force, recalc_dirty, ErrKind, FValue,
};
use sheetcore::model::{Cell, Sheet, Value, Workbook};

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

fn f(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

fn as_arr(v: FValue) -> (usize, usize, Vec<FValue>) {
    match v {
        FValue::Array(a) => (a.rows, a.cols, a.data.as_ref().clone()),
        other => panic!("expected Array, got {other:?}"),
    }
}

// ============================================================================
// P0-3: SUMPRODUCT uncropped shape mismatch + whole-row/whole-col blank tail
// ============================================================================

#[test]
fn p0_3_sumproduct_shape_mismatch_and_whole_axis_blank_tail() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // S1:S5 (col 18) = {1..5}, T1:T5 (col 19) = {10..50}
    for r in 0..5u32 {
        sh.set(r, 18, num((r + 1) as f64));
        sh.set(r, 19, num(((r + 1) * 10) as f64));
    }

    // Mismatched uncropped heights MUST return #VALUE! (never silently match cropped heights)
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(S:S, T1:T5)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(S1:S500000, T1:T5)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(S:S=\"\"), T1:T5)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(S:S, 1:1)"),
        FValue::Error(ErrKind::Value)
    );

    // Matching whole-column dot product remains exact
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(S:S, T:T)"),
        FValue::Number(550.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(S:S>0), --(T:T>0))"),
        FValue::Number(5.0)
    );

    // Whole-column blank tail multiplication: 1,048,576 - 5 = 1,048,571
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(S:S=\"\"))"),
        FValue::Number(1_048_571.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(S:S=\"\"), --(T:T=\"\"))"),
        FValue::Number(1_048_571.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT((S:S=\"\")*2)"),
        FValue::Number(2.0 * 1_048_571.0)
    );

    // Large finite cropped range blank tail: 300,000 - 5 = 299,995
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(S1:S300000=\"\"))"),
        FValue::Number(299_995.0)
    );

    // Whole-row blank tail: row 1 currently has 2 non-empty cells (S1, T1) -> 16,384 - 2 = 16,382
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(--(1:1=\"\"))"),
        FValue::Number(16_382.0)
    );
}

// ============================================================================
// P0-4: CountIndex cache key must not poison shorter COUNTIF("", ...) ranges
// ============================================================================

#[test]
fn p0_4_countif_blank_not_poisoned_by_larger_range_cache() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, txt("a"));
    sh.set(1, 0, txt("b"));
    // Exact live repro sequence from audit #89
    sh.set(0, 1, f("=TEXTJOIN(\",\",TRUE,A1:A256)"));
    sh.set(1, 1, f("=COUNTIF(A1:A500,\"a\")"));
    sh.set(2, 1, f("=COUNTIF(A1:A500,\"b\")"));
    sh.set(3, 1, f("=COUNTIF(A1:A256,\"\")"));
    sh.set(4, 1, f("=COUNTBLANK(A1:A256)"));
    sh.set(5, 1, f("=COUNTIF(A1:A500,\"\")"));
    sh.set(6, 1, f("=COUNTIF(A1:A100,\"\")"));

    recalc_all_force(&mut wb);

    assert_eq!(wb.sheet(0).value(0, 1), Value::Text("a,b".into()));
    assert_eq!(wb.sheet(0).value(1, 1), Value::Number(1.0));
    assert_eq!(wb.sheet(0).value(2, 1), Value::Number(1.0));
    assert_eq!(wb.sheet(0).value(3, 1), Value::Number(254.0));
    assert_eq!(wb.sheet(0).value(4, 1), Value::Number(254.0));
    assert_eq!(wb.sheet(0).value(5, 1), Value::Number(498.0));
    assert_eq!(wb.sheet(0).value(6, 1), Value::Number(98.0));
}

// ============================================================================
// P0-5: Per-axis cropping (no asymmetric 50k-row mismatch, no column drop)
// ============================================================================

#[test]
fn p0_5_per_axis_crop_preserves_width_and_avoids_asymmetric_mismatch() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Columns V..Y (21..24) populated; column Z (25) intentionally BLANK (max_c = 24)
    sh.set(0, 21, txt("部门"));
    sh.set(0, 22, txt("区域"));
    sh.set(0, 23, txt("金额"));
    sh.set(0, 24, txt("备注"));
    sh.set(1, 21, txt("销售部"));
    sh.set(1, 22, txt("华东"));
    sh.set(1, 23, num(100.0));
    sh.set(1, 24, txt("ok"));

    // 5-col x 49,999-row range vs 1-col x 49,999-row include -> must align & preserve blank col Z!
    let (r, c, vals) = as_arr(eval_formula(
        &wb,
        0,
        "=FILTER(V2:Z50000, V2:V50000=\"销售部\", \"无记录\")",
    ));
    assert_eq!((r, c), (1, 5));
    assert_eq!(
        vals,
        vec![
            FValue::text("销售部"),
            FValue::text("华东"),
            FValue::Number(100.0),
            FValue::text("ok"),
            FValue::Empty,
        ]
    );

    // Explicit 1,048,575-row 5-col range: MUST NOT drop trailing blank column Z!
    let (r, c, vals) = as_arr(eval_formula(
        &wb,
        0,
        "=FILTER(V2:Z1048576, V2:V1048576=\"销售部\")",
    ));
    assert_eq!((r, c), (1, 5));
    assert_eq!(vals[4], FValue::Empty);

    // Wide finite 26-col x 9,999-row range (A2:Z10000): must keep all 26 columns
    wb.sheet_mut(0).set(1, 0, txt("销售部"));
    wb.sheet_mut(0).set(1, 1, num(42.0));
    let (r, c, vals) = as_arr(eval_formula(
        &wb,
        0,
        "=FILTER(A2:Z10000, A2:A10000=\"销售部\", \"无记录\")",
    ));
    assert_eq!((r, c), (1, 26));
    assert_eq!(vals[0], FValue::text("销售部"));
    assert_eq!(vals[1], FValue::Number(42.0));
    assert_eq!(vals[25], FValue::Empty);

    // SORTBY & GROUPBY on V2:Z50000 vs single-column keys must also succeed without #VALUE!
    let sb = eval_formula(&wb, 0, "=SORTBY(V2:Z50000, X2:X50000, 1)");
    assert!(
        matches!(sb, FValue::Array(ref a) if a.cols == 5),
        "SORTBY(V2:Z50000, X2:X50000, 1) failed: {sb:?}"
    );
    let gb = eval_formula(&wb, 0, "=GROUPBY(V2:V50000, X2:X50000, SUM)");
    assert!(
        matches!(gb, FValue::Array(ref a) if a.cols == 2),
        "GROUPBY(V2:V50000, X2:X50000, SUM) failed: {gb:?}"
    );
}

// ============================================================================
// P0-6: Whole-column GROUPBY/PIVOTBY excludes own spill & handles cross-sheet
// ============================================================================

#[test]
fn p0_6_groupby_pivotby_whole_column_no_self_spill_pollution() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, txt("部门"));
    sh.set(0, 1, txt("金额"));
    sh.set(1, 0, txt("销售部"));
    sh.set(1, 1, num(100.0));
    // Place =GROUPBY(A:A, B:B, SUM, 3) at F1 (col 5, outside input cols A:B)
    sh.set(0, 5, f("=GROUPBY(A:A, B:B, SUM, 3)"));

    // Recalc 1: exact 3x2 spill, no #REF!/Circular, row 4 (F4:G4) MUST stay Empty
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 5), Value::Text("部门".into()));
    assert_eq!(wb.sheet(0).value(0, 6), Value::Text("金额".into()));
    assert_eq!(wb.sheet(0).value(1, 5), Value::Text("销售部".into()));
    assert_eq!(wb.sheet(0).value(1, 6), Value::Number(100.0));
    assert_eq!(wb.sheet(0).value(2, 6), Value::Number(100.0));
    assert_eq!(
        wb.sheet(0).value(3, 5),
        Value::Empty,
        "spurious 4th blank group row must not appear on Recalc 1"
    );
    assert_eq!(wb.sheet(0).value(3, 6), Value::Empty);

    // Edit B2 to 150 -> Recalc 2 (both dirty and full) MUST stay exact 3x2 (no growth!)
    let deps = Deps::build(&wb);
    wb.sheet_mut(0).set(1, 1, num(150.0));
    recalc_dirty(&mut wb, &deps, &[(0, 1, 1)]);
    assert_eq!(wb.sheet(0).value(1, 6), Value::Number(150.0));
    assert_eq!(wb.sheet(0).value(2, 6), Value::Number(150.0));
    assert_eq!(
        wb.sheet(0).value(3, 5),
        Value::Empty,
        "spurious 4th blank group row must not appear after dirty recalc"
    );

    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(1, 6), Value::Number(150.0));
    assert_eq!(wb.sheet(0).value(2, 6), Value::Number(150.0));
    assert_eq!(
        wb.sheet(0).value(3, 5),
        Value::Empty,
        "spurious 4th blank group row must not appear after Recalc 2"
    );
    assert_eq!(wb.sheet(0).value(3, 6), Value::Empty);

    // Same check for PIVOTBY(A:A, B:B, C:C, SUM, 3) at F1
    let mut wb_p = Workbook::new_blank();
    {
        let s = wb_p.sheet_mut(0);
        s.set(0, 0, txt("部门"));
        s.set(0, 1, txt("季度"));
        s.set(0, 2, txt("金额"));
        s.set(1, 0, txt("销售部"));
        s.set(1, 1, txt("Q1"));
        s.set(1, 2, num(200.0));
        s.set(0, 5, f("=PIVOTBY(A:A, B:B, C:C, SUM, 3)"));
    }
    recalc_all_force(&mut wb_p);
    assert_eq!(wb_p.sheet(0).value(2, 5), Value::Text("销售部".into()));
    assert_eq!(wb_p.sheet(0).value(2, 6), Value::Number(200.0));
    assert_eq!(wb_p.sheet(0).value(4, 5), Value::Empty);
    wb_p.sheet_mut(0).set(1, 2, num(350.0));
    recalc_all_force(&mut wb_p);
    assert_eq!(wb_p.sheet(0).value(2, 6), Value::Number(350.0));
    assert_eq!(
        wb_p.sheet(0).value(4, 5),
        Value::Empty,
        "PIVOTBY must not pollute itself with a blank row on Recalc 2"
    );

    // Cross-sheet whole-column GROUPBY aligns heights cleanly (Sh2 3 rows vs Sh3 5 rows)
    let mut wb_x = Workbook::new_blank();
    let mut s2 = Sheet::new("Sh2");
    s2.set(0, 0, txt("部门"));
    s2.set(1, 0, txt("销售部"));
    s2.set(2, 0, txt("市场部"));
    let mut s3 = Sheet::new("Sh3");
    s3.set(0, 1, txt("金额"));
    s3.set(1, 1, num(10.0));
    s3.set(2, 1, num(20.0));
    s3.set(3, 1, num(30.0));
    s3.set(4, 1, num(40.0));
    wb_x.sheets.push(s2);
    wb_x.sheets.push(s3);
    let (r, c, vals) = as_arr(eval_formula(&wb_x, 0, "=GROUPBY(Sh2!A:A, Sh3!B:B, SUM, 3)"));
    assert_eq!((r, c), (5, 2)); // header + 3 groups (市场部, 销售部, blank) + Total
    assert_eq!(vals[0], FValue::text("部门"));
    assert_eq!(vals[1], FValue::text("金额"));
    // Total row = 10+20+30+40 = 100
    assert_eq!(vals[(r - 1) * 2 + 1], FValue::Number(100.0));

    // Mixed whole-column + finite height MUST return #VALUE!
    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(A:A, B1:B5, SUM)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb_p, 0, "=PIVOTBY(A:A, B1:B5, C:C, SUM)"),
        FValue::Error(ErrKind::Value)
    );
}

// ============================================================================
// P1-4 & P1-5b: GroupedCriteria IEEE-754 precision + numeric-text criteria guard
// ============================================================================

#[test]
fn p1_4_and_p1_5b_grouped_criteria_precision_and_text_guard() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // >= 256 rows to trigger SharedCondColumn + GroupedCriteria path
    sh.set(0, 0, num(1e15));
    sh.set(0, 1, num(100.0));
    sh.set(1, 0, num(1e15 + 1.0));
    sh.set(1, 1, num(200.0));
    sh.set(2, 0, num(1.0));
    sh.set(2, 1, num(300.0));
    sh.set(3, 0, num(1.0 + f64::EPSILON));
    sh.set(3, 1, num(400.0));
    sh.set(4, 0, num(2.0));
    sh.set(4, 1, num(500.0));
    sh.set(5, 0, txt(" 2 "));
    sh.set(5, 1, num(600.0));
    sh.set(6, 0, txt("= 2"));
    sh.set(6, 1, num(700.0));
    for r in 7..270u32 {
        sh.set(r, 0, num(1000.0 + r as f64));
        sh.set(r, 1, num(1.0));
    }

    // Multiple SUMIFS in one recalc pass to warm GroupedCriteria on D1 then query D2..D8
    sh.set(0, 3, f("=SUMIFS(B1:B270, A1:A270, A1)"));
    sh.set(1, 3, f("=SUMIFS(B1:B270, A1:A270, A2)"));
    sh.set(2, 3, f("=SUMIFS(B1:B270, A1:A270, A3)"));
    sh.set(3, 3, f("=SUMIFS(B1:B270, A1:A270, A4)"));
    // P1-5b: whitespace-padded / operator-prefixed numeric text criteria must not
    // misroute into GroupedCriteria text bucket and disagree between 1st & 2nd query
    sh.set(4, 3, f("=SUMIFS(B1:B270, A1:A270, \" 2 \")"));
    sh.set(5, 3, f("=SUMIFS(B1:B270, A1:A270, \" 2 \")"));
    sh.set(6, 3, f("=SUMIFS(B1:B270, A1:A270, \"= 2\")"));
    sh.set(7, 3, f("=SUMIFS(B1:B270, A1:A270, \"= 2\")"));

    recalc_all_force(&mut wb);

    assert_eq!(wb.sheet(0).value(0, 3), Value::Number(100.0));
    assert_eq!(
        wb.sheet(0).value(1, 3),
        Value::Number(200.0),
        "1e15+1 must not collide with 1e15 in GroupedCriteria"
    );
    assert_eq!(wb.sheet(0).value(2, 3), Value::Number(300.0));
    assert_eq!(
        wb.sheet(0).value(3, 3),
        Value::Number(400.0),
        "1+EPSILON must not collide with 1 in GroupedCriteria"
    );
    assert_eq!(wb.sheet(0).value(4, 3), wb.sheet(0).value(5, 3));
    assert_eq!(wb.sheet(0).value(6, 3), wb.sheet(0).value(7, 3));
    // Warm GroupedCriteria pass must agree 100% with cold single-shot evaluation
    // (previously GroupedCriteria re-parsed " 2 " via Crit::parse and returned 500 instead of 600!)
    assert_eq!(
        wb.sheet(0).value(4, 3),
        match eval_formula(&wb, 0, "=SUMIFS(B1:B270, A1:A270, \" 2 \")") {
            FValue::Number(n) => Value::Number(n),
            other => panic!("expected Number, got {other:?}"),
        }
    );
    assert_eq!(
        wb.sheet(0).value(6, 3),
        match eval_formula(&wb, 0, "=SUMIFS(B1:B270, A1:A270, \"= 2\")") {
            FValue::Number(n) => Value::Number(n),
            other => panic!("expected Number, got {other:?}"),
        }
    );
}

// ============================================================================
// P1-6: Cross-sheet whole-column IF alignment via crop_floor
// ============================================================================

#[test]
fn p1_6_cross_sheet_whole_column_if_alignment() {
    let mut wb = Workbook::new_blank();
    let mut s2 = Sheet::new("Sh2");
    s2.set(0, 0, txt("差旅报销"));
    s2.set(1, 0, txt("办公用品"));
    s2.set(2, 0, txt("差旅费"));
    s2.set(3, 0, txt("差旅补助"));
    s2.set(4, 0, txt("餐饮"));

    let mut s3 = Sheet::new("Sh3");
    for r in 0..10u32 {
        s3.set(r, 1, num(((r + 1) * 10) as f64));
    }
    wb.sheets.push(s2);
    wb.sheets.push(s3);

    assert_eq!(
        eval_formula(&wb, 0, "=SUM(IF(Sh2!A:A=\"差旅费\", Sh3!B:B, 0))"),
        FValue::Number(30.0)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            "=SUM(IF(ISNUMBER(SEARCH(\"差旅\", Sh2!A:A)), Sh3!B:B, 0))"
        ),
        FValue::Number(80.0)
    );

    // Reverse height: Sh2 taller (12 rows) than Sh3 (10 rows)
    wb.sheets[1].set(11, 0, txt("差旅尾行"));
    assert_eq!(
        eval_formula(
            &wb,
            0,
            "=SUM(IF(ISNUMBER(SEARCH(\"差旅\", Sh2!A:A)), Sh3!B:B, 0))"
        ),
        FValue::Number(80.0)
    );
}

// ============================================================================
// P1-7: FILTER / GROUPBY / PIVOTBY propagate scalar errors before dim checks
// ============================================================================

#[test]
fn p1_7_filter_groupby_pivotby_propagate_scalar_errors() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..3u32 {
        sh.set(r, 0, txt("A"));
        sh.set(r, 1, txt("Q1"));
        sh.set(r, 2, num((r + 1) as f64));
    }

    assert_eq!(
        eval_formula(&wb, 0, "=FILTER(A1:B3, 1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=FILTER(A1:B3, NoSheet!A1:A3)"),
        FValue::Error(ErrKind::Ref)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=FILTER(1/0, C1:C3>0)"),
        FValue::Error(ErrKind::Div0)
    );

    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(NoSheet!A1:A3, C1:C3, SUM)"),
        FValue::Error(ErrKind::Ref)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(A1:A3, 1/0, SUM)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(A1:A3, C1:C3, SUM, 0, 0, , 1/0)"),
        FValue::Error(ErrKind::Div0)
    );

    assert_eq!(
        eval_formula(&wb, 0, "=PIVOTBY(NoSheet!A1:A3, B1:B3, C1:C3, SUM)"),
        FValue::Error(ErrKind::Ref)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=PIVOTBY(A1:A3, 1/0, C1:C3, SUM)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=PIVOTBY(A1:A3, B1:B3, 1/0, SUM)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            "=PIVOTBY(A1:A3, B1:B3, C1:C3, SUM, 0, 0, , 0, , 1/0)"
        ),
        FValue::Error(ErrKind::Div0)
    );
}

// ============================================================================
// P1-8: GROUPBY / PIVOTBY descending sort keeps blank groups LAST
// ============================================================================

#[test]
fn p1_8_groupby_pivotby_descending_sort_blanks_last() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, txt("Alpha"));
    sh.set(0, 1, num(100.0));
    // row 1 col 0 intentionally blank
    sh.set(1, 1, num(50.0));
    sh.set(2, 0, txt("Gamma"));
    sh.set(2, 1, num(200.0));
    sh.set(3, 0, txt("Beta"));
    sh.set(3, 1, num(300.0));

    // Descending by row field (-1): Gamma, Beta, Alpha, then Blank LAST
    let (r, c, desc) = as_arr(eval_formula(&wb, 0, "=GROUPBY(A1:A4, B1:B4, SUM, 0, 0, -1)"));
    assert_eq!((r, c), (4, 2));
    assert_eq!(desc[0], FValue::text("Gamma"));
    assert_eq!(desc[2], FValue::text("Beta"));
    assert_eq!(desc[4], FValue::text("Alpha"));
    assert_eq!(desc[6], FValue::Empty, "blank group must sort LAST in descending order");
    assert_eq!(desc[7], FValue::Number(50.0));

    // Ascending by row field (1): Alpha, Beta, Gamma, then Blank LAST
    let (r, c, asc) = as_arr(eval_formula(&wb, 0, "=GROUPBY(A1:A4, B1:B4, SUM, 0, 0, 1)"));
    assert_eq!((r, c), (4, 2));
    assert_eq!(asc[0], FValue::text("Alpha"));
    assert_eq!(asc[6], FValue::Empty, "blank group must sort LAST in ascending order");
    assert_eq!(asc[7], FValue::Number(50.0));

    // PIVOTBY descending row_sort_order (-1) keeps blank row group LAST
    wb.sheet_mut(0).set(0, 2, txt("Q1"));
    wb.sheet_mut(0).set(1, 2, txt("Q1"));
    wb.sheet_mut(0).set(2, 2, txt("Q2"));
    wb.sheet_mut(0).set(3, 2, txt("Q1"));
    let (r, _c, pdesc) = as_arr(eval_formula(
        &wb,
        0,
        "=PIVOTBY(A1:A4, C1:C4, B1:B4, SUM, 0, 0, -1, 0, -1)",
    ));
    // Row 0 is col header; rows 1..=4 are Gamma, Beta, Alpha, Blank
    assert_eq!(r, 5);
    assert_eq!(pdesc[4 * 3], FValue::Empty, "PIVOTBY blank row group must sort LAST");
}

// ============================================================================
// P1-9: GROUPBY / PIVOTBY multi-cell LAMBDA -> #CALC! & explicit -1 -> #VALUE!
// ============================================================================

#[test]
fn p1_9_groupby_pivotby_multicell_lambda_and_explicit_neg1_headers() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, txt("部门"));
    sh.set(0, 1, txt("季度"));
    sh.set(0, 2, txt("金额"));
    sh.set(1, 0, txt("销售部"));
    sh.set(1, 1, txt("Q1"));
    sh.set(1, 2, num(10.0));
    sh.set(2, 0, txt("销售部"));
    sh.set(2, 1, txt("Q1"));
    sh.set(2, 2, num(20.0));

    // Multi-cell array returned by LAMBDA reducer -> #CALC!
    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(A2:A3, C2:C3, LAMBDA(x, x*2), 0, 0)"),
        FValue::Error(ErrKind::Calc)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            "=PIVOTBY(A2:A3, B2:B3, C2:C3, LAMBDA(x, x*2), 0, 0, , 0)"
        ),
        FValue::Error(ErrKind::Calc)
    );

    // 1x1 array returned by LAMBDA reducer unboxes cleanly
    let (r, c, ok) = as_arr(eval_formula(
        &wb,
        0,
        "=GROUPBY(A2:A3, C2:C3, LAMBDA(x, TAKE(x, 1)*2), 0, 0)",
    ));
    assert_eq!((r, c), (1, 2));
    assert_eq!(ok[1], FValue::Number(20.0));

    // Explicit field_headers = -1 MUST be rejected with #VALUE!
    assert_eq!(
        eval_formula(&wb, 0, "=GROUPBY(A1:A3, C1:C3, SUM, -1)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=PIVOTBY(A1:A3, B1:B3, C1:C3, SUM, -1)"),
        FValue::Error(ErrKind::Value)
    );

    // Omitted field_headers (both absent and empty comma) still auto-detects header
    let (r, c, auto1) = as_arr(eval_formula(&wb, 0, "=GROUPBY(A1:A3, C1:C3, SUM)"));
    assert_eq!((r, c), (2, 2)); // 销售部=30, Total=30 (header detected & hidden)
    assert_eq!(auto1[0], FValue::text("销售部"));
    assert_eq!(auto1[1], FValue::Number(30.0));

    let (r, c, auto2) = as_arr(eval_formula(&wb, 0, "=GROUPBY(A1:A3, C1:C3, SUM, , 0)"));
    assert_eq!((r, c), (1, 2));
    assert_eq!(auto2[1], FValue::Number(30.0));
}

// ============================================================================
// P2-4: Array IF omitted branch materializes 0 while scalar IF keeps Empty
// ============================================================================

#[test]
fn p2_4_array_if_omitted_branch_coerces_to_zero() {
    let wb = Workbook::new_blank();

    let (r, c, vals) = as_arr(eval_formula(&wb, 0, "=IF({TRUE,FALSE},,5)&\"x\""));
    assert_eq!((r, c), (1, 2));
    assert_eq!(vals, vec![FValue::text("0x"), FValue::text("5x")]);

    let (r, c, vals) = as_arr(eval_formula(&wb, 0, "=IF({TRUE,FALSE},5,)&\"x\""));
    assert_eq!((r, c), (1, 2));
    assert_eq!(vals, vec![FValue::text("5x"), FValue::text("0x")]);

    // Scalar IF omitted branch MUST remain Empty (coercing to "" in & concatenation!)
    assert_eq!(
        eval_formula(&wb, 0, "=IF(TRUE,,5)&\"x\""),
        FValue::text("x")
    );
    assert_eq!(
        eval_formula(&wb, 0, "=IF(FALSE,5,)&\"x\""),
        FValue::text("x")
    );
}

// ============================================================================
// P2-6a: SUMPRODUCT scalar error precedence before shape mismatch
// ============================================================================

#[test]
fn p2_6a_sumproduct_scalar_error_precedence() {
    let mut wb = Workbook::new_blank();
    for r in 0..5u32 {
        wb.sheet_mut(0).set(r, 0, num((r + 1) as f64));
    }

    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(1/0, A1:A5)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(#N/A, A1:A5)"),
        FValue::Error(ErrKind::Na)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(A1:A5, 1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    // Non-error scalar vs range still returns #VALUE!
    assert_eq!(
        eval_formula(&wb, 0, "=SUMPRODUCT(5, A1:A5)"),
        FValue::Error(ErrKind::Value)
    );
}

// ============================================================================
// P2-7a & P2-7c-mod: VLOOKUP(INDIRECT("1:2")) uncropped width + IF arity
// ============================================================================

#[test]
fn p2_7_vlookup_indirect_whole_row_and_if_arity() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Narrow sheet: only col A populated (max_c = 0)
    sh.set(0, 0, txt("a"));
    sh.set(1, 0, num(10.0));

    // VLOOKUP into INDIRECT("1:2") with col_index 10 MUST NOT return #REF!
    let res = eval_formula(&wb, 0, "=VLOOKUP(\"a\", INDIRECT(\"1:2\"), 10, 0)");
    assert_ne!(
        res,
        FValue::Error(ErrKind::Ref),
        "VLOOKUP(INDIRECT(\"1:2\"), 10) must use uncropped 16384 width"
    );
    assert!(matches!(res, FValue::Empty | FValue::Number(0.0)));

    // Column 16384 is valid; column 16385 exceeds grid width -> #REF!
    let res_last = eval_formula(&wb, 0, "=VLOOKUP(\"a\", INDIRECT(\"1:2\"), 16384, 0)");
    assert!(matches!(res_last, FValue::Empty | FValue::Number(0.0)));
    assert_eq!(
        eval_formula(&wb, 0, "=VLOOKUP(\"a\", INDIRECT(\"1:2\"), 16385, 0)"),
        FValue::Error(ErrKind::Ref)
    );

    // IF arity strictly 2..=3
    assert_eq!(
        eval_formula(&wb, 0, "=IF(TRUE, 1, 2, 3)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=IF(TRUE)"),
        FValue::Error(ErrKind::Value)
    );
}
