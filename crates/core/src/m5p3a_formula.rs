#![cfg(test)]

use crate::a11y::{self, IssueKind};
use crate::clipboard_xmlss::{a1_to_r1c1, r1c1_to_a1};
use crate::formula::eval_steps::FormulaEvaluator;
use crate::formula::functions::literal_date;
use crate::formula::{ErrKind, FValue, eval_formula, eval_formula_at, recalc_all_force};
use crate::model::{Cell, DateSystem, Value, Workbook};
use crate::sort_filter::Filter;
use crate::table::Table;

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

fn formula_cell(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn eval_number(wb: &Workbook, formula: &str) -> f64 {
    match eval_formula(wb, 0, formula).scalar() {
        FValue::Number(v) => v,
        other => panic!("{formula} expected number, got {other:?}"),
    }
}

fn eval_text(wb: &Workbook, formula: &str) -> String {
    match eval_formula(wb, 0, formula).scalar() {
        FValue::Text(ct) => ct.as_ref().to_owned(),
        other => panic!("{formula} expected text, got {other:?}"),
    }
}

fn trace_eval_steps(wb: &Workbook, formula: &str) -> (Vec<(String, String)>, String) {
    let mut ev = FormulaEvaluator::new(wb, 0, 0, 2, formula);
    let mut trace = Vec::new();
    for _ in 0..32 {
        let step = ev.current(wb);
        if step.done {
            return (trace, step.expr);
        }
        let hl = step
            .highlight
            .map(|(s, e)| step.expr[s..e].to_owned())
            .unwrap_or_default();
        trace.push((step.expr.clone(), hl));
        assert!(ev.step(wb), "evaluator stalled on {formula}: {step:?}");
    }
    panic!("evaluator did not finish within 32 steps for {formula}: {trace:?}");
}

// #52: INDIRECT invalid oversized col name bounds check
#[test]
fn m5p3a_52_indirect_oversized_col_bounds() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, num_cell(10.0)); // A1
    wb.sheet_mut(0).set(0, 1, num_cell(20.0)); // B1
    wb.sheet_mut(0).set(0, 16_383, num_cell(30.0)); // XFD1

    for bad in [
        r#"=INDIRECT("AAAAAAAAAAAAAAAAAAAA:B")"#,
        r#"=INDIRECT("A:AAAAAAAAAAAAAAAAAAAA")"#,
        r#"=INDIRECT("ZZZZZZZZZZZZZZZZZZZZ:B")"#,
        r#"=INDIRECT("$AAAAAAAAAAAAAAAAAAAA:$B")"#,
        r#"=COLUMNS(INDIRECT("AAAAAAAAAAAAAAAAAAAA:B"))"#,
        r#"=INDIRECT("AAAA:B")"#,
        r#"=INDIRECT("XFE:XFE")"#,
        r#"=INDIRECT("A:XFE")"#,
        r#"=INDIRECT("99999999999999999999:1")"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, bad),
            FValue::Error(ErrKind::Ref),
            "{bad} must return #REF! without overflowing"
        );
    }

    assert_eq!(
        eval_formula(&wb, 0, r#"=COLUMNS(INDIRECT("A:XFD"))"#),
        FValue::Number(16_384.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, r#"=COLUMNS(INDIRECT("$A:$XFD"))"#),
        FValue::Number(16_384.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, r#"=COLUMNS(INDIRECT("$B:$D"))"#),
        FValue::Number(3.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, r#"=SUM(INDIRECT("A:B"))"#),
        FValue::Number(30.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, r#"=SUM(INDIRECT("XFD:XFD"))"#),
        FValue::Number(30.0)
    );
}

// #158: step eval must not highlight or evaluate untaken branches
#[test]
fn m5p3a_158_eval_steps_short_circuit_branches() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, num_cell(7.0)); // A1 = 7

    // IF with text-bool "TRUE" must take branch 1 (A1) and never highlight 1/0
    let (trace, fin) = trace_eval_steps(&wb, r#"=IF("TRUE",A1,1/0)"#);
    assert_eq!(fin, "7");
    assert!(
        trace.iter().any(|(_, hl)| hl == "A1"),
        "taken branch A1 should be highlighted: {trace:?}"
    );
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "untaken 1/0 branch must never be highlighted or evaluated: {trace:?}"
    );

    // IF with text-bool "FALSE" must take branch 2 (A1) and never highlight 1/0
    let (trace, fin) = trace_eval_steps(&wb, r#"=IF("FALSE",1/0,A1)"#);
    assert_eq!(fin, "7");
    assert!(
        trace.iter().any(|(_, hl)| hl == "A1"),
        "taken branch A1 should be highlighted: {trace:?}"
    );
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "untaken 1/0 branch must never be highlighted or evaluated: {trace:?}"
    );

    // IF with error condition NA() must not descend into either branch
    let (trace, fin) = trace_eval_steps(&wb, "=IF(NA(),2+3,4/0)");
    assert_eq!(fin, "#N/A");
    assert!(
        trace.iter().all(|(expr, hl)| {
            hl != "(2+3)"
                && hl != "2+3"
                && hl != "(4/0)"
                && hl != "4/0"
                && !expr.contains("#DIV/0!")
                && !expr.contains(",5,")
        }),
        "IF(NA(), ...) must never enter either branch: {trace:?}"
    );

    // IF with non-boolean text condition must evaluate as #VALUE! without entering branches
    let (trace, fin) = trace_eval_steps(&wb, r#"=IF("bad",1/0,2/0)"#);
    assert_eq!(fin, "#VALUE!");
    assert!(
        trace.iter().all(|(expr, hl)| {
            hl != "(1/0)"
                && hl != "1/0"
                && hl != "(2/0)"
                && hl != "2/0"
                && !expr.contains("#DIV/0!")
        }),
        "IF(\"bad\", ...) must never enter either branch: {trace:?}"
    );

    // IFERROR with non-error first arg must not evaluate fallback 1/0
    let (trace, fin) = trace_eval_steps(&wb, "=IFERROR(A1,1/0)");
    assert_eq!(fin, "7");
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "IFERROR non-error path must skip fallback: {trace:?}"
    );

    // IFERROR with error first arg SHOULD evaluate fallback 2+3
    let (trace, fin) = trace_eval_steps(&wb, "=IFERROR(1/0,2+3)");
    assert_eq!(fin, "5");
    assert!(
        trace.iter().any(|(_, hl)| hl == "(2+3)" || hl == "2+3"),
        "IFERROR error path should highlight fallback: {trace:?}"
    );

    // IFNA with non-error first arg must skip fallback
    let (trace, fin) = trace_eval_steps(&wb, "=IFNA(A1,1/0)");
    assert_eq!(fin, "7");
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "IFNA non-error path must skip fallback: {trace:?}"
    );

    // IFNA with non-#N/A error (#DIV/0!) must also skip fallback 2+3
    let (trace, fin) = trace_eval_steps(&wb, "=IFNA(1/0,2+3)");
    assert_eq!(fin, "#DIV/0!");
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(2+3)" && hl != "2+3" && !expr.contains(",5)")),
        "IFNA(#DIV/0!, ...) must not evaluate fallback: {trace:?}"
    );

    // IFNA with #N/A SHOULD evaluate fallback 2+3
    let (trace, fin) = trace_eval_steps(&wb, "=IFNA(NA(),2+3)");
    assert_eq!(fin, "5");
    assert!(
        trace.iter().any(|(_, hl)| hl == "(2+3)" || hl == "2+3"),
        "IFNA(NA(), ...) should highlight fallback: {trace:?}"
    );

    // CHOOSE must only descend into the selected choice
    let (trace, fin) = trace_eval_steps(&wb, "=CHOOSE(1,A1,1/0)");
    assert_eq!(fin, "7");
    assert!(
        trace.iter().any(|(_, hl)| hl == "A1"),
        "CHOOSE(1, ...) should highlight A1: {trace:?}"
    );
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "CHOOSE(1, ...) must skip choice 2: {trace:?}"
    );

    let (trace, fin) = trace_eval_steps(&wb, "=CHOOSE(2,1/0,A1)");
    assert_eq!(fin, "7");
    assert!(
        trace
            .iter()
            .all(|(expr, hl)| hl != "(1/0)" && hl != "1/0" && !expr.contains("#DIV/0!")),
        "CHOOSE(2, ...) must skip choice 1: {trace:?}"
    );

    // CHOOSE with out-of-range or error index must not descend into any choice
    for (fx, want) in [
        ("=CHOOSE(0,1/0,2+3)", "#VALUE!"),
        ("=CHOOSE(NA(),1/0,2+3)", "#N/A"),
    ] {
        let (trace, fin) = trace_eval_steps(&wb, fx);
        assert_eq!(fin, want, "{fx}");
        assert!(
            trace.iter().all(|(expr, hl)| {
                hl != "(1/0)"
                    && hl != "1/0"
                    && hl != "(2+3)"
                    && hl != "2+3"
                    && !expr.contains("#DIV/0!")
                    && !expr.contains(",5)")
            }),
            "{fx} must not evaluate any choice: {trace:?}"
        );
    }
}

// #159: stepping out of completed referenced formula cell must reuse its computed result
#[test]
fn m5p3a_159_eval_steps_step_out_reuses_completed_child_result() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 1, formula_cell("=RAND()")); // B1 = RAND()

    // Repeat 3 rounds to ensure RAND() match is never coincidence
    for round in 0..3 {
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 2, "=B1+1");
        assert_eq!(ev.current(&wb).step_in_target, Some((0, 0, 1)));
        assert!(ev.step_in(&wb));
        assert_eq!(ev.depth(), 2);

        assert!(ev.step(&wb));
        let child = ev.current(&wb);
        assert!(child.done, "round {round}: child RAND() must be done");
        let child_val: f64 = child
            .expr
            .parse()
            .unwrap_or_else(|e| panic!("round {round}: bad child expr {}: {e}", child.expr));

        assert!(ev.step_out(&wb));
        assert_eq!(ev.depth(), 1);
        let parent_after_out = ev.current(&wb);
        assert!(!parent_after_out.done);
        assert_eq!(
            parent_after_out.expr,
            format!("={}+1", child.expr),
            "round {round}: parent must substitute exact child RAND() result rather than re-evaluating"
        );

        assert!(ev.step(&wb));
        let fin = ev.current(&wb);
        assert!(fin.done);
        let fin_val: f64 = fin.expr.parse().unwrap();
        assert!(
            (fin_val - (child_val + 1.0)).abs() < 1e-12,
            "round {round}: fin={fin_val} expected={}",
            child_val + 1.0
        );
    }

    // Single-reference parent `=B1` finishes immediately upon stepping out of completed child
    {
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 2, "=B1");
        assert!(ev.step_in(&wb));
        assert!(ev.step(&wb));
        let child = ev.current(&wb);
        assert!(child.done);
        assert!(ev.step_out(&wb));
        assert_eq!(ev.depth(), 1);
        let parent = ev.current(&wb);
        assert!(parent.done);
        assert_eq!(parent.expr, child.expr);
    }

    // 3-level volatile chain: C1 = B1+1, B1 = A1*2, A1 = RAND()
    {
        let mut wb3 = Workbook::new_blank();
        wb3.sheet_mut(0).set(0, 0, formula_cell("=RAND()")); // A1
        wb3.sheet_mut(0).set(0, 1, formula_cell("=A1*2")); // B1
        let mut ev = FormulaEvaluator::new(&wb3, 0, 0, 2, "=B1+1");
        assert!(ev.step_in(&wb3)); // into B1
        assert_eq!(ev.current(&wb3).step_in_target, Some((0, 0, 0)));
        assert!(ev.step_in(&wb3)); // into A1
        assert_eq!(ev.depth(), 3);
        assert!(ev.step(&wb3)); // evaluate A1 = RAND()
        let a1 = ev.current(&wb3);
        assert!(a1.done);
        let a1_val: f64 = a1.expr.parse().unwrap();

        assert!(ev.step_out(&wb3)); // back to B1
        assert_eq!(ev.depth(), 2);
        assert_eq!(ev.current(&wb3).expr, format!("={}*2", a1.expr));
        assert!(ev.step(&wb3)); // evaluate B1
        let b1 = ev.current(&wb3);
        assert!(b1.done);

        assert!(ev.step_out(&wb3)); // back to C1
        assert_eq!(ev.depth(), 1);
        assert_eq!(ev.current(&wb3).expr, format!("={}+1", b1.expr));
        assert!(ev.step(&wb3)); // evaluate C1
        let c1 = ev.current(&wb3);
        assert!(c1.done);
        let c1_val: f64 = c1.expr.parse().unwrap();
        assert!((c1_val - (a1_val * 2.0 + 1.0)).abs() < 1e-12);
    }

    // Stepping out BEFORE child completion must leave parent ref unevaluated (and not splice child AST)
    {
        let mut wb2 = Workbook::new_blank();
        wb2.sheet_mut(0).set(0, 0, num_cell(10.0)); // A1 = 10
        wb2.sheet_mut(0).set(0, 1, formula_cell("=A1/2")); // B1 = A1/2

        // Immediate step_out with zero steps in child
        let mut ev = FormulaEvaluator::new(&wb2, 0, 0, 2, "=B1+1");
        assert!(ev.step_in(&wb2));
        assert_eq!(ev.depth(), 2);
        assert!(!ev.current(&wb2).done);
        assert!(ev.step_out(&wb2));
        assert_eq!(ev.depth(), 1);
        let after_early_out = ev.current(&wb2);
        assert!(!after_early_out.done);
        assert_eq!(after_early_out.expr, "=B1+1");
        assert_eq!(after_early_out.step_in_target, Some((0, 0, 1)));
        while ev.step(&wb2) {}
        assert_eq!(ev.current(&wb2).expr, "6");

        // Partial step in child (A1 -> 10, still `=10/2` not done) then step_out
        let mut ev2 = FormulaEvaluator::new(&wb2, 0, 0, 2, "=B1+1");
        assert!(ev2.step_in(&wb2));
        assert!(ev2.step(&wb2)); // A1 -> 10
        assert!(!ev2.current(&wb2).done);
        assert!(ev2.step_out(&wb2));
        assert_eq!(ev2.depth(), 1);
        let after_partial_out = ev2.current(&wb2);
        assert!(!after_partial_out.done);
        assert_eq!(after_partial_out.expr, "=B1+1");
        while ev2.step(&wb2) {}
        assert_eq!(ev2.current(&wb2).expr, "6");
    }
}

// #484: XMLSS A1->R1C1->A1 roundtrip preserves LET/LAMBDA `r`/`c` parameters across arrays,
// structured refs, and commas in strings
#[test]
fn m5p3a_484_xmlss_let_array_and_structured_ref_roundtrip() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 3, text_cell("Item"));
        sh.set(0, 4, text_cell("Amt"));
        sh.set(1, 3, text_cell("x"));
        sh.set(1, 4, num_cell(10.0));
        sh.set(2, 3, text_cell("y"));
        sh.set(2, 4, num_cell(20.0));
        sh.tables.push(Table {
            name: "Tbl".into(),
            display: "Tbl".into(),
            range: (0, 3, 2, 4),
            columns: vec!["Item".into(), "Amt".into()],
            header_row: true,
            ..Default::default()
        });
    }

    let cases = [
        ("=LET(a,{1,2},c,3,SUM(a)+c)", 6.0),
        ("=LET(a,{1,2;3,4},r,10,c,3,SUM(a)+r+c)", 23.0),
        ("=LET(a,Tbl[[#Data],[Amt]],c,3,SUM(a)+c)", 33.0),
        (r#"=LET(a,"x,y",c,3,LEN(a)+c)"#, 6.0),
        (r#"=LET(a,"x""y,z",c,3,LEN(a)+c)"#, 8.0),
        (r#"=LET(a,{"a}b","c,d"},c,3,COUNTA(a)+c)"#, 5.0),
        ("=LET(a,{1,2},f,LAMBDA(r,c,r+c),f(SUM(a),4))", 7.0),
    ];

    for (formula, expected) in cases {
        let rc = a1_to_r1c1(formula, 1, 1); // B2
        let back = r1c1_to_a1(&rc, 1, 1);
        assert_eq!(
            back, formula,
            "A1->R1C1->A1 roundtrip at B2 corrupted LET/LAMBDA param (rc={rc})"
        );
        assert_eq!(
            eval_formula_at(&wb, 0, (1, 1), &back),
            FValue::Number(expected),
            "evaluated roundtrip {back}"
        );
    }

    // Positive controls: bare R/C outside LET/LAMBDA parameter declarations still map to axes
    assert_eq!(
        r1c1_to_a1("=LET(a,{1,2},SUM(a)+SUM(C))", 1, 1),
        "=LET(a,{1,2},SUM(a)+SUM(B:B))"
    );
    assert_eq!(r1c1_to_a1("=SUM(R)", 1, 1), "=SUM(2:2)");
}

// #85: DATE extreme month (i64::MIN / -2^63) returns #NUM! without debug overflow panic
#[test]
fn m5p3a_85_date_extreme_month_returns_num_without_overflow() {
    for sys in [DateSystem::D1900, DateSystem::D1904] {
        let mut wb = Workbook::new_blank();
        wb.date_system = sys;

        for fx in [
            "=DATE(2024,-POWER(2,63),1)",
            "=DATE(2024,POWER(2,63),1)",
            "=DATE(2024,1,-POWER(2,63))",
            "=DATE(2024,1,POWER(2,63))",
            "=DATE(2024,-9223372036854775808,1)",
            "=DATE(10000,1,1)",
            "=DATE(-1,1,1)",
        ] {
            assert_eq!(
                eval_formula(&wb, 0, fx),
                FValue::Error(ErrKind::Num),
                "{sys:?}: {fx}"
            );
        }

        assert_eq!(literal_date("DATE(2024,-9223372036854775808,1)", sys), None);

        // Valid rollover controls
        assert_eq!(
            eval_formula(&wb, 0, "=DATE(2024,0,1)"),
            eval_formula(&wb, 0, "=DATE(2023,12,1)"),
            "{sys:?}"
        );
        assert_eq!(
            eval_formula(&wb, 0, "=DATE(2024,-1,1)"),
            eval_formula(&wb, 0, "=DATE(2023,11,1)"),
            "{sys:?}"
        );
        assert_eq!(
            eval_formula(&wb, 0, "=DATE(2024,13,1)"),
            eval_formula(&wb, 0, "=DATE(2025,1,1)"),
            "{sys:?}"
        );
    }
}

// #94: IMDIV scaling avoids intermediate square overflow/underflow
#[test]
fn m5p3a_94_imdiv_extreme_scale_and_complex_divisors() {
    let wb = Workbook::new_blank();

    for (fx, want) in [
        (r#"=IMDIV(1,"1E200")"#, "1E-200"),
        ("=IMDIV(1,1E200)", "1E-200"),
        (r#"=IMDIV(1,"1E-200")"#, "1E+200"),
        ("=IMDIV(1,1E-200)", "1E+200"),
        (r#"=IMDIV(1,"1E200i")"#, "-1E-200i"),
        (r#"=IMDIV(1,"1E-200i")"#, "-1E+200i"),
        (r#"=IMDIV("1E200i","1E200i")"#, "1"),
        (r#"=IMDIV("1E-200i","1E-200i")"#, "1"),
        (r#"=IMDIV("1E200+1E200i","1E200-1E200i")"#, "i"),
        (r#"=IMDIV("1E-200+1E-200i","1E-200-1E-200i")"#, "i"),
        (r#"=IMDIV("2E200","1E200+1E200i")"#, "1-i"),
        (r#"=IMDIV("2E-200","1E-200+1E-200i")"#, "1-i"),
    ] {
        assert_eq!(eval_text(&wb, fx), want, "{fx}");
    }

    for (fx_re, want_re, fx_im, want_im) in [
        (
            r#"=IMREAL(IMDIV(1,"3E200+4E200i"))"#,
            1.2e-201_f64,
            r#"=IMAGINARY(IMDIV(1,"3E200+4E200i"))"#,
            -1.6e-201_f64,
        ),
        (
            r#"=IMREAL(IMDIV(1,"3E-200+4E-200i"))"#,
            1.2e199_f64,
            r#"=IMAGINARY(IMDIV(1,"3E-200+4E-200i"))"#,
            -1.6e199_f64,
        ),
    ] {
        let got_re = eval_number(&wb, fx_re);
        let got_im = eval_number(&wb, fx_im);
        assert!(
            (got_re - want_re).abs() <= want_re.abs() * 1e-12,
            "{fx_re}: got {got_re:e} want {want_re:e}"
        );
        assert!(
            (got_im - want_im).abs() <= want_im.abs() * 1e-12,
            "{fx_im}: got {got_im:e} want {want_im:e}"
        );
    }

    // True zero divisors must still return #NUM!
    for zero_fx in [
        "=IMDIV(1,0)",
        r#"=IMDIV(1,"0")"#,
        r#"=IMDIV(1,"0+0i")"#,
        r#"=IMDIV("1+2i","0i")"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, zero_fx),
            FValue::Error(ErrKind::Num),
            "{zero_fx}"
        );
    }
}

// #102: Z.TEST right tail must use symmetric lower tail instead of 1 - norm_cdf(z)
#[test]
fn m5p3a_102_z_test_extreme_right_tail_matches_norm_s_dist() {
    let wb = Workbook::new_blank();

    let expected = eval_number(&wb, "=NORM.S.DIST(-10,TRUE)");
    assert!(
        expected > 7.6e-24 && expected < 7.64e-24,
        "NORM.S.DIST(-10,TRUE) sanity check failed: {expected:e}"
    );

    for name in ["Z.TEST", "ZTEST"] {
        let fx = format!("={name}({{5,5,5,5}},0,1)");
        let got = eval_number(&wb, &fx);
        assert!(
            (got - expected).abs() <= expected * 1e-10,
            "{fx}: got {got:e}, expected {expected:e}"
        );
    }

    // Sample-sigma (omitted 3rd arg) extreme right tail: mean=10, s=sqrt(4/3), z=10*sqrt(3)
    let sample_expected = eval_number(&wb, "=NORM.S.DIST(-10*SQRT(3),TRUE)");
    assert!(sample_expected > 0.0);
    let sample_got = eval_number(&wb, "=Z.TEST({9,11,9,11},0)");
    assert!(
        (sample_got - sample_expected).abs() <= sample_expected * 1e-9,
        "sample-sigma Z.TEST got {sample_got:e}, expected {sample_expected:e}"
    );

    // Center, moderate, and left-tail controls
    assert!((eval_number(&wb, "=Z.TEST({5,5,5,5},5,1)") - 0.5).abs() < 1e-14);
    let left_expected = eval_number(&wb, "=NORM.S.DIST(10,TRUE)");
    assert!((eval_number(&wb, "=Z.TEST({-5,-5,-5,-5},0,1)") - left_expected).abs() < 1e-14);
    let mid_expected = eval_number(&wb, "=NORM.S.DIST(-SQRT(5),TRUE)");
    assert!((eval_number(&wb, "=Z.TEST({1,2,3,4,5},2,1)") - mid_expected).abs() < 1e-12);
}

// #115: a11y header scan checks all header-enabled tables, skips header_row==false,
// scans past col 201, and deduplicates overlapping filter/table headers
#[test]
fn m5p3a_115_a11y_header_scan_multi_table_wide_no_header_dedup() {
    let empty_headers = |wb: &Workbook| -> Vec<(u32, u32)> {
        let mut cells: Vec<(u32, u32)> = a11y::scan(wb)
            .into_iter()
            .filter(|i| i.kind == IssueKind::EmptyHeader)
            .map(|i| i.at.expect("EmptyHeader must report cell position"))
            .collect();
        cells.sort_unstable();
        cells
    };

    // 1. Multiple tables on one sheet: second table's empty header D4 must be reported
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "Data".into();
        sh.tables.push(Table {
            name: "One".into(),
            display: "One".into(),
            range: (0, 0, 1, 0),
            header_row: true,
            ..Default::default()
        });
        sh.set(0, 0, num_cell(1.0));
        sh.tables.push(Table {
            name: "Two".into(),
            display: "Two".into(),
            range: (3, 2, 4, 3),
            header_row: true,
            ..Default::default()
        });
        sh.set(3, 2, num_cell(1.0));
        sh.set(4, 3, num_cell(2.0));
        assert_eq!(empty_headers(&wb), vec![(3, 3)]);

        // Adding a sheet filter on Table One must NOT mask Table Two's empty header
        wb.sheet_mut(0).filter = Some(Filter::new(0, 0, 1, 0));
        assert_eq!(empty_headers(&wb), vec![(3, 3)]);
    }

    // 2. Table with header_row == false must be skipped (not flagged and no used_bounds fallback)
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "Data".into();
        sh.tables.push(Table {
            name: "NoHeader".into(),
            display: "NoHeader".into(),
            range: (0, 0, 1, 1),
            header_row: false,
            ..Default::default()
        });
        sh.set(0, 0, num_cell(1.0));
        sh.set(1, 1, num_cell(2.0));
        assert_eq!(empty_headers(&wb), Vec::<(u32, u32)>::new());

        // Adding a header-enabled second table reports only the second table's empty header
        wb.sheet_mut(0).tables.push(Table {
            name: "WithHeader".into(),
            display: "WithHeader".into(),
            range: (3, 2, 4, 3),
            header_row: true,
            ..Default::default()
        });
        wb.sheet_mut(0).set(3, 2, num_cell(1.0));
        wb.sheet_mut(0).set(4, 3, num_cell(2.0));
        assert_eq!(empty_headers(&wb), vec![(3, 3)]);
    }

    // 3. Wide 202-column table & wide filter: empty header at col 201 (GT1) must be reported
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "Data".into();
        sh.tables.push(Table {
            name: "Wide".into(),
            display: "Wide".into(),
            range: (0, 0, 1, 201),
            header_row: true,
            ..Default::default()
        });
        for c in 0..201 {
            sh.set(0, c, num_cell(1.0));
        }
        sh.set(1, 201, num_cell(2.0));
        assert_eq!(empty_headers(&wb), vec![(0, 201)]);

        // Same wide range via sheet filter without tables
        wb.sheet_mut(0).tables.clear();
        wb.sheet_mut(0).filter = Some(Filter::new(0, 0, 1, 201));
        assert_eq!(empty_headers(&wb), vec![(0, 201)]);
    }

    // 4. Overlapping filter and table headers must be deduplicated by cell position
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "Data".into();
        sh.filter = Some(Filter::new(0, 0, 3, 2)); // A1:C4
        sh.tables.push(Table {
            name: "Overlap".into(),
            display: "Overlap".into(),
            range: (0, 0, 3, 2),
            header_row: true,
            ..Default::default()
        });
        sh.set(0, 0, text_cell("H1"));
        sh.set(0, 2, text_cell("H3"));
        assert_eq!(empty_headers(&wb), vec![(0, 1)]);

        // Partial overlap: filter A1:B4 + table B1:C4 with B1 & C1 empty -> each reported once
        let sh = wb.sheet_mut(0);
        sh.filter = Some(Filter::new(0, 0, 3, 1));
        sh.tables[0].range = (0, 1, 3, 2);
        sh.set(0, 2, Cell::default());
        assert_eq!(empty_headers(&wb), vec![(0, 1), (0, 2)]);
    }
}

// #122: Excel-compatible casing for supplementary plane, Roman numerals, combining iota
// subscript, and Greek final sigma
#[test]
fn m5p3a_122_excel_compatible_casing_supplementary_roman_iota_sigma() {
    let wb = Workbook::new_blank();

    let cases = [
        // Supplementary plane (Deseret U+10400 𐐀 / U+10428 𐐨): unchanged in UPPER/LOWER/PROPER,
        // and non-letter for PROPER word boundaries
        (r#"=LOWER("𐐀")"#, "𐐀"),
        (r#"=LOWER("𐐀ABC")"#, "𐐀abc"),
        (r#"=LOWER("ABC𐐀")"#, "abc𐐀"),
        (r#"=LOWER("𐐀Σ")"#, "𐐀ς"),
        (r#"=LOWER("Σ𐐀")"#, "σ𐐀"),
        (r#"=UPPER("𐐨")"#, "𐐨"),
        (r#"=UPPER("𐐨ABC")"#, "𐐨ABC"),
        (r#"=UPPER("ABC𐐨")"#, "ABC𐐨"),
        (r#"=PROPER("𐐀ABC")"#, "𐐀Abc"),
        (r#"=PROPER("ABC𐐀")"#, "Abc𐐀"),
        (r#"=PROPER("𐐨ABC")"#, "𐐨Abc"),
        (r#"=PROPER("𐐨")"#, "𐐨"),
        (r#"=PROPER("𐐀Σ")"#, "𐐀Σ"),
        (r#"=PROPER("𐐨σ")"#, "𐐨Σ"),
        (r#"=PROPER("Σ𐐀")"#, "Σ𐐀"),
        // Roman numeral Ⅳ (U+2163): stays Ⅳ in LOWER/PROPER
        (r#"=LOWER("Ⅳ")"#, "Ⅳ"),
        (r#"=LOWER("ⅣABC")"#, "Ⅳabc"),
        (r#"=LOWER("ABCⅣ")"#, "abcⅣ"),
        (r#"=LOWER("ⅣΣ")"#, "Ⅳς"),
        (r#"=LOWER("ΣⅣ")"#, "σⅣ"),
        (r#"=PROPER("ABCⅣ")"#, "AbcⅣ"),
        (r#"=PROPER("ΣⅣ")"#, "ΣⅣ"),
        (r#"=PROPER("σⅣ")"#, "ΣⅣ"),
        (r#"=PROPER("ⅣABC")"#, "Ⅳabc"),
        // Combining Greek iota subscript U+0345: unchanged in UPPER/PROPER, non-letter for PROPER
        ("=UPPER(\"\u{0345}\")", "\u{0345}"),
        ("=UPPER(\"\u{0345}ABC\")", "\u{0345}ABC"),
        ("=UPPER(\"ABC\u{0345}\")", "ABC\u{0345}"),
        ("=UPPER(\"Σ\u{0345}\")", "Σ\u{0345}"),
        ("=PROPER(\"\u{0345}\")", "\u{0345}"),
        ("=PROPER(\"\u{0345}ABC\")", "\u{0345}Abc"),
        ("=PROPER(\"\u{0345}Σ\")", "\u{0345}Σ"),
        ("=PROPER(\"\u{0345}σ\")", "\u{0345}Σ"),
        ("=PROPER(\"1\u{0345}\")", "1\u{0345}"),
        // Greek final sigma: non-ASCII punct/NBSP do NOT trigger final sigma ς
        (r#"=LOWER("Σ（")"#, "σ（"),
        (r#"=LOWER("Σ•")"#, "σ•"),
        ("=LOWER(\"Σ\u{00a0}\")", "σ\u{00a0}"),
        (r#"=LOWER("Σ჻")"#, "σ჻"),
        // Controls: end-of-string and ASCII space/punct still produce final sigma ς
        (r#"=LOWER("Σ")"#, "ς"),
        (r#"=LOWER("Σ.")"#, "ς."),
        (r#"=LOWER("Σ ")"#, "ς "),
        (r#"=LOWER("ΟΣ")"#, "ος"),
        (r#"=LOWER("ΣΣ")"#, "σς"),
    ];

    for (fx, want) in cases {
        assert_eq!(eval_text(&wb, fx), want, "{fx}");
    }
}

// #144: legacy compatibility version 1 REPT/CLEAN/TRIM/SUBSTITUTE preserve unpaired UTF-16 surrogates
#[test]
fn m5p3a_144_legacy_compat_v1_preserves_unpaired_surrogates() {
    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 2, text_cell("😀")); // C1 = U+1F600 (128512)
        sh.set(0, 0, formula_cell("=MID(C1,1,1)")); // A1 = high surrogate 0xD83D
        sh.set(0, 1, formula_cell("=MID(C1,2,1)")); // B1 = low surrogate 0xDE00
    }
    recalc_all_force(&mut wb);

    assert_eq!(eval_formula(&wb, 0, "=LEN(C1)"), FValue::Number(2.0));
    assert_eq!(eval_formula(&wb, 0, "=EXACT(A1&B1,C1)"), FValue::Bool(true));
    assert_eq!(
        eval_formula(&wb, 0, "=UNICODE(A1&B1)"),
        FValue::Number(128_512.0)
    );

    for expr in [
        "REPT(A1,1)",
        "CLEAN(A1)",
        "CLEAN(CHAR(7)&A1)",
        "TRIM(A1)",
        r#"TRIM("  "&A1&"  ")"#,
        r#"SUBSTITUTE(A1,"x","y")"#,
        r#"SUBSTITUTE(A1,"x","y",1)"#,
        r#"SUBSTITUTE(A1,"","y")"#,
        r#"SUBSTITUTE("x"&A1,"x","")"#,
        "UPPER(A1)",
        "LOWER(A1)",
        "PROPER(A1)",
        r#"CONCAT(A1,"")"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, &format!("=EXACT(({expr})&B1,C1)")),
            FValue::Bool(true),
            "compat v1 EXACT failed for {expr}"
        );
        assert_eq!(
            eval_formula(&wb, 0, &format!("=UNICODE(({expr})&B1)")),
            FValue::Number(128_512.0),
            "compat v1 UNICODE failed for {expr}"
        );
    }

    assert_eq!(
        eval_formula(&wb, 0, "=LEN(REPT(A1,2))"),
        FValue::Number(2.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=UNICODE(MID(REPT(A1,2),2,1)&B1)"),
        FValue::Number(128_512.0)
    );

    // Control: compatibility version 2 treats 😀 as a single scalar char
    wb.compatibility_version = 2;
    recalc_all_force(&mut wb);
    for expr in [
        "REPT(A1,1)",
        "CLEAN(A1)",
        "TRIM(A1)",
        r#"SUBSTITUTE(A1,"x","y")"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, &format!("=EXACT(({expr})&B1,C1)")),
            FValue::Bool(true),
            "compat v2 EXACT failed for {expr}"
        );
        assert_eq!(
            eval_formula(&wb, 0, &format!("=UNICODE(({expr})&B1)")),
            FValue::Number(128_512.0),
            "compat v2 UNICODE failed for {expr}"
        );
    }
}
