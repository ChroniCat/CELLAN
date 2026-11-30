//! Regression tests for Phase 2 Bucket 4 + Bucket 5 fixes (`codex/docx-batch-deps`):
//! - P1-1: Parallel worker `with_date_system` TLS in `scalar_batch` & `dependency_batch` (D1904, >=4,500 rows)
//! - P1-2: Formula-cell `FValue::Empty -> Value::Number(0.0)` materialization in `scalar_batch` & `dependency_batch` (4,500 rows)
//! - P1-3: Exact IEEE-754 f64 bits in `lookup_cache::canonical_number_bits` (`VLOOKUP`/`MATCH`/`XLOOKUP`)
//! - P2-7b: `lookup_cache::invalid_formula_cache` recognizes `Value::Error(ErrKind::Calc)`
//! - P1-10: `deps.rs` recognizes eta-reduced built-in reducers (`GROUPBY`/`PIVOTBY`/`BYROW`/`BYCOL`) without `volatile_ref`
//! - P1-11: `eval_steps.rs` (`FormulaEvaluator`) evaluates `GROUPBY`/`PIVOTBY`/`HSTACK`/`VSTACK`/`BYROW`/`BYCOL` eta-reducers cleanly

use sheetcore::formula::{self, eval_steps::FormulaEvaluator, ErrKind, FValue};
use sheetcore::{Cell, DateSystem, Value, Workbook};

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn form(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

#[test]
fn p1_1_parallel_batch_d1904_date_system_tls_on_4500_rows() {
    // 1. Independent scalar_batch path: 4,500 formulas `=--$A$1` on DateSystem::D1904
    //    ("2024-01-15" = 43844 in 1904 date system, NOT 45306 in 1900!)
    let mut wb = Workbook::new_blank();
    wb.date_system = DateSystem::D1904;
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("2024-01-15"));
    for r in 0..4_500u32 {
        sh.set(r, 1, form("=--$A$1"));
    }
    formula::recalc_all(&mut wb);
    for r in 0..4_500u32 {
        assert_eq!(
            wb.sheet(0).value(r, 1),
            Value::Number(43_844.0),
            "scalar_batch D1904 row {r} mismatched"
        );
    }

    // 2. dependency_batch parallel DAG path: 4,500 rows with multi-stage dependency
    //    B_r = --$A$1 (43844), C_r = B_r + (--$A$2) (43844 + 43845 = 87689)
    let mut wb2 = Workbook::new_blank();
    wb2.date_system = DateSystem::D1904;
    let sh2 = wb2.sheet_mut(0);
    sh2.set(0, 0, text("2024-01-15"));
    sh2.set(1, 0, text("2024-01-16"));
    for r in 0..4_500u32 {
        sh2.set(r, 1, form("=--$A$1"));
        sh2.set(r, 2, form(&format!("=B{}+(--$A$2)", r + 1)));
    }
    formula::recalc_all(&mut wb2);
    for r in 0..4_500u32 {
        assert_eq!(
            wb2.sheet(0).value(r, 1),
            Value::Number(43_844.0),
            "dep_batch D1904 B row {r}"
        );
        assert_eq!(
            wb2.sheet(0).value(r, 2),
            Value::Number(87_689.0),
            "dep_batch D1904 C row {r}"
        );
    }

    // 3. Tight forward chain path (`try_eval_tight_forward_chain`): 500-row chain on D1904
    let mut wb3 = Workbook::new_blank();
    wb3.date_system = DateSystem::D1904;
    let sh3 = wb3.sheet_mut(0);
    sh3.set(0, 0, text("2024-01-15"));
    sh3.set(0, 1, form("=--$A$1"));
    for r in 1..500u32 {
        sh3.set(r, 1, form(&format!("=B{}+(--$A$1)*0+1", r)));
    }
    formula::recalc_all(&mut wb3);
    assert_eq!(wb3.sheet(0).value(0, 1), Value::Number(43_844.0));
    assert_eq!(wb3.sheet(0).value(499, 1), Value::Number(44_343.0));
}

#[test]
fn p1_2_parallel_batch_materializes_empty_formula_results_as_zero_on_4500_rows() {
    // 4,500 rows: A_r is blank;
    // B_r = =IF(TRUE, A_r, 1)  -> must publish 0.0 (not Empty!)
    // C_r = =ISBLANK(B_r)      -> FALSE (all 4,500 rows!)
    // D_r = =B_r&"x"           -> "0x"  (all 4,500 rows!)
    // E_r = =ISBLANK(IF(TRUE, A_r, 1)) -> TRUE (in-expression Empty preserved!)
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..4_500u32 {
        let row1 = r + 1;
        sh.set(r, 1, form(&format!("=IF(TRUE,A{row1},1)")));
        sh.set(r, 2, form(&format!("=ISBLANK(B{row1})")));
        sh.set(r, 3, form(&format!("=B{row1}&\"x\"")));
        sh.set(r, 4, form(&format!("=ISBLANK(IF(TRUE,A{row1},1))")));
    }
    formula::recalc_all(&mut wb);
    let sh = wb.sheet(0);
    for r in 0..4_500u32 {
        assert_eq!(sh.value(r, 1), Value::Number(0.0), "B row {r}");
        assert_eq!(sh.value(r, 2), Value::Bool(false), "ISBLANK(B) row {r}");
        assert_eq!(sh.value(r, 3), Value::Text("0x".into()), "B&\"x\" row {r}");
        assert_eq!(sh.value(r, 4), Value::Bool(true), "in-expr ISBLANK row {r}");
    }

    // Also test tight forward chain (500 rows): B1 = =A1 (blank -> 0), B_r = =IF(B_{r-1}=0, A_r, 9),
    // and C_r = =B_r&"x" must be "0x".
    let mut wb2 = Workbook::new_blank();
    let sh2 = wb2.sheet_mut(0);
    sh2.set(0, 1, form("=A1"));
    for r in 1..400u32 {
        sh2.set(r, 1, form(&format!("=IF(B{}=0,A{},9)", r, r + 1)));
    }
    sh2.set(399, 2, form("=B400&\"x\""));
    sh2.set(399, 3, form("=ISBLANK(B400)"));
    formula::recalc_all(&mut wb2);
    assert_eq!(wb2.sheet(0).value(399, 1), Value::Number(0.0));
    assert_eq!(wb2.sheet(0).value(399, 2), Value::Text("0x".into()));
    assert_eq!(wb2.sheet(0).value(399, 3), Value::Bool(false));
}

#[test]
fn p1_3_exact_ieee754_lookup_cache_matches_excel16() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Table A1:B4 with exact IEEE-754 f64 boundary numbers
    sh.set(0, 0, num(1e15));
    sh.set(0, 1, text("1e15"));
    sh.set(1, 0, num(1.0));
    sh.set(1, 1, text("one"));
    sh.set(2, 0, num(0.3));
    sh.set(2, 1, text("point3"));
    sh.set(3, 0, num(-0.0));
    sh.set(3, 1, text("zero"));

    // Keys that differ at >15 sig digits / IEEE ULP must NOT falsely match!
    sh.set(0, 3, num(1e15 + 1.0));
    sh.set(1, 3, num(1.0 + 2.0 * f64::EPSILON));
    sh.set(2, 3, num(0.1 + 0.2)); // 0.30000000000000004 != 0.3
    sh.set(3, 3, num(0.0));       // +0.0 MUST match -0.0

    sh.set(0, 4, form("=VLOOKUP(D1,A1:B4,2,FALSE)"));
    sh.set(1, 4, form("=VLOOKUP(D2,A1:B4,2,FALSE)"));
    sh.set(2, 4, form("=VLOOKUP(D3,A1:B4,2,FALSE)"));
    sh.set(3, 4, form("=VLOOKUP(D4,A1:B4,2,FALSE)"));

    sh.set(0, 5, form("=MATCH(D1,A1:A4,0)"));
    sh.set(1, 5, form("=MATCH(D2,A1:A4,0)"));
    sh.set(2, 5, form("=MATCH(D3,A1:A4,0)"));
    sh.set(3, 5, form("=MATCH(D4,A1:A4,0)"));

    sh.set(0, 6, form("=XLOOKUP(D1,A1:A4,B1:B4,\"nf\")"));
    sh.set(1, 6, form("=XLOOKUP(D2,A1:A4,B1:B4,\"nf\")"));
    sh.set(2, 6, form("=XLOOKUP(D3,A1:A4,B1:B4,\"nf\")"));
    sh.set(3, 6, form("=XLOOKUP(D4,A1:A4,B1:B4,\"nf\")"));

    // Exact matches still succeed
    sh.set(4, 4, form("=VLOOKUP(1E15,A1:B4,2,FALSE)"));
    sh.set(4, 5, form("=MATCH(0.3,A1:A4,0)"));
    sh.set(4, 6, form("=XLOOKUP(1,A1:A4,B1:B4,\"nf\")"));

    formula::recalc_all(&mut wb);
    let sh = wb.sheet(0);
    for r in 0..3u32 {
        assert_eq!(sh.value(r, 4), Value::Error(ErrKind::Na), "VLOOKUP row {r}");
        assert_eq!(sh.value(r, 5), Value::Error(ErrKind::Na), "MATCH row {r}");
        assert_eq!(sh.value(r, 6), Value::Text("nf".into()), "XLOOKUP row {r}");
    }
    assert_eq!(sh.value(3, 4), Value::Text("zero".into()));
    assert_eq!(sh.value(3, 5), Value::Number(4.0));
    assert_eq!(sh.value(3, 6), Value::Text("zero".into()));

    assert_eq!(sh.value(4, 4), Value::Text("1e15".into()));
    assert_eq!(sh.value(4, 5), Value::Number(3.0));
    assert_eq!(sh.value(4, 6), Value::Text("one".into()));
}

#[test]
fn p2_7b_lookup_cache_invalidates_calc_error_formula_cell() {
    // A formula cell whose cached value is Value::Error(ErrKind::Calc) (e.g. uncalled LAMBDA / empty FILTER)
    // must be treated as invalid_formula_cache by lookup_cache so lookup does not reuse a stale cache.
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(10.0));
    sh.set(
        1,
        0,
        Cell {
            value: Value::Error(ErrKind::Calc),
            formula: Some("=20".into()),
        },
    );
    sh.set(0, 1, text("ten"));
    sh.set(1, 1, text("twenty"));
    // Evaluate directly without prior recalc_all (simulating stale #CALC! cache in lookup column):
    // lookup_cache must decline the cached Error(Calc) formula cell and evaluate `=20` -> "twenty"!
    let v = formula::eval_formula(&wb, 0, "=VLOOKUP(20,A1:B2,2,FALSE)");
    assert_eq!(v, FValue::text("twenty"));
}

#[test]
fn p1_10_deps_eta_reduced_builtins_are_not_volatile_refs() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("部门"));
    sh.set(0, 1, text("月份"));
    sh.set(0, 2, text("金额"));
    sh.set(1, 0, text("销售部"));
    sh.set(1, 1, text("1月"));
    sh.set(1, 2, num(100.0));
    sh.set(2, 0, text("市场部"));
    sh.set(2, 1, text("2月"));
    sh.set(2, 2, num(200.0));

    // GROUPBY, PIVOTBY, HSTACK/VSTACK reducers, _xleta. prefix, BYROW/BYCOL eta-reduced builtins
    sh.set(0, 5, form("=GROUPBY(A1:A3,C1:C3,SUM,3,1)"));
    sh.set(6, 5, form("=GROUPBY(A1:A3,C1:C3,HSTACK(SUM,AVERAGE,COUNT,MODE.SNGL),3,0)"));
    sh.set(12, 5, form("=PIVOTBY(A1:A3,B1:B3,C1:C3,PERCENTOF,3,1,,1)"));
    sh.set(18, 5, form("=GROUPBY(A1:A3,C1:C3,_xleta._xlfn.PERCENTOF,3,0)"));
    sh.set(24, 5, form("=BYROW(C2:C3,SUM)"));
    sh.set(28, 5, form("=BYCOL(C2:C3,AVERAGE)"));
    sh.set(50, 25, num(1.0)); // unrelated cell Z51

    formula::recalc_all(&mut wb);
    let deps = formula::deps::Deps::build(&wb);

    // Editing unrelated Z51 must NOT trigger any GROUPBY/PIVOTBY/BYROW/BYCOL recalculation!
    // (Previously Node::Name("SUM") set volatile_ref=true, causing spurious recalc of all 6 cells!)
    wb.sheet_mut(0).set(50, 25, num(2.0));
    let dirty_count = formula::recalc_dirty(&mut wb, &deps, &[(0, 50, 25)]);
    assert_eq!(dirty_count, 0, "unrelated edit Z51 should recalculate 0 cells");

    // Editing C2 (source amount) MUST trigger recalculation and update GROUPBY output!
    wb.sheet_mut(0).set(1, 2, num(500.0));
    let dirty_count = formula::recalc_dirty(&mut wb, &deps, &[(0, 1, 2)]);
    assert!(dirty_count >= 6, "source edit C2 must recalculate all 6 formulas");
    assert_eq!(wb.sheet(0).value(2, 6), Value::Number(500.0));
    assert_eq!(wb.sheet(0).value(3, 6), Value::Number(700.0));
}

#[test]
fn p1_11_eval_steps_handles_groupby_pivotby_byrow_eta_reducers() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("销售部"));
    sh.set(0, 1, text("1月"));
    sh.set(0, 2, num(100.0));
    sh.set(1, 0, text("销售部"));
    sh.set(1, 1, text("2月"));
    sh.set(1, 2, num(200.0));
    sh.set(2, 0, text("市场部"));
    sh.set(2, 1, text("1月"));
    sh.set(2, 2, num(50.0));

    let run_to_end = |formula: &str| -> String {
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 5, formula);
        for _ in 0..32 {
            let st = ev.current(&wb);
            // Must never turn eta-reducer SUM / COUNT / PERCENTOF into #NAME?
            assert!(
                !st.expr.contains("#NAME?"),
                "formula {formula} produced #NAME? at step: {}",
                st.expr
            );
            if st.done {
                return st.expr;
            }
            assert!(ev.step(&wb), "step failed on {formula}: {}", st.expr);
        }
        panic!("did not finish stepping {formula}");
    };

    let res1 = run_to_end("=GROUPBY(A1:A3,C1:C3,SUM,0,0)");
    assert!(!res1.contains("#VALUE!") && !res1.contains("#NAME?"), "GROUPBY SUM: {res1}");
    assert!(res1.contains("300") && res1.contains("50"), "GROUPBY SUM: {res1}");

    let res2 = run_to_end("=GROUPBY(A1:A3,C1:C3,HSTACK(SUM,COUNT),0,0)");
    assert!(!res2.contains("#VALUE!") && !res2.contains("#NAME?"), "GROUPBY HSTACK: {res2}");
    assert!(res2.contains("300") && res2.contains("2"), "GROUPBY HSTACK: {res2}");

    let res3 = run_to_end("=GROUPBY(A1:A3,C1:C3,VSTACK(SUM,COUNT),0,0)");
    assert!(!res3.contains("#VALUE!") && !res3.contains("#NAME?"), "GROUPBY VSTACK: {res3}");
    assert!(res3.contains("300") && res3.contains("\"SUM\""), "GROUPBY VSTACK: {res3}");

    let res4 = run_to_end("=PIVOTBY(A1:A3,B1:B3,C1:C3,SUM,0,0,,0)");
    assert!(!res4.contains("#VALUE!") && !res4.contains("#NAME?"), "PIVOTBY SUM: {res4}");
    assert!(res4.contains("100") && res4.contains("200") && res4.contains("50"), "PIVOTBY SUM: {res4}");

    let res5 = run_to_end("=BYROW(C1:C3,SUM)");
    assert!(!res5.contains("#VALUE!") && !res5.contains("#NAME?"), "BYROW SUM: {res5}");
    assert!(res5.contains("100") && res5.contains("200") && res5.contains("50"), "BYROW SUM: {res5}");

    let res6 = run_to_end("=BYCOL(C1:C3,SUM)");
    assert_eq!(res6, "350");
}
