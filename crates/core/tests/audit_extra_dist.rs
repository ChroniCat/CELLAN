//! Regression tests for Wave 1 `extra.rs` and `dist.rs` audit fixes (Excel 16.0 verified).

use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::{Cell, Value, Workbook};

fn eval(wb: &Workbook, expr: &str) -> FValue {
    formula::eval_formula(wb, 0, expr)
}

fn assert_num_near(wb: &Workbook, expr: &str, expected: f64, tol: f64) {
    let actual = eval(wb, expr);
    let FValue::Number(n) = actual else {
        panic!("{expr}: expected Number({expected}), got {actual:?}");
    };
    assert!(
        (n - expected).abs() <= tol,
        "{expr}: expected {expected} (±{tol}), got {n}"
    );
}

fn assert_err(wb: &Workbook, expr: &str, expected: ErrKind) {
    let actual = eval(wb, expr);
    assert_eq!(actual, FValue::Error(expected), "{expr}");
}

fn assert_text(wb: &Workbook, expr: &str, expected: &str) {
    let actual = eval(wb, expr);
    assert_eq!(actual, FValue::Text(expected.into()), "{expr}");
}

fn set_num(wb: &mut Workbook, r: u32, c: u32, v: f64) {
    wb.sheet_mut(0).set(r, c, Cell { value: Value::Number(v), formula: None });
}

fn set_text(wb: &mut Workbook, r: u32, c: u32, s: &str) {
    wb.sheet_mut(0).set(r, c, Cell { value: Value::Text(s.into()), formula: None });
}

fn set_bool(wb: &mut Workbook, r: u32, c: u32, b: bool) {
    wb.sheet_mut(0).set(r, c, Cell { value: Value::Bool(b), formula: None });
}

fn set_err(wb: &mut Workbook, r: u32, c: u32, e: ErrKind) {
    wb.sheet_mut(0).set(r, c, Cell { value: Value::Error(e), formula: None });
}

#[test]
fn ca3_precise_rounding_uses_sig15() {
    let wb = Workbook::new_blank();
    assert_num_near(&wb, "=FLOOR.PRECISE(0.3, 0.1)", 0.3, 1e-12);
    assert_num_near(&wb, "=FLOOR.PRECISE(0.7, 0.1)", 0.7, 1e-12);
    assert_num_near(&wb, "=CEILING.PRECISE(0.1+0.2, 0.1)", 0.3, 1e-12);
    assert_num_near(&wb, "=ISO.CEILING(0.1+0.2, 0.1)", 0.3, 1e-12);
    assert_num_near(&wb, "=FLOOR.PRECISE(-5, 2)", -6.0, 1e-12);
    assert_num_near(&wb, "=CEILING.PRECISE(-5, 2)", -4.0, 1e-12);
    assert_num_near(&wb, "=FLOOR.PRECISE(5, -2)", 4.0, 1e-12);
    assert_num_near(&wb, "=CEILING.PRECISE(5, -2)", 6.0, 1e-12);
}

#[test]
fn ca6_paired_stats_align_pairs_and_validate_lengths() {
    let mut wb = Workbook::new_blank();
    // A1:A4 = {1; ""; 3; 4}, B1:B4 = {10; 20; 30; 40}
    set_num(&mut wb, 0, 0, 1.0);
    set_text(&mut wb, 1, 0, "");
    set_num(&mut wb, 2, 0, 3.0);
    set_num(&mut wb, 3, 0, 4.0);
    for (r, v) in [10.0, 20.0, 30.0, 40.0].into_iter().enumerate() {
        set_num(&mut wb, r as u32, 1, v);
    }

    assert_num_near(&wb, "=PEARSON(A1:A4, B1:B4)", 1.0, 1e-12);
    assert_num_near(&wb, "=RSQ(B1:B4, A1:A4)", 1.0, 1e-12);
    assert_num_near(&wb, "=FORECAST(5, B1:B4, A1:A4)", 50.0, 1e-12);
    assert_num_near(&wb, "=FORECAST.LINEAR(5, B1:B4, A1:A4)", 50.0, 1e-12);
    // After the text row is skipped, Excel 2021's centered residual rounds negative.
    assert_err(&wb, "=STEYX(B1:B4, A1:A4)", ErrKind::Num);
    assert_num_near(&wb, "=COVARIANCE.P(A1:A4, B1:B4)", 140.0 / 9.0, 1e-11);
    assert_num_near(&wb, "=COVAR(A1:A4, B1:B4)", 140.0 / 9.0, 1e-11);
    assert_num_near(&wb, "=COVARIANCE.S(A1:A4, B1:B4)", 70.0 / 3.0, 1e-11);
    assert_num_near(&wb, "=SUMX2MY2(A1:A4, B1:B4)", -2574.0, 1e-12);
    assert_num_near(&wb, "=SUMX2PY2(A1:A4, B1:B4)", 2626.0, 1e-12);
    assert_num_near(&wb, "=SUMXMY2(A1:A4, B1:B4)", 2106.0, 1e-12);

    // Paired T.TEST skips misaligned text row 2
    // diffs = {-9, -27, -36}, mean = -24, var = (225 + 9 + 144)/2 = 189, t = -24/sqrt(63) = -3.02371578
    assert_num_near(&wb, "=T.TEST(A1:A4, B1:B4, 2, 1)", 0.094158, 1e-4);

    // Length mismatches return #N/A
    for expr in [
        "=PEARSON({1;2;3}, {10;20;30;40})",
        "=RSQ({1;2;3}, {10;20;30;40})",
        "=COVARIANCE.P({1;2;3}, {10;20;30;40})",
        "=COVARIANCE.S({1;2;3}, {10;20;30;40})",
        "=SUMXMY2({1;2;3}, {10;20;30;40})",
        "=T.TEST({1;2}, {1;2;3}, 2, 1)",
    ] {
        assert_err(&wb, expr, ErrKind::Na);
    }

    // Single-pair COVARIANCE.P / COVAR returns 0; COVARIANCE.S returns #DIV/0!
    assert_num_near(&wb, "=COVARIANCE.P({1}, {2})", 0.0, 1e-12);
    assert_num_near(&wb, "=COVAR({1}, {2})", 0.0, 1e-12);
    assert_err(&wb, "=COVARIANCE.S({1}, {2})", ErrKind::Div0);

    // Error propagation even when partner cell is text
    set_err(&mut wb, 1, 1, ErrKind::Div0);
    assert_err(&wb, "=PEARSON(A1:A4, B1:B4)", ErrKind::Div0);
}

#[test]
fn ca7_matrix_strict_types_and_relative_pivot_tolerance() {
    let mut wb = Workbook::new_blank();
    set_num(&mut wb, 0, 0, 1.0);
    set_err(&mut wb, 0, 1, ErrKind::Div0);
    set_num(&mut wb, 1, 0, 0.0);
    set_num(&mut wb, 1, 1, 1.0);
    assert_err(&wb, "=MDETERM(A1:B2)", ErrKind::Div0);
    assert_err(&wb, "=MINVERSE(A1:B2)", ErrKind::Div0);

    // Blank cell -> #VALUE!
    let mut wb2 = Workbook::new_blank();
    set_num(&mut wb2, 0, 0, 1.0);
    set_num(&mut wb2, 1, 0, 0.0);
    set_num(&mut wb2, 1, 1, 1.0);
    assert_err(&wb2, "=MDETERM(A1:B2)", ErrKind::Value);

    // Bool / text cell -> #VALUE!
    set_bool(&mut wb2, 0, 1, true);
    assert_err(&wb2, "=MDETERM(A1:B2)", ErrKind::Value);
    set_text(&mut wb2, 0, 1, "5");
    assert_err(&wb2, "=MINVERSE(A1:B2)", ErrKind::Value);

    // Tiny non-singular matrix uses relative norm tolerance
    assert_num_near(&wb, "=MDETERM({1E-15,0;0,1E-15})", 1e-30, 1e-42);
    let inv = eval(&wb, "=MINVERSE({1E-15,0;0,1E-15})");
    let FValue::Array(arr) = inv else {
        panic!("expected array from MINVERSE, got {inv:?}");
    };
    assert_eq!((arr.rows, arr.cols), (2, 2));
    assert!((arr.get(0, 0).to_number().unwrap() - 1e15).abs() < 1e5);
    assert!((arr.get(1, 1).to_number().unwrap() - 1e15).abs() < 1e5);

    // Singular matrix
    assert_num_near(&wb, "=MDETERM({1,2;2,4})", 0.0, 1e-12);
    assert_err(&wb, "=MINVERSE({1,2;2,4})", ErrKind::Num);
}

#[test]
fn ca8_and_ca21_stat_array_lifting_precision_and_percentrank() {
    let wb = Workbook::new_blank();

    // Array lifting on PERCENTILE.EXC / QUARTILE.EXC / RANK.AVG
    let p = eval(&wb, "=PERCENTILE.EXC({10;20;30;40;50}, {0.25,0.5,0.75})");
    let FValue::Array(pa) = p else { panic!("expected array: {p:?}") };
    assert_eq!((pa.rows, pa.cols), (1, 3));
    assert_eq!(pa.get(0, 0), FValue::Number(15.0));
    assert_eq!(pa.get(0, 1), FValue::Number(30.0));
    assert_eq!(pa.get(0, 2), FValue::Number(45.0));

    let q = eval(&wb, "=QUARTILE.EXC({10;20;30;40;50}, {1;2;3})");
    let FValue::Array(qa) = q else { panic!("expected array: {q:?}") };
    assert_eq!((qa.rows, qa.cols), (3, 1));
    assert_eq!(qa.get(0, 0), FValue::Number(15.0));
    assert_eq!(qa.get(1, 0), FValue::Number(30.0));
    assert_eq!(qa.get(2, 0), FValue::Number(45.0));

    let r = eval(&wb, "=RANK.AVG({10;20;20;30}, {10;20;20;30})");
    let FValue::Array(ra) = r else { panic!("expected array: {r:?}") };
    assert_eq!((ra.rows, ra.cols), (4, 1));
    assert_eq!(ra.get(0, 0), FValue::Number(4.0));
    assert_eq!(ra.get(1, 0), FValue::Number(2.5));
    assert_eq!(ra.get(2, 0), FValue::Number(2.5));
    assert_eq!(ra.get(3, 0), FValue::Number(1.0));

    // CA-21: exact equality without 1e-12 blur, significance arg, 1-element array
    assert_num_near(&wb, "=RANK.AVG(1E-13, {0,1E-13}, 1)", 2.0, 1e-12);
    assert_err(&wb, "=MODE.SNGL(1E-13, 2E-13)", ErrKind::Na);
    assert_num_near(&wb, "=PERCENTRANK.INC({1,2,3,4,5,6,7}, 2, 5)", 0.16666, 1e-12);
    assert_num_near(&wb, "=PERCENTRANK.INC({5}, 5)", 1.0, 1e-12);
    assert_num_near(&wb, "=PERCENTRANK.EXC({1,2,3}, 2, 4)", 0.5, 1e-12);
    assert_err(&wb, "=PERCENTRANK.INC({1,2,3}, 2, 0)", ErrKind::Num);
}

#[test]
fn ca9_ca16_ca17_ca24_distributions_and_inverses() {
    let wb = Workbook::new_blank();

    // CA-9: BINOM.DIST / POISSON.DIST boundary cases; NEGBINOM.DIST(0,5,1,FALSE) stays #NUM!
    assert_num_near(&wb, "=BINOM.DIST(10, 10, 0.5, TRUE)", 1.0, 1e-12);
    assert_num_near(&wb, "=BINOM.DIST(0, 10, 0, FALSE)", 1.0, 1e-12);
    assert_num_near(&wb, "=BINOM.DIST(1, 10, 0, FALSE)", 0.0, 1e-12);
    assert_num_near(&wb, "=BINOM.DIST(10, 10, 1, FALSE)", 1.0, 1e-12);
    assert_num_near(&wb, "=BINOM.DIST(9, 10, 1, TRUE)", 0.0, 1e-12);
    assert_num_near(&wb, "=POISSON.DIST(0, 0, FALSE)", 1.0, 1e-12);
    assert_num_near(&wb, "=POISSON.DIST(1, 0, FALSE)", 0.0, 1e-12);
    assert_num_near(&wb, "=POISSON.DIST(0, 0, TRUE)", 1.0, 1e-12);
    assert_err(&wb, "=NEGBINOM.DIST(0, 5, 1, FALSE)", ErrKind::Num);

    // CA-16: dynamic bracket expansion beyond 10000, p=0/1 & neg checks, PDF at x=0
    assert_num_near(&wb, "=T.INV(0.99999, 1)", 31830.988618, 1e-2);
    assert_num_near(&wb, "=T.INV.2T(0.00001, 1)", 63661.977237, 1e-2);
    assert_num_near(&wb, "=F.INV(0.9999, 1, 1)", 40_528_473.457, 1.0);
    assert_err(&wb, "=T.INV(0, 5)", ErrKind::Num);
    assert_err(&wb, "=T.INV(1, 5)", ErrKind::Num);
    assert_err(&wb, "=T.DIST.2T(-1, 5)", ErrKind::Num);
    assert_err(&wb, "=TDIST(-1, 5, 2)", ErrKind::Num);
    assert_err(&wb, "=TDIST(1, 5, 3)", ErrKind::Num);
    assert_num_near(&wb, "=TDIST(2, 5, 2)", 0.10193948, 1e-6);
    assert_num_near(&wb, "=CHISQ.DIST(0, 2, FALSE)", 0.5, 1e-12);
    assert_num_near(&wb, "=CHISQ.INV(0, 5)", 0.0, 1e-12);
    assert_err(&wb, "=CHISQ.INV(1, 5)", ErrKind::Num);
    assert_err(&wb, "=CHISQ.INV.RT(0, 5)", ErrKind::Num);
    assert_num_near(&wb, "=CHISQ.INV.RT(1, 5)", 0.0, 1e-12);
    assert_err(&wb, "=GAMMA.DIST(0, 1, 1, FALSE)", ErrKind::Num);
    assert_err(&wb, "=BETA.DIST(0, 1, 2, FALSE)", ErrKind::Num);

    // CA-17: BETA.DIST / BETADIST / BETA.INV with [A],[B]
    assert_num_near(&wb, "=BETADIST(0.5, 2, 3, 0, 1)", 0.6875, 1e-10);
    assert_num_near(&wb, "=BETA.DIST(5, 2, 3, TRUE, 0, 10)", 0.6875, 1e-10);
    assert_num_near(&wb, "=BETA.DIST(5, 2, 3, FALSE, 0, 10)", 0.15, 1e-10);
    assert_num_near(&wb, "=BETA.INV(0.6875, 2, 3, 0, 10)", 5.0, 1e-8);
    assert_err(&wb, "=BETA.INV(0, 2, 3)", ErrKind::Num);
    assert_err(&wb, "=BETA.INV(1, 2, 3)", ErrKind::Num);

    // CA-24: log-space F.DIST, TRIMMEAN, Z.TEST, MULTINOMIAL, BINOM.DIST.RANGE, PROB
    assert_num_near(&wb, "=F.DIST(1, 1200, 1200, FALSE)", 6.90844358, 1e-5);
    assert_err(&wb, "=TRIMMEAN({1,2,3}, 1)", ErrKind::Num);
    assert_err(&wb, "=Z.TEST({1,2,3}, 2, -5)", ErrKind::Num);
    assert_err(&wb, "=MULTINOMIAL(-1, 2)", ErrKind::Num);
    assert_num_near(&wb, "=MULTINOMIAL(1.9, 2.9)", 3.0, 1e-12);
    assert_err(&wb, "=BINOM.DIST.RANGE(10, 0.5, -1, 5)", ErrKind::Num);
    assert_num_near(&wb, "=PROB({1,2}, {-0.5,1.5}, 1)", -0.5, 1e-12);
}

#[test]
fn ca14_ca15_ca19_ca20_ca22_ca23_stats_and_regression() {
    let mut wb = Workbook::new_blank();

    // CA-14: MODE.MULT is vertical N×1
    let mm = eval(&wb, "=MODE.MULT({1,2,2,3,3})");
    let FValue::Array(mma) = mm else { panic!("expected array: {mm:?}") };
    assert_eq!((mma.rows, mma.cols), (2, 1));
    assert_eq!(mma.get(0, 0), FValue::Number(2.0));
    assert_eq!(mma.get(1, 0), FValue::Number(3.0));

    // CA-15 & PIU-17: T.TEST / TTEST type=2 pooled SE & tails validation, FTEST
    assert_num_near(&wb, "=T.TEST({1;2;3}, {2;4;6;8;10;12}, 2, 2)", 0.0632818, 1e-5);
    assert_num_near(&wb, "=TTEST({1;2;3}, {2;4;6;8;10;12}, 2, 2)", 0.0632818, 1e-5);
    assert_err(&wb, "=T.TEST({1;2;3}, {2;4;6}, 0, 2)", ErrKind::Num);
    assert_num_near(&wb, "=FTEST({1;2;3}, {2;4;6})", 0.4, 1e-5);

    // CA-19: STDEVA / VARA / STDEVPA / VARPA / MUNIT
    assert_num_near(&wb, "=STDEVA(1, \"5\")", 8.0f64.sqrt(), 1e-10);
    assert_err(&wb, "=STDEVA(1, \"abc\")", ErrKind::Value);
    assert_err(&wb, "=STDEVA(1, 1/0)", ErrKind::Div0);
    assert_num_near(&wb, "=STDEVPA(1, \"5\")", 2.0, 1e-10);
    assert_num_near(&wb, "=VARPA(1, \"5\")", 4.0, 1e-10);
    let mu = eval(&wb, "=MUNIT(3)");
    let FValue::Array(mua) = mu else { panic!("expected array: {mu:?}") };
    assert_eq!((mua.rows, mua.cols), (3, 3));
    assert_eq!(mua.get(0, 0), FValue::Number(1.0));
    assert_eq!(mua.get(0, 1), FValue::Number(0.0));
    assert_eq!(mua.get(2, 2), FValue::Number(1.0));
    assert_err(&wb, "=MUNIT(0)", ErrKind::Value);

    // CA-22 & PIU-17: CHISQ.TEST / CHITEST 1D goodness-of-fit & FREQUENCY bin order
    assert_num_near(&wb, "=CHISQ.TEST({10,20,30}, {20,20,20})", 0.00673795, 1e-6);
    assert_num_near(&wb, "=CHITEST({10,20,30}, {20,20,20})", 0.00673795, 1e-6);
    let freq = eval(&wb, "=FREQUENCY({5;6;15;25}, {20;10})");
    let FValue::Array(fa) = freq else { panic!("expected array: {freq:?}") };
    assert_eq!((fa.rows, fa.cols), (3, 1));
    assert_eq!(fa.get(0, 0), FValue::Number(1.0));
    assert_eq!(fa.get(1, 0), FValue::Number(2.0));
    assert_eq!(fa.get(2, 0), FValue::Number(1.0));

    let freq_dup = eval(&wb, "=FREQUENCY({5;15}, {10;10})");
    let FValue::Array(fda) = freq_dup else { panic!("expected array: {freq_dup:?}") };
    assert_eq!(fda.get(0, 0), FValue::Number(1.0));
    assert_eq!(fda.get(1, 0), FValue::Number(0.0));
    assert_eq!(fda.get(2, 0), FValue::Number(1.0));

    // CA-23: LINEST / TREND / GROWTH / LOGEST blank rejection, perfect-fit F=#NUM!, full LOGEST
    set_num(&mut wb, 0, 0, 2.0);
    // (1,0) intentionally blank
    set_num(&mut wb, 2, 0, 6.0);
    set_num(&mut wb, 0, 1, 1.0);
    set_num(&mut wb, 1, 1, 2.0);
    set_num(&mut wb, 2, 1, 3.0);
    assert_err(&wb, "=LINEST(A1:A3, B1:B3)", ErrKind::Value);
    assert_err(&wb, "=TREND(A1:A3, B1:B3)", ErrKind::Value);
    assert_err(&wb, "=GROWTH(A1:A3, B1:B3)", ErrKind::Value);
    assert_err(&wb, "=LOGEST(A1:A3, B1:B3)", ErrKind::Value);

    let ls = eval(&wb, "=LINEST({2;4;6}, {1;2;3}, TRUE, TRUE)");
    let FValue::Array(lsa) = ls else { panic!("expected array: {ls:?}") };
    assert_eq!((lsa.rows, lsa.cols), (5, 2));
    assert!((lsa.get(0, 0).to_number().unwrap() - 2.0).abs() < 1e-10);
    assert_eq!(lsa.get(3, 0), FValue::Error(ErrKind::Num)); // F = #NUM! when ss_resid == 0

    // Multivariate LOGEST with const=FALSE and stats=TRUE: y = 2^x1 * 3^x2
    let lg = eval(&wb, "=LOGEST({6;12;18;36}, {1,1;2,1;1,2;2,2}, FALSE, TRUE)");
    let FValue::Array(lga) = lg else { panic!("expected array: {lg:?}") };
    assert_eq!((lga.rows, lga.cols), (5, 3));
    // Reversed order: [m2=3, m1=2, b=1]
    assert!((lga.get(0, 0).to_number().unwrap() - 3.0).abs() < 1e-8);
    assert!((lga.get(0, 1).to_number().unwrap() - 2.0).abs() < 1e-8);
    assert!((lga.get(0, 2).to_number().unwrap() - 1.0).abs() < 1e-8);
    assert_eq!(lga.get(1, 2), FValue::Error(ErrKind::Na)); // se_b = #N/A when const=FALSE

    // CA-20: FORECAST.ETS.CONFINT reads seasonality from arg 4 (not arg 3)
    for i in 0..12u32 {
        set_num(&mut wb, i, 5, (i + 1) as f64);
        let seasonal = [10.0, 20.0, 30.0, 40.0][(i % 4) as usize] + i as f64;
        set_num(&mut wb, i, 6, seasonal);
    }
    // Excel detects period four automatically. Both seasonal models fit this
    // trend exactly, while disabling seasonality leaves a positive interval.
    for seasonality in [1, 4] {
        assert_num_near(&wb, &format!("=FORECAST.ETS.CONFINT(13,G1:G12,F1:F12,0.95,{seasonality})"), 0.0, 1e-12);
        assert_num_near(&wb, &format!("=FORECAST.ETS(13,G1:G12,F1:F12,{seasonality})"), 22.0, 1e-12);
    }
    assert!(eval(&wb, "=FORECAST.ETS.CONFINT(13,G1:G12,F1:F12,0.95,0)").to_number().unwrap() > 0.0);
}

#[test]
fn ca18_database_prefix_match_field_validation_omitted_field_and_errors() {
    let mut wb = Workbook::new_blank();
    // Database A1:B4
    set_text(&mut wb, 0, 0, "Item");
    set_text(&mut wb, 0, 1, "Amt");
    set_text(&mut wb, 1, 0, "Apple");
    set_num(&mut wb, 1, 1, 10.0);
    set_text(&mut wb, 2, 0, "Apricot");
    set_num(&mut wb, 2, 1, 20.0);
    set_text(&mut wb, 3, 0, "Banana");
    set_num(&mut wb, 3, 1, 50.0);

    // Criteria D1:D2 -> prefix "Ap"
    set_text(&mut wb, 0, 3, "Item");
    set_text(&mut wb, 1, 3, "Ap");
    assert_num_near(&wb, "=DSUM(A1:B4, \"Amt\", D1:D2)", 30.0, 1e-12);

    // Exact match "=Ap" -> 0
    set_text(&mut wb, 1, 3, "=Ap");
    assert_num_near(&wb, "=DSUM(A1:B4, \"Amt\", D1:D2)", 0.0, 1e-12);

    // field <= 0 -> #VALUE!
    set_text(&mut wb, 1, 3, "Ap");
    assert_err(&wb, "=DSUM(A1:B4, 0, D1:D2)", ErrKind::Value);
    assert_err(&wb, "=DSUM(A1:B4, -1, D1:D2)", ErrKind::Value);

    // Omitted field allowed in DCOUNT / DCOUNTA
    assert_num_near(&wb, "=DCOUNT(A1:B4, , D1:D2)", 2.0, 1e-12);
    assert_num_near(&wb, "=DCOUNTA(A1:B4, , D1:D2)", 2.0, 1e-12);
    assert_err(&wb, "=DSUM(A1:B4, , D1:D2)", ErrKind::Value);

    // Matched value cell error propagates
    set_err(&mut wb, 2, 1, ErrKind::Div0);
    assert_err(&wb, "=DSUM(A1:B4, \"Amt\", D1:D2)", ErrKind::Div0);
    assert_err(&wb, "=DAVERAGE(A1:B4, \"Amt\", D1:D2)", ErrKind::Div0);
}

#[test]
fn da8_da16_da24_da27_lr24_tdf28_text_and_dynamic_arrays() {
    let mut wb = Workbook::new_blank();
    set_text(&mut wb, 0, 0, "x");
    set_text(&mut wb, 1, 0, "y");

    // DA-8: VALUETOTEXT & ARRAYTOTEXT
    assert_text(&wb, "=VALUETOTEXT(\"hi\", 1)", "\"hi\"");
    assert_text(&wb, "=VALUETOTEXT(\"hi\", 0)", "hi");
    assert_text(&wb, "=VALUETOTEXT(123, 1)", "123");
    assert_text(&wb, "=VALUETOTEXT(1/0, 0)", "#DIV/0!");
    assert_err(&wb, "=VALUETOTEXT(\"hi\", 2)", ErrKind::Value);
    let vt = eval(&wb, "=VALUETOTEXT(A1:A2)");
    let FValue::Array(vta) = vt else { panic!("expected array: {vt:?}") };
    assert_eq!((vta.rows, vta.cols), (2, 1));
    assert_eq!(vta.get(0, 0), FValue::Text("x".into()));
    assert_eq!(vta.get(1, 0), FValue::Text("y".into()));
    assert_text(&wb, "=ARRAYTOTEXT({1,\"a\";TRUE,2}, 0)", "1, a, TRUE, 2");
    assert_text(&wb, "=ARRAYTOTEXT({1,\"a\";TRUE,2}, 1)", "{1,\"a\";TRUE,2}");
    assert_err(&wb, "=ARRAYTOTEXT({1,2}, 2)", ErrKind::Value);

    // DA-16: WRAPROWS / WRAPCOLS reject 2D input
    assert_err(&wb, "=WRAPROWS({1,2;3,4}, 2)", ErrKind::Value);
    assert_err(&wb, "=WRAPCOLS({1,2;3,4}, 2)", ErrKind::Value);
    let wr = eval(&wb, "=WRAPROWS({1,2,3}, 2)");
    let FValue::Array(wra) = wr else { panic!("expected array: {wr:?}") };
    assert_eq!((wra.rows, wra.cols), (2, 2));
    assert_eq!(wra.get(1, 1), FValue::Error(ErrKind::Na));

    // DA-24: TEXTBEFORE / TEXTAFTER
    assert_err(&wb, "=TEXTBEFORE(\"\", \",\")", ErrKind::Na);
    assert_err(&wb, "=TEXTBEFORE(\"\", \",\", 1, 0, 0, \"miss\")", ErrKind::Value);
    assert_err(&wb, "=TEXTBEFORE(\"abc\", \",\", -5)", ErrKind::Value);
    assert_err(&wb, "=TEXTBEFORE(\"a-b\", \"-\", 1, 2)", ErrKind::Value);
    assert_err(&wb, "=TEXTBEFORE(\"a-b\", \"-\", 1, 0, 2)", ErrKind::Value);
    let tb = eval(&wb, "=TEXTBEFORE({\"a-1\";\"b-2\"}, \"-\")");
    let FValue::Array(tba) = tb else { panic!("expected array: {tb:?}") };
    assert_eq!((tba.rows, tba.cols), (2, 1));
    assert_eq!(tba.get(0, 0), FValue::Text("a".into()));
    assert_eq!(tba.get(1, 0), FValue::Text("b".into()));

    // DA-27: TEXTSPLIT simultaneous col/row scan, empty delim error, match_mode validation
    let ts = eval(&wb, "=TEXTSPLIT(\"a--b-c\", \"--\", \"-\")");
    let FValue::Array(tsa) = ts else { panic!("expected array: {ts:?}") };
    assert_eq!((tsa.rows, tsa.cols), (2, 2));
    assert_eq!(tsa.get(0, 0), FValue::Text("a".into()));
    assert_eq!(tsa.get(0, 1), FValue::Text("b".into()));
    assert_eq!(tsa.get(1, 0), FValue::Text("c".into()));
    assert_eq!(tsa.get(1, 1), FValue::Error(ErrKind::Na));
    assert_err(&wb, "=TEXTSPLIT(\"a,b\", {\",\",\"\"})", ErrKind::Value);
    assert_err(&wb, "=TEXTSPLIT(\"a,b\", \",\", , FALSE, 5)", ErrKind::Value);

    // LR-24: HYPERLINK error propagation, type preservation, empty 2nd arg -> 0
    assert_err(&wb, "=HYPERLINK(\"https://x\", 1/0)", ErrKind::Div0);
    assert_eq!(eval(&wb, "=HYPERLINK(\"https://x\", 42)"), FValue::Number(42.0));
    assert_eq!(eval(&wb, "=HYPERLINK(\"https://x\", TRUE)"), FValue::Bool(true));
    assert_eq!(eval(&wb, "=HYPERLINK(\"https://x\", )"), FValue::Number(0.0));
    assert_text(&wb, "=HYPERLINK(\"https://x\")", "https://x");

    // TDF-28: UNICHAR bounds
    assert_err(&wb, "=UNICHAR(0)", ErrKind::Value);
    assert_err(&wb, "=UNICHAR(-4294967231)", ErrKind::Value);
    assert_text(&wb, "=UNICHAR(65)", "A");
}

#[test]
fn tdf11_tdf12_tdf14_tdf20_tdf22_tdf25_text_date_and_dbcs() {
    let wb = Workbook::new_blank();

    // TDF-11: NUMBERVALUE
    assert_num_near(&wb, "=NUMBERVALUE(\"123,45\", \",\")", 123.45, 1e-12);
    assert_num_near(&wb, "=NUMBERVALUE(\"\")", 0.0, 1e-12);
    assert_num_near(&wb, "=NUMBERVALUE(\"1 234.5\")", 1234.5, 1e-12);
    assert_num_near(&wb, "=NUMBERVALUE(\"50%%\")", 0.005, 1e-12);
    assert_err(&wb, "=NUMBERVALUE(\"123,45\", \",\", \",\")", ErrKind::Value);
    assert_err(&wb, "=NUMBERVALUE(\"1.2,3\", \".\", \",\")", ErrKind::Value);

    // TDF-12 & TDF-4: DATEVALUE / TIMEVALUE & date strings in extra.rs functions
    assert_num_near(&wb, "=DATEVALUE(\"2024-01-15 12:30:00\")", 45306.0, 1e-12);
    assert_num_near(&wb, "=DATEVALUE(\"15-Jan-2024\")", 45306.0, 1e-12);
    assert_num_near(&wb, "=DATEVALUE(\"Jan 15, 2024\")", 45306.0, 1e-12);
    assert_num_near(&wb, "=DATEVALUE(\"2024/01/15\")", 45306.0, 1e-12);
    assert_num_near(&wb, "=DATEVALUE(\"2024年1月15日\")", 45306.0, 1e-12);
    assert_err(&wb, "=DATEVALUE(\"1899-12-15\")", ErrKind::Value);
    assert_num_near(&wb, "=TIMEVALUE(\"2024-01-15 14:30:00\")", 14.5 / 24.0, 1e-12);
    assert_err(&wb, "=TIMEVALUE(\"12:30:abc\")", ErrKind::Value);
    assert_num_near(&wb, "=TIMEVALUE(\"25:00\")", 1.0 / 24.0, 1e-12);
    assert_num_near(&wb, "=ISOWEEKNUM(\"2024-01-01\")", 1.0, 1e-12);

    // TDF-14/15: FIXED / DOLLAR / RMB
    assert_text(&wb, "=FIXED(1234.567, -2)", "1,200");
    assert_text(&wb, "=FIXED(2.5, 0)", "3");
    assert_text(&wb, "=FIXED(-0.001, 2)", "0.00");
    assert_text(&wb, "=FIXED(1234.5, , TRUE)", "1234.50");
    assert_err(&wb, "=FIXED(1234, 2, 1/0)", ErrKind::Div0);
    assert_eq!(eval(&wb, "=DOLLAR(1234.567,-2)"), eval(&wb, "=DOLLAR(1200,0)"));
    assert_text(&wb, "=RMB(1234.56)", "¥1,234.56");

    // TDF-20: DAYS360 US Feb-EOM rule & arg-2 error propagation
    assert_num_near(&wb, "=DAYS360(DATE(2023,2,28), DATE(2023,3,1), FALSE)", 1.0, 1e-12);
    assert_num_near(&wb, "=DAYS360(DATE(2023,2,28), DATE(2023,3,31), FALSE)", 30.0, 1e-12);
    assert_num_near(&wb, "=DAYS360(\"2023-02-28\", \"2023-03-31\", FALSE)", 30.0, 1e-12);
    assert_err(&wb, "=DAYS360(DATE(2023,1,1), DATE(2023,2,1), 1/0)", ErrKind::Div0);

    // TDF-22: NETWORKDAYS.INTL / WORKDAY.INTL omitted weekend defaults to Sat/Sun
    assert_num_near(
        &wb,
        "=NETWORKDAYS.INTL(DATE(2024,1,1), DATE(2024,1,5), , DATE(2024,1,1))",
        4.0,
        1e-12,
    );
    assert_num_near(
        &wb,
        "=WORKDAY.INTL(DATE(2024,1,1), 4, , DATE(2024,1,2))",
        45299.0, // 2024-01-08
        1e-12,
    );
    assert_num_near(
        &wb,
        "=NETWORKDAYS.INTL(\"2024-01-01\", \"2024-01-05\", \"1111111\")",
        0.0,
        1e-12,
    );
    assert_err(
        &wb,
        "=NETWORKDAYS.INTL(DATE(2024,1,1), DATE(2024,1,5), 1/0)",
        ErrKind::Value,
    );

    // TDF-25: MIDB trailing spaces, SEARCHB trailing ~, NUMBERSTRING rounding, REPLACEB, DBCS, BAHTTEXT
    assert_text(&wb, "=MIDB(\"中文\", 2, 2)", "  ");
    assert_text(&wb, "=MIDB(\"中文\", 1, 1)", " ");
    assert_num_near(&wb, "=SEARCHB(\"a~\", \"a~b\")", 1.0, 1e-12);
    assert_text(&wb, "=NUMBERSTRING(12.6, 1)", "一十三");
    assert_text(&wb, "=REPLACEB(\"中文abc\", 3, 2, \"X\")", "中Xabc");
    assert_text(&wb, "=REPLACEB(\"中文\", 2, 2, \"X\")", " X ");
    assert_text(&wb, "=DBCS(\"ABC 123\")", "ＡＢＣ　１２３");
    assert_text(&wb, "=WIDECHAR(\"ABC 123\")", "ＡＢＣ　１２３");
    assert_text(
        &wb,
        "=BAHTTEXT(1234.56)",
        "หนึ่งพันสองร้อยสามสิบสี่บาทห้าสิบหกสตางค์",
    );
    assert_text(&wb, "=BAHTTEXT(0)", "ศูนย์บาทถ้วน");
    assert_text(&wb, "=BAHTTEXT(21)", "ยี่สิบเอ็ดบาทถ้วน");
}

#[test]
fn tdf8_tdf9_tdf23_bonds_depreciation_and_financial_solvers() {
    let wb = Workbook::new_blank();

    // TDF-8: PRICE / YIELD / DURATION / MDURATION with basis & N=1 simple interest
    assert_num_near(
        &wb,
        "=PRICE(DATE(2008,2,15), DATE(2017,11,15), 0.0575, 0.065, 100, 2, 0)",
        94.6343618,
        1e-5,
    );
    assert_num_near(
        &wb,
        "=PRICE(\"2024-01-15\", \"2024-06-15\", 0.06, 0.05, 100, 2, 1)",
        100.3965142,
        1e-5,
    );
    assert_num_near(
        &wb,
        "=YIELD(DATE(2024,1,15), DATE(2024,6,15), 0.06, 100.3965142, 100, 2, 1)",
        0.05,
        1e-6,
    );
    assert_num_near(
        &wb,
        "=YIELD(DATE(2008,2,15), DATE(2017,11,15), 0.0575, 94.6343618, 100, 2, 0)",
        0.065,
        1e-6,
    );
    assert_num_near(
        &wb,
        "=DURATION(DATE(2024,4,1), DATE(2026,1,1), 0.08, 0.06, 2, 0)",
        1.6398356,
        1e-5,
    );
    assert_num_near(
        &wb,
        "=MDURATION(DATE(2024,4,1), DATE(2026,1,1), 0.08, 0.06, 2, 0)",
        1.6398356 / 1.03,
        1e-5,
    );
    assert_err(
        &wb,
        "=PRICE(DATE(2024,1,15), DATE(2024,6,15), 0.06, 0.05, 100, 3, 0)",
        ErrKind::Num,
    );

    // TDF-9: VDB 7th arg no_switch, end>life, cost==0
    assert_num_near(&wb, "=VDB(2400, 0, 10, 6, 7, 2, TRUE)", 125.82912, 1e-5);
    assert_num_near(&wb, "=VDB(2400, 0, 10, 6, 7, 2, FALSE)", 157.2864, 1e-5);
    assert_err(&wb, "=VDB(2400, 300, 5, 0, 6)", ErrKind::Num);
    assert_num_near(&wb, "=VDB(0, 0, 5, 0, 1)", 0.0, 1e-12);

    // TDF-23: XNPV, IRR scale-invariance, MIRR, RATE type, DB, DDB
    assert_err(
        &wb,
        "=XNPV(0.1, {-100, 120}, {45306, 45200})",
        ErrKind::Num,
    );
    assert_num_near(
        &wb,
        "=XNPV(0.1, {-100, 110}, {\"2024-01-01\", \"2024-12-31\"})",
        0.0,
        1e-6,
    );
    assert_num_near(&wb, "=IRR({-1E+12, 6E+11, 6E+11})", 0.130662386, 1e-7);
    assert_num_near(&wb, "=IRR({-1E-11, 2E-11})", 1.0, 1e-7);
    assert_err(&wb, "=MIRR({100, 50, 20}, 0.1, 0.12)", ErrKind::Div0);
    assert_num_near(&wb, "=MIRR({-100, -50, -20}, 0.1, 0.12)", -1.0, 1e-12);
    // RATE normalizes type != 0 to 1
    let r_t1 = eval(&wb, "=RATE(12, -100, 1000, 0, 1)").to_number().unwrap();
    let r_t5 = eval(&wb, "=RATE(12, -100, 1000, 0, 5)").to_number().unwrap();
    assert!((r_t1 - r_t5).abs() < 1e-12);

    // DB: trunc(period), bounds, cost==0
    let db1 = eval(&wb, "=DB(10000, 1000, 5, 1)").to_number().unwrap();
    assert_num_near(&wb, "=DB(10000, 1000, 5, 1.5)", db1, 1e-10);
    assert_num_near(&wb, "=DB(0, 0, 5, 1)", 0.0, 1e-12);
    assert_err(&wb, "=DB(10000, 1000, 5, 6, 12)", ErrKind::Num);
    assert_err(&wb, "=DB(10000, 1000, 5, 1, 13)", ErrKind::Num);

    // DDB: fractional power formula & bounds
    assert_num_near(&wb, "=DDB(2400, 300, 10, 1.5)", 429.3250517, 1e-5);
    assert_err(&wb, "=DDB(1000, 100, 5, 6)", ErrKind::Num);
    assert_err(&wb, "=DDB(-1000, 100, 5, 1)", ErrKind::Num);
    assert_err(&wb, "=DDB(1000, 100, 5, 1, 0)", ErrKind::Num);
}

#[test]
fn dated_cash_flows_keep_amounts_and_dates_on_the_same_row() {
    let mut wb = Workbook::new_blank();
    set_num(&mut wb, 0, 0, -100.0);
    set_num(&mut wb, 2, 0, 121.0);
    set_num(&mut wb, 0, 1, 45000.0);
    set_num(&mut wb, 1, 1, 45365.0);
    // The two ranges contain equal counts of numbers, but the second payment
    // has no date. Never borrow B2 for A3.
    assert_err(&wb, "=XIRR(A1:A3,B1:B3)", ErrKind::Num);
    assert_err(&wb, "=XNPV(0.1,A1:A3,B1:B3)", ErrKind::Num);
    assert_err(&wb, "=XIRR(A1:A3,B1:B2)", ErrKind::Num);

    // A shared blank row may be skipped. Preserve fractional date truncation,
    // actual zero payments and errors from either range.
    set_num(&mut wb, 0, 2, 45000.9);
    set_num(&mut wb, 2, 2, 45365.0);
    assert_num_near(&wb, "=XIRR(A1:A3,C1:C3)", 0.21, 1e-9);
    assert_num_near(&wb, "=XNPV(0.1,A1:A3,C1:C3)", 10.0, 1e-9);
    set_num(&mut wb, 1, 0, 0.0);
    set_num(&mut wb, 1, 2, 45010.0);
    assert_num_near(&wb, "=XIRR(A1:A3,C1:C3)", 0.21, 1e-9);
    set_err(&mut wb, 1, 2, ErrKind::Na);
    assert_err(&wb, "=XNPV(0.1,A1:A3,C1:C3)", ErrKind::Na);
    set_err(&mut wb, 1, 0, ErrKind::Div0);
    assert_err(&wb, "=XIRR(A1:A3,C1:C3)", ErrKind::Div0);
}

#[test]
fn ols_limits_scratch_and_work_before_solving() {
    let wb = Workbook::new_blank();
    // Two observations with 100,000 predictors would require a 74 GiB XᵀX.
    assert_err(&wb, "=LINEST({1,2},SEQUENCE(100000,2))", ErrKind::Num);
    for name in ["LOGEST", "TREND", "GROWTH"] {
        let expr = format!("={name}({{1,2}},SEQUENCE(20,2))");
        assert_err(&wb, &expr, ErrKind::Num);
    }
    // This one is full-rank, but exceeds the work budget even without an intercept.
    assert_err(&wb, "=LINEST(SEQUENCE(400),MUNIT(400),FALSE)", ErrKind::Num);
    // Preserve single-observation compatibility and small square designs.
    assert_num_near(&wb, "=TREND({7},{2},5)", 7.0, 1e-12);
    assert_num_near(&wb, "=TREND({2;3},MUNIT(2),{4,5},FALSE)", 23.0, 1e-12);
}

#[test]
fn db_skips_full_periods_and_prorates_first_and_last() {
    let wb = Workbook::new_blank();
    assert_num_near(&wb, "=DB(10000,1000,1E12,1E12)", 0.0, 0.0);
    assert_num_near(&wb, "=DB(10000,1000,1E30,1E30,6)", 0.0, 0.0);
    assert_num_near(&wb, "=DB(10000,0,1E12,1E12,6)", 0.0, 0.0);
    assert_err(&wb, "=DB(10000,1000,1E20,1E21,6)", ErrKind::Num);
    // Compare the closed form with a short period-by-period schedule. The
    // rounded depreciation rate for a salvage ratio of 0.1 over 5 years is 0.369.
    for months in [1, 6, 12] {
        let mut book = 10000.0;
        let last = if months == 12 { 5 } else { 6 };
        for period in 1..=last {
            let fraction = match period {
                1 => months as f64 / 12.0,
                6 => (12 - months) as f64 / 12.0,
                _ => 1.0,
            };
            let dep = book * 0.369 * fraction;
            let expr = format!("=DB(10000,1000,5,{period},{months})");
            assert_num_near(&wb, &expr, dep, 1e-9);
            book -= dep;
        }
    }
}

#[test]
fn excel_2021_engineering_functions_and_discrete_quantiles() {
    let wb = Workbook::new_blank();
    // Lower-tail probabilities and complements need more than seven significant digits.
    assert_num_near(&wb, "=ERFC(3)", 2.209049699858544e-5, 2e-17);
    assert_num_near(&wb, "=NORM.S.DIST(-4,TRUE)", 3.16712418331199e-5, 2e-17);
    assert_num_near(&wb, "=GAUSS(1E-12)", 3.989422804014327e-13, 1e-27);
    assert_num_near(&wb, "=HYPGEOMDIST(1,5,8,20)", 0.2554179566563468, 2e-12);
    assert_num_near(&wb, "=NEGBINOMDIST(1,1,0.1)", 0.09, 1e-13);
    assert_err(&wb, "=NEGBINOM.DIST(3,1,0,TRUE)", ErrKind::Num);
    assert_err(&wb, "=NEGBINOMDIST(3,1,1)", ErrKind::Num);
    assert_err(&wb, "=BINOM.DIST(0,4,1,FALSE)", ErrKind::Num);
    assert_num_near(&wb, "=BINOM.DIST(0,0,1,FALSE)", 1.0, 0.0);
    assert_num_near(&wb, "=BINOM.DIST.RANGE(4,1,0)", 0.0, 0.0);

    assert_num_near(&wb, "=BESSELJ(10,1)", 0.04347224965225415, 1e-13);
    assert_num_near(&wb, "=BESSELJ(-3,3)", -0.3090628647675683, 1e-13);
    assert_num_near(&wb, "=BESSELY(3,2.7)", -0.16040039923070398, 1e-13);
    assert_num_near(&wb, "=BESSELI(10,2)", 2281.518997169878, 5e-10);
    assert_err(&wb, "=BESSELJ(2,-0.1)", ErrKind::Num);
    assert_err(&wb, "=BESSELK(0,1)", ErrKind::Num);
    assert_err(&wb, "=BESSELI(710,0)", ErrKind::Num);
    assert_err(&wb, "=BESSELJ(1E-50,9)", ErrKind::Num);

    for (n, median) in [(3, 1.0), (5, 3.0), (7, 4.0), (9, 4.0), (11, 5.0)] {
        for name in ["BINOM.INV", "CRITBINOM"] {
            assert_num_near(&wb, &format!("={name}({n},0.5,0.5)"), median, 0.0);
            assert_num_near(&wb, &format!("={name}({n},0.5,0.5-1E-12)"), (n/2) as f64, 0.0);
            assert_num_near(&wb, &format!("={name}({n},0.5,0.5+1E-12)"), (n/2+1) as f64, 0.0);
        }
    }
    assert_num_near(&wb, "=BINOM.INV(4,0.5,BINOM.DIST(0,4,0.5,TRUE))", 1.0, 0.0);
    assert_num_near(&wb, "=BINOM.INV(4,0.5,BINOM.DIST(1,4,0.5,TRUE))", 1.0, 0.0);
    assert_num_near(&wb, "=BINOM.INV(1025,0.5,0.5-1E-12)", 512.0, 0.0);
    assert_num_near(&wb, "=BINOM.INV(1025,0.5,0.5+1E-12)", 513.0, 0.0);
}

#[test]
fn bit_operands_and_outputs_are_unsigned_48_bit_integers() {
    let wb = Workbook::new_blank();
    for op in ["BITAND", "BITOR", "BITXOR", "BITLSHIFT", "BITRSHIFT"] {
        for n in ["-0.5", "3.8", "2^48", "2^48-0.5"] {
            assert_err(&wb, &format!("={op}({n},0)"), ErrKind::Num);
        }
        assert_err(&wb, &format!("={op}(NA(),1)"), ErrKind::Na);
        assert_err(&wb, &format!("={op}(-1,NA())"), ErrKind::Na);
        assert_err(&wb, &format!("={op}(0.5,1/0)"), ErrKind::Div0);
    }
    for op in ["BITAND", "BITOR", "BITXOR"] {
        assert_err(&wb, &format!("={op}(1,3.2)"), ErrKind::Num);
    }
    for f in ["=BITLSHIFT(2^40,8)", "=BITRSHIFT(2^40,-8)", "=BITLSHIFT(1,-1E100)"] {
        assert_err(&wb, f, ErrKind::Num);
    }
    assert_num_near(&wb, "=BITLSHIFT(0,1E100)", 0.0, 0.0);
    assert_err(&wb, "=BITRSHIFT(0,NA())", ErrKind::Na);
    assert_num_near(&wb, "=BITLSHIFT(1,47)", (1u64 << 47) as f64, 0.0);
    assert_num_near(&wb, "=BITRSHIFT(2^48-1,47)", 1.0, 0.0);
    assert_num_near(&wb, "=BITRSHIFT(8,-1.9)", 16.0, 0.0);
}

#[test]
fn seriessum_validates_coefficients_and_zero_to_nonpositive_powers() {
    let mut wb = Workbook::new_blank();
    set_num(&mut wb, 1, 0, 3.0);
    set_text(&mut wb, 1, 1, "3");
    for f in ["=SERIESSUM(0,0,1,{0,2})", "=SERIESSUM(0,2,-1,{3,2,0})", "=SERIESSUM(0,0,1,A1)"] {
        assert_err(&wb, f, ErrKind::Num);
    }
    assert_err(&wb, "=SERIESSUM(2,1,1,{TRUE,4})", ErrKind::Value);
    assert_err(&wb, "=SERIESSUM(2,1,1,B1:B3)", ErrKind::Value);
    assert_err(&wb, "=SERIESSUM(0,0,1,{1,#N/A})", ErrKind::Num);
    assert_err(&wb, "=SERIESSUM(0,0,1,{#N/A,1})", ErrKind::Na);
    assert_num_near(&wb, "=SERIESSUM(2,1,1,A1:A3)", 6.0, 0.0);
    assert_num_near(&wb, "=SERIESSUM(2,1,1,B2)", 6.0, 0.0);
    assert_num_near(&wb, "=SERIESSUM(0,0,1,C1:C3)", 0.0, 0.0);
    assert_num_near(&wb, "=SERIESSUM(0,1,0,{1,2})", 0.0, 0.0);
    assert_num_near(&wb, "=SERIESSUM(2,1,1,{1,2;3,4})", 98.0, 0.0);
}

#[test]
fn address_r1c1_accepts_signed_relative_offsets() {
    let wb = Workbook::new_blank();
    for (expr, expected) in [
        ("=ADDRESS(0,0,4,FALSE)", "RC"),
        ("=ADDRESS(3,-2,2,FALSE)", "R3C[-2]"),
        ("=ADDRESS(-2,3,3,FALSE)", "R[-2]C3"),
        ("=ADDRESS(-0.1,-1.1,4,FALSE)", "R[-1]C[-2]"),
        ("=ADDRESS(-1048575,16383,4,FALSE)", "R[-1048575]C[16383]"),
        ("=ADDRESS(1048576,16384,1,FALSE)", "R1048576C16384"),
    ] {
        assert_text(&wb, expr, expected);
    }
    assert_err(&wb, "=ADDRESS(1,1,10,TRUE,NA())", ErrKind::Na);
    assert_err(&wb, "=ADDRESS(-1048575.4,1,3,FALSE)", ErrKind::Value);
    for expr in ["=ADDRESS(0,1,2,FALSE)", "=ADDRESS(2,-1,3,FALSE)", "=ADDRESS(0,0,4,TRUE)",
                 "=ADDRESS(-1048576,0,4,FALSE)", "=ADDRESS(1,16384,4,FALSE)"] {
        assert_err(&wb, expr, ErrKind::Value);
    }
}

#[test]
fn strict_text_and_url_escaping() {
    let wb = Workbook::new_blank();
    assert_text(&wb, r#"=VALUETOTEXT("a""b",1)"#, r#""a""b""#);
    assert_text(&wb, r#"=VALUETOTEXT("a""b",0)"#, r#"a"b"#);
    assert_text(&wb, r#"=ARRAYTOTEXT({"a""b",3},1)"#, r#"{"a""b",3}"#);
    assert_text(&wb, r#"=ENCODEURL("~-_. 中")"#, "%7E-_.%20%E4%B8%AD");
}

#[test]
fn binomial_inverse_resolves_adjacent_representable_quantiles() {
    let wb = Workbook::new_blank();
    for name in ["BINOM.INV", "CRITBINOM"] {
        for n in [21, 29, 101, 255, 257, 1025] {
            // At the center of an odd symmetric distribution, the lower
            // half of the outcomes has mass exactly 1/2 by symmetry.
            for (alpha, k) in [("0.5-2^-54", n / 2), ("0.5", n / 2), ("0.5+2^-53", n / 2 + 1)] {
                assert_num_near(&wb, &format!("={name}({n},0.5,{alpha})"), k as f64, 0.0);
            }
        }
    }
}

#[test]
fn normal_quantiles_preserve_tail_and_center_precision() {
    let wb = Workbook::new_blank();
    assert_num_near(&wb, "=NORM.S.INV(0.975)", 1.959963984540054, 2e-14);
    for (p, expected) in [
        (1e-300, -37.0470962993612),
        (f64::from_bits(1), -38.46740561714434),
        (f64::from_bits(1.0f64.to_bits() - 1), 8.209536151601387),
    ] {
        assert!((sheetcore::formula::dist::norm_inv(p) - expected).abs() < 2e-14);
    }
    for k in [2, 15, 50] {
        let p = 2.0f64.powi(-k);
        assert_eq!(sheetcore::formula::dist::norm_inv(p), -sheetcore::formula::dist::norm_inv(1.0 - p));
    }
}
