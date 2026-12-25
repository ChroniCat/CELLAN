//! Regression tests for all 14 OCR formula function library defects (`C3`, `H29–H34`, `M21–M27`).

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
fn ocr_c3_yield_long_term_and_negative_yield_bonds() {
    let wb = Workbook::new_blank();

    // Exact audit repros: 30y semi-annual (n=60) and 12y quarterly (n=48) par bonds.
    assert_num_near(
        &wb,
        "=YIELD(DATE(2024,1,1), DATE(2054,1,1), 0.05, 100, 100, 2, 0)",
        0.05,
        1e-12,
    );
    assert_num_near(
        &wb,
        "=YIELD(DATE(2024,1,1), DATE(2036,1,1), 0.05, 100, 100, 4, 0)",
        0.05,
        1e-12,
    );

    // 50y semi-annual (n=100) and 100y annual (n=100) non-par round-trips against PRICE.
    for (mat, rate, yld, freq, basis) in [
        ("DATE(2074,1,1)", 0.045, 0.0625, 2, 0),
        ("DATE(2124,1,1)", 0.035, 0.048, 1, 1),
        ("DATE(2054,1,1)", 0.0, 0.055, 2, 0), // zero-coupon 30y bond
        ("DATE(2054,7,15)", 0.05, 0.031, 4, 3), // 30.5y quarterly (n=122)
    ] {
        let p = eval(
            &wb,
            &format!("=PRICE(DATE(2024,1,1), {mat}, {rate}, {yld}, 100, {freq}, {basis})"),
        )
        .to_number()
        .unwrap();
        assert_num_near(
            &wb,
            &format!("=YIELD(DATE(2024,1,1), {mat}, {rate}, {p}, 100, {freq}, {basis})"),
            yld,
            1e-10,
        );
    }

    // Negative yield on a 30y semi-annual bond (price 300 > undiscounted cash flows 250).
    let neg_y = eval(
        &wb,
        "=YIELD(DATE(2024,1,1), DATE(2054,1,1), 0.05, 300, 100, 2, 0)",
    )
    .to_number()
    .expect("negative-yield 30y bond must converge");
    assert!(neg_y < 0.0 && neg_y > -2.0, "got {neg_y}");
    // Independently verify PV(neg_y) == 300 (60 semi-annual coupons of 2.5 + 100 redemption).
    let y_semi = neg_y / 2.0;
    let pv: f64 = (1..=60).map(|k| 2.5 / (1.0 + y_semi).powi(k)).sum::<f64>()
        + 100.0 / (1.0 + y_semi).powi(60);
    assert!((pv - 300.0).abs() < 1e-8, "PV mismatch: {pv}");

    // Negative yield on a 2y semi-annual bond (4 coupons of 2.5 + 100 redemption == 120).
    let neg_short = eval(
        &wb,
        "=YIELD(DATE(2024,1,1), DATE(2026,1,1), 0.05, 120, 100, 2, 0)",
    )
    .to_number()
    .unwrap();
    assert!(neg_short < 0.0 && neg_short > -2.0, "got {neg_short}");
    let ys2 = neg_short / 2.0;
    let pv2: f64 = (1..=4).map(|k| 2.5 / (1.0 + ys2).powi(k)).sum::<f64>()
        + 100.0 / (1.0 + ys2).powi(4);
    assert!((pv2 - 120.0).abs() < 1e-10, "2y PV mismatch: {pv2} (y={neg_short})");

    // N = 1 single-period closed-form bond still works.
    assert_num_near(
        &wb,
        "=YIELD(DATE(2024,1,15), DATE(2024,6,15), 0.06, 100.3965142, 100, 2, 1)",
        0.05,
        1e-6,
    );
}

#[test]
fn ocr_h29_rate_rejects_pole_and_same_sign_cash_flows() {
    let wb = Workbook::new_blank();

    // Audit repro: same-sign cash flows with type=1 previously converged to pole -1+eps.
    assert_err(&wb, "=RATE(12, 100, 1000, 0, 1)", ErrKind::Num);
    assert_err(&wb, "=RATE(12, 100, 1000, 0, 0)", ErrKind::Num);
    assert_err(&wb, "=RATE(12, -100, -1000, 0, 1)", ErrKind::Num);
    assert_err(&wb, "=RATE(12, 0, 1000, 1000, 0)", ErrKind::Num);

    // Opposite signs, yet type=1 makes net flow at t=0 (-100) and all later flows (-200)
    // strictly negative so no real root exists in (-1, +inf).
    assert_err(&wb, "=RATE(12, -200, 100, 0, 1)", ErrKind::Num);

    // Valid opposite-sign cases still solve accurately.
    assert_num_near(&wb, "=RATE(12, -100, 1000, 0, 0)", 0.02922854079, 1e-8);
    assert_num_near(&wb, "=RATE(12, -100, 1000, 0, 1)", 0.03503152786, 1e-8);
    // Legitimate deep negative rate (-0.894875...) is still accepted.
    let neg_r = eval(&wb, "=RATE(2, -10, 1000, 0, 0)").to_number().unwrap();
    let expected_neg = (10.0 + (100.0f64 + 40_000.0).sqrt()) / 2000.0 - 1.0;
    assert!((neg_r - expected_neg).abs() < 1e-10, "{neg_r} vs {expected_neg}");
    // Legitimate high positive rate with type=0 when pv=100, pmt=-200 (root near 2.0).
    let hi_r = eval(&wb, "=RATE(12, -200, 100, 0, 0, 2.0)").to_number().unwrap();
    assert!(hi_r > 1.99 && hi_r < 2.01, "got {hi_r}");
    // Same high guess on type=1 still has no root and returns #NUM!.
    assert_err(&wb, "=RATE(12, -200, 100, 0, 1, 2.0)", ErrKind::Num);
}

#[test]
fn ocr_h30_oddlprice_and_oddlyield_basis_2_and_3() {
    let wb = Workbook::new_blank();

    // Exact audit repro: Actual/360 (basis=2) vs Actual/Actual (basis=1) vs Actual/365 (basis=3).
    assert_num_near(
        &wb,
        "=ODDLPRICE(DATE(2024,3,15), DATE(2024,5,15), DATE(2024,1,15), 0.05, 0.06, 100, 2, 2)",
        99.8238739482,
        1e-8,
    );
    assert_num_near(
        &wb,
        "=ODDLPRICE(DATE(2024,3,15), DATE(2024,5,15), DATE(2024,1,15), 0.05, 0.06, 100, 2, 1)",
        99.8258812971,
        1e-8,
    );
    // basis=3 uses NL = 365/2 = 182.5: full=121/182.5, accrued=60/182.5, rem=61/182.5
    let expected_b3 = (100.0 + 2.5 * 121.0 / 182.5) / (1.0 + 0.03 * 61.0 / 182.5)
        - 2.5 * 60.0 / 182.5;
    assert_num_near(
        &wb,
        "=ODDLPRICE(DATE(2024,3,15), DATE(2024,5,15), DATE(2024,1,15), 0.05, 0.06, 100, 2, 3)",
        expected_b3,
        1e-10,
    );

    // Round-trip ODDLYIELD(ODDLPRICE) == 0.06 for all 5 bases (single and multi quasi-period).
    for maturity in ["DATE(2024,5,15)", "DATE(2025,2,15)"] {
        let mut prices = Vec::new();
        for basis in 0..=4 {
            let p = eval(
                &wb,
                &format!(
                    "=ODDLPRICE(DATE(2024,3,15), {maturity}, DATE(2024,1,15), 0.05, 0.06, 100, 2, {basis})"
                ),
            )
            .to_number()
            .unwrap();
            prices.push(p);
            assert_num_near(
                &wb,
                &format!(
                    "=ODDLYIELD(DATE(2024,3,15), {maturity}, DATE(2024,1,15), 0.05, {p}, 100, 2, {basis})"
                ),
                0.06,
                1e-10,
            );
        }
        // basis 1, 2, 3 must all be distinct on 2024 leap-year period (182 vs 180 vs 182.5).
        assert!((prices[1] - prices[2]).abs() > 1e-4, "{prices:?}");
        assert!((prices[1] - prices[3]).abs() > 1e-4, "{prices:?}");
        assert!((prices[2] - prices[3]).abs() > 1e-4, "{prices:?}");
    }
}

#[test]
fn ocr_h31_forecast_ets_alignment_and_missing_year() {
    let mut wb = Workbook::new_blank();

    // A1:A5 = [1, 2, 3, 4, 5], B1:B5 = [10, <blank>, 30, 40, 50]
    for r in 0..5u32 {
        set_num(&mut wb, r, 0, (r + 1) as f64);
    }
    set_num(&mut wb, 0, 1, 10.0);
    // B2 intentionally left blank!
    set_num(&mut wb, 2, 1, 30.0);
    set_num(&mut wb, 3, 1, 40.0);
    set_num(&mut wb, 4, 1, 50.0);

    // data_completion=1 interpolates B2=20 -> exact linear trend predicts 60 at t=6.
    assert_num_near(&wb, "=FORECAST.ETS(6, B1:B5, A1:A5, 0, 1)", 60.0, 1e-8);
    // data_completion=0 fills B2=0 -> matches explicit 0 array.
    let zero_fill_ref = eval(&wb, "=FORECAST.ETS(6, {10,0,30,40,50}, {1,2,3,4,5}, 0)")
        .to_number()
        .unwrap();
    assert_num_near(&wb, "=FORECAST.ETS(6, B1:B5, A1:A5, 0, 0)", zero_fill_ref, 1e-8);

    // Mismatched blanks (blank value in row 2, blank timeline in row 4) must error, NOT mispair!
    let mut wb_mis = Workbook::new_blank();
    set_num(&mut wb_mis, 0, 0, 1.0);
    set_num(&mut wb_mis, 1, 0, 2.0);
    set_num(&mut wb_mis, 2, 0, 3.0);
    // A4 blank!
    set_num(&mut wb_mis, 4, 0, 5.0);
    set_num(&mut wb_mis, 0, 1, 10.0);
    // B2 blank!
    set_num(&mut wb_mis, 2, 1, 30.0);
    set_num(&mut wb_mis, 3, 1, 40.0);
    set_num(&mut wb_mis, 4, 1, 50.0);
    assert_err(&wb_mis, "=FORECAST.ETS(6, B1:B5, A1:A5, 0, 1)", ErrKind::Value);

    // Text / bool / error validation and shape mismatch.
    let mut wb_bad = Workbook::new_blank();
    for r in 0..4u32 {
        set_num(&mut wb_bad, r, 0, (r + 1) as f64);
        set_num(&mut wb_bad, r, 1, (r + 1) as f64 * 10.0);
    }
    set_text(&mut wb_bad, 1, 1, "bad");
    assert_err(&wb_bad, "=FORECAST.ETS(5, B1:B4, A1:A4, 0)", ErrKind::Value);
    set_bool(&mut wb_bad, 1, 1, true);
    assert_err(&wb_bad, "=FORECAST.ETS(5, B1:B4, A1:A4, 0)", ErrKind::Value);
    set_err(&mut wb_bad, 1, 1, ErrKind::Div0);
    assert_err(&wb_bad, "=FORECAST.ETS(5, B1:B4, A1:A4, 0)", ErrKind::Div0);
    // Mismatched shapes (4x1 vs 1x4, 4x1 vs 3x1) -> #N/A.
    assert_err(&wb_bad, "=FORECAST.ETS(5, A1:A4, {1,2,3,4}, 0)", ErrKind::Na);
    assert_err(&wb_bad, "=FORECAST.ETS(5, A1:A4, A1:A3, 0)", ErrKind::Na);

    // Annual timeline missing 2023 must NOT skip ets_complete_grid!
    // Years: 2020, 2021, 2022, [2023 missing], 2024, 2025 with values 10, 20, 30, [40], 50, 60.
    let mut wb_yr = Workbook::new_blank();
    let years = [
        (2020, 10.0),
        (2021, 20.0),
        (2022, 30.0),
        (2024, 50.0),
        (2025, 60.0),
    ];
    for (i, &(y, v)) in years.iter().enumerate() {
        let s = formula::date_to_serial_in(sheetcore::model::DateSystem::D1900, y, 1, 1).unwrap();
        set_num(&mut wb_yr, i as u32, 0, s);
        set_num(&mut wb_yr, i as u32, 1, v);
    }
    let target_2026 =
        formula::date_to_serial_in(sheetcore::model::DateSystem::D1900, 2026, 1, 1).unwrap();
    // With interpolation (completion=1), 2023 is filled as 40 -> 2026 forecast is 70.0.
    assert_num_near(
        &wb_yr,
        &format!("=FORECAST.ETS({target_2026}, B1:B5, A1:A5, 0, 1)"),
        70.0,
        0.05,
    );
    // With zero completion (completion=0), 2023 is filled as 0 -> matches explicit 0-filled series.
    let zero_yr = eval(
        &wb_yr,
        &format!("=FORECAST.ETS({target_2026}, B1:B5, A1:A5, 0, 0)"),
    )
    .to_number()
    .unwrap();
    let zero_yr_ref = eval(
        &wb_yr,
        "=FORECAST.ETS(7, {10,20,30,0,50,60}, {1,2,3,4,5,6}, 0)",
    )
    .to_number()
    .unwrap();
    assert!(
        (zero_yr - zero_yr_ref).abs() < 0.05,
        "expected completion=0 to match explicit 0-filled 2023 ({zero_yr_ref}), got {zero_yr}"
    );

    // Exercise the cached `mod.rs::try_eval_ets_cached` path via `recalc_all` as well.
    wb.sheet_mut(0).set(0, 3, Cell {
        value: Value::Empty,
        formula: Some("=FORECAST.ETS(6, B1:B5, A1:A5, 0, 1)".into()),
    });
    wb.sheet_mut(0).set(1, 3, Cell {
        value: Value::Empty,
        formula: Some("=FORECAST.ETS(7, B1:B5, A1:A5, 0, 1)".into()),
    });
    formula::recalc_all(&mut wb);
    let Value::Number(d1) = wb.sheets[0].value(0, 3) else {
        panic!("expected cached ETS number in D1, got {:?}", wb.sheets[0].value(0, 3));
    };
    let Value::Number(d2) = wb.sheets[0].value(1, 3) else {
        panic!("expected cached ETS number in D2, got {:?}", wb.sheets[0].value(1, 3));
    };
    assert!((d1 - 60.0).abs() < 1e-8, "cached D1={d1}");
    assert!((d2 - 70.0).abs() < 1e-8, "cached D2={d2}");

    wb_mis.sheet_mut(0).set(0, 3, Cell {
        value: Value::Empty,
        formula: Some("=FORECAST.ETS(6, B1:B5, A1:A5, 0, 1)".into()),
    });
    formula::recalc_all(&mut wb_mis);
    assert_eq!(wb_mis.sheets[0].value(0, 3), Value::Error(ErrKind::Value));
}

#[test]
fn ocr_h32_regex_spill_direction_no_groups_and_case_validation() {
    let wb = Workbook::new_blank();

    // mode=1 spills all matches down (N×1), mode=2 spills the groups of one match to the right.
    assert_num_near(&wb, r#"=ROWS(REGEXEXTRACT("a1 b2 c3", "[a-z][0-9]", 1))"#, 3.0, 0.0);
    assert_num_near(&wb, r#"=COLUMNS(REGEXEXTRACT("a1 b2 c3", "[a-z][0-9]", 1))"#, 1.0, 0.0);
    assert_num_near(&wb, r#"=COLUMNS(REGEXEXTRACT("a1", "([a-z])([0-9])", 2))"#, 2.0, 0.0);
    let FValue::Array(arr) = eval(&wb, r#"=REGEXEXTRACT("a1 b2 c3", "[a-z][0-9]", 1)"#) else {
        panic!("expected array");
    };
    assert_eq!((arr.rows, arr.cols), (3, 1));
    assert_eq!(arr.data[0].display(), "a1");
    assert_eq!(arr.data[1].display(), "b2");
    assert_eq!(arr.data[2].display(), "c3");

    // mode=2 with no capture groups returns #N/A.
    assert_err(&wb, r#"=REGEXEXTRACT("abc", "a", 2)"#, ErrKind::Na);
    assert_err(&wb, r#"=REGEXEXTRACT("abc", "(?:a)", 2)"#, ErrKind::Na);
    // mode=2 with 1 capture group still returns the group scalar.
    assert_eq!(eval(&wb, r#"=REGEXEXTRACT("abc", "(a)", 2)"#).display(), "a");

    // case_sensitivity must be in 0..=1 across all three REGEX functions.
    for expr in [
        r#"=REGEXTEST("Hello", "hello", 2)"#,
        r#"=REGEXTEST("Hello", "hello", -1)"#,
        r#"=REGEXTEST("Hello", "hello", -0.5)"#,
        r#"=REGEXEXTRACT("Hello", "hello", 0, 2)"#,
        r#"=REGEXEXTRACT("Hello", "hello", 0, -1)"#,
        r#"=REGEXEXTRACT("Hello", "hello", -0.5, 0)"#,
        r#"=REGEXEXTRACT("Hello", "hello", 3, 0)"#,
        r#"=REGEXREPLACE("Hello", "hello", "X", 0, 2)"#,
        r#"=REGEXREPLACE("Hello", "hello", "X", 0, -1)"#,
        r#"=REGEXREPLACE("Hello", "hello", "X", 0, -0.5)"#,
    ] {
        assert_err(&wb, expr, ErrKind::Value);
    }

    // Valid case_sensitivity=0/1 still behave as expected.
    assert_eq!(eval(&wb, r#"=REGEXTEST("Hello", "hello", 0)"#), FValue::Bool(false));
    assert_eq!(eval(&wb, r#"=REGEXTEST("Hello", "hello", 1)"#), FValue::Bool(true));
    assert_eq!(eval(&wb, r#"=REGEXREPLACE("Hello", "hello", "X", 0, 1)"#).display(), "X");
}

#[test]
fn ocr_h33_distribution_and_confidence_truncate_df_and_size() {
    let wb = Workbook::new_blank();

    // Exact audit repro: CONFIDENCE.T(0.05, 10, 2.9) truncates size to 2 (df=1) -> ~89.8464.
    assert_num_near(&wb, "=CONFIDENCE.T(0.05, 10, 2.9)", 89.84643627, 1e-5);

    // Every single one of the 22 functions must match its truncated-parameter counterpart identically.
    let pairs: &[(&str, &str)] = &[
        // 6 CHISQ functions
        ("=CHISQ.DIST(3.5, 4.9, TRUE)", "=CHISQ.DIST(3.5, 4, TRUE)"),
        ("=CHISQ.DIST(3.5, 4.9, FALSE)", "=CHISQ.DIST(3.5, 4, FALSE)"),
        ("=CHISQ.DIST.RT(3.5, 4.9)", "=CHISQ.DIST.RT(3.5, 4)"),
        ("=CHIDIST(3.5, 4.9)", "=CHIDIST(3.5, 4)"),
        ("=CHISQ.INV(0.75, 4.9)", "=CHISQ.INV(0.75, 4)"),
        ("=CHISQ.INV.RT(0.25, 4.9)", "=CHISQ.INV.RT(0.25, 4)"),
        ("=CHIINV(0.25, 4.9)", "=CHIINV(0.25, 4)"),
        // 7 T functions
        ("=T.DIST(1.5, 3.9, TRUE)", "=T.DIST(1.5, 3, TRUE)"),
        ("=T.DIST(1.5, 3.9, FALSE)", "=T.DIST(1.5, 3, FALSE)"),
        ("=T.DIST.RT(1.5, 3.9)", "=T.DIST.RT(1.5, 3)"),
        ("=T.DIST.2T(1.5, 3.9)", "=T.DIST.2T(1.5, 3)"),
        ("=TDIST(1.5, 3.9, 2)", "=TDIST(1.5, 3, 2)"),
        ("=T.INV(0.9, 3.9)", "=T.INV(0.9, 3)"),
        ("=T.INV.2T(0.1, 3.9)", "=T.INV.2T(0.1, 3)"),
        ("=TINV(0.1, 3.9)", "=TINV(0.1, 3)"),
        // 6 F functions
        ("=F.DIST(2.5, 3.9, 5.9, TRUE)", "=F.DIST(2.5, 3, 5, TRUE)"),
        ("=F.DIST(2.5, 3.9, 5.9, FALSE)", "=F.DIST(2.5, 3, 5, FALSE)"),
        ("=F.DIST.RT(2.5, 3.9, 5.9)", "=F.DIST.RT(2.5, 3, 5)"),
        ("=FDIST(2.5, 3.9, 5.9)", "=FDIST(2.5, 3, 5)"),
        ("=F.INV(0.8, 3.9, 5.9)", "=F.INV(0.8, 3, 5)"),
        ("=F.INV.RT(0.2, 3.9, 5.9)", "=F.INV.RT(0.2, 3, 5)"),
        ("=FINV(0.2, 3.9, 5.9)", "=FINV(0.2, 3, 5)"),
        // 3 CONFIDENCE functions
        ("=CONFIDENCE.NORM(0.05, 10, 4.9)", "=CONFIDENCE.NORM(0.05, 10, 4)"),
        ("=CONFIDENCE(0.05, 10, 4.9)", "=CONFIDENCE(0.05, 10, 4)"),
        ("=CONFIDENCE.T(0.05, 10, 2.9)", "=CONFIDENCE.T(0.05, 10, 2)"),
    ];
    for &(frac_expr, int_expr) in pairs {
        let a = eval(&wb, frac_expr).to_number().unwrap_or_else(|e| panic!("{frac_expr}: {e:?}"));
        let b = eval(&wb, int_expr).to_number().unwrap_or_else(|e| panic!("{int_expr}: {e:?}"));
        assert!(
            (a - b).abs() <= 1e-12 * b.abs().max(1.0),
            "{frac_expr} ({a}) != {int_expr} ({b})"
        );
    }

    // Sub-domain values after truncation return #NUM!.
    assert_err(&wb, "=CHISQ.DIST(1, 0.9, TRUE)", ErrKind::Num);
    assert_err(&wb, "=T.DIST(1, 0.9, TRUE)", ErrKind::Num);
    assert_err(&wb, "=F.DIST(1, 0.9, 2, TRUE)", ErrKind::Num);
    assert_err(&wb, "=CONFIDENCE.NORM(0.05, 10, 0.9)", ErrKind::Num);
    assert_err(&wb, "=CONFIDENCE.T(0.05, 10, 1.9)", ErrKind::Num);
}

#[test]
fn ocr_h34_minifs_maxifs_averageifs_array_criteria_broadcast() {
    let wb = Workbook::new_blank();

    // Array literals exercise extra.rs fallback directly (bypassing range fast paths).
    let FValue::Array(avg) = eval(&wb, r#"=AVERAGEIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"})"#) else {
        panic!("expected array from AVERAGEIFS");
    };
    assert_eq!((avg.rows, avg.cols), (1, 2));
    assert_eq!(avg.get(0, 0), FValue::Number(15.0));
    assert_eq!(avg.get(0, 1), FValue::Number(35.0));

    let FValue::Array(min_arr) = eval(&wb, r#"=MINIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"})"#) else {
        panic!("expected array from MINIFS");
    };
    assert_eq!((min_arr.rows, min_arr.cols), (1, 2));
    assert_eq!(min_arr.get(0, 0), FValue::Number(10.0));
    assert_eq!(min_arr.get(0, 1), FValue::Number(30.0));

    let FValue::Array(max_arr) = eval(&wb, r#"=MAXIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"})"#) else {
        panic!("expected array from MAXIFS");
    };
    assert_eq!((max_arr.rows, max_arr.cols), (1, 2));
    assert_eq!(max_arr.get(0, 0), FValue::Number(20.0));
    assert_eq!(max_arr.get(0, 1), FValue::Number(40.0));

    // 2D cross-broadcasting (1×2 criteria × 2×1 criteria -> 2×2 output), including no-match cells.
    let FValue::Array(avg2d) = eval(
        &wb,
        r#"=AVERAGEIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"}, {10;20;30;40}, {">15";">25"})"#,
    ) else {
        panic!("expected 2D array from AVERAGEIFS");
    };
    assert_eq!((avg2d.rows, avg2d.cols), (2, 2));
    assert_eq!(avg2d.get(0, 0), FValue::Number(20.0));
    assert_eq!(avg2d.get(0, 1), FValue::Number(35.0));
    assert_eq!(avg2d.get(1, 0), FValue::Error(ErrKind::Div0));
    assert_eq!(avg2d.get(1, 1), FValue::Number(35.0));

    let FValue::Array(min2d) = eval(
        &wb,
        r#"=MINIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"}, {10;20;30;40}, {">15";">25"})"#,
    ) else {
        panic!("expected 2D array from MINIFS");
    };
    assert_eq!((min2d.rows, min2d.cols), (2, 2));
    assert_eq!(min2d.get(0, 0), FValue::Number(20.0));
    assert_eq!(min2d.get(0, 1), FValue::Number(30.0));
    assert_eq!(min2d.get(1, 0), FValue::Number(0.0));
    assert_eq!(min2d.get(1, 1), FValue::Number(30.0));

    // Mismatched 1D criteria lengths pad OOB with #N/A.
    let FValue::Array(pad) = eval(
        &wb,
        r#"=MAXIFS({10;20;30;40}, {"A";"A";"B";"B"}, {"A","B"}, {10;20;30;40}, {">0",">0",">0"})"#,
    ) else {
        panic!("expected padded array");
    };
    assert_eq!((pad.rows, pad.cols), (1, 3));
    assert_eq!(pad.get(0, 0), FValue::Number(20.0));
    assert_eq!(pad.get(0, 1), FValue::Number(40.0));
    assert_eq!(pad.get(0, 2), FValue::Error(ErrKind::Na));
}

#[test]
fn ocr_m21_i64_to_i32_narrowing_effect_nominal_and_bond_basis() {
    let wb = Workbook::new_blank();

    // EFFECT & NOMINAL with n > i32::MAX must not wrap i64 -> i32.
    let cont_eff = 0.1_f64.exp_m1();
    assert_num_near(&wb, "=EFFECT(0.1, 3000000000)", cont_eff, 1e-8);
    assert_num_near(&wb, "=EFFECT(0.1, 4294967296)", cont_eff, 1e-8);
    assert_num_near(&wb, "=NOMINAL(0.1, 3000000000)", 0.1_f64.ln_1p(), 1e-8);
    assert_num_near(&wb, "=NOMINAL(0.1, 4294967296)", 0.1_f64.ln_1p(), 1e-8);
    assert_num_near(&wb, "=EFFECT(0.05, 12)", 0.05116189788, 1e-9);
    assert_err(&wb, "=EFFECT(0.1, 0.9)", ErrKind::Num);
    assert_err(&wb, "=EFFECT(0.1, -0.5)", ErrKind::Num);

    // basis = 2^32 (4294967296) and basis = -0.5 must return #NUM! across all bond/date-basis functions.
    for bad_basis in ["4294967296", "-0.5"] {
        for expr in [
            format!("=COUPDAYS(DATE(2024,1,15), DATE(2025,1,15), 2, {bad_basis})"),
            format!("=PRICE(DATE(2024,1,15), DATE(2025,1,15), 0.05, 0.05, 100, 2, {bad_basis})"),
            format!("=YIELD(DATE(2024,1,15), DATE(2025,1,15), 0.05, 100, 100, 2, {bad_basis})"),
            format!("=DURATION(DATE(2024,1,15), DATE(2025,1,15), 0.05, 0.05, 2, {bad_basis})"),
            format!("=MDURATION(DATE(2024,1,15), DATE(2025,1,15), 0.05, 0.05, 2, {bad_basis})"),
            format!("=ACCRINT(DATE(2024,1,1), DATE(2024,7,1), DATE(2024,3,1), 0.05, 1000, 2, {bad_basis})"),
            format!("=ACCRINTM(DATE(2024,1,1), DATE(2024,7,1), 0.05, 1000, {bad_basis})"),
            format!("=DISC(DATE(2024,1,15), DATE(2024,7,15), 98, 100, {bad_basis})"),
            format!("=PRICEMAT(DATE(2024,3,15), DATE(2024,7,15), DATE(2024,1,15), 0.05, 0.05, {bad_basis})"),
            format!("=ODDLPRICE(DATE(2024,3,15), DATE(2024,5,15), DATE(2024,1,15), 0.05, 0.06, 100, 2, {bad_basis})"),
            format!("=AMORLINC(2400, DATE(2024,1,1), DATE(2024,12,31), 300, 1, 0.15, {bad_basis})"),
            format!("=YEARFRAC(DATE(2024,1,1), DATE(2024,7,1), {bad_basis})"),
        ] {
            assert_err(&wb, &expr, ErrKind::Num);
        }
    }
}

#[test]
fn ocr_m22_edate_and_eomonth_checked_arithmetic_and_year_overflow() {
    let wb = Workbook::new_blank();

    // 51539607552 == 12 * 2^32 previously wrapped year back to 2024.
    assert_err(&wb, "=EDATE(DATE(2024,1,1), 51539607552)", ErrKind::Num);
    assert_err(&wb, "=EOMONTH(DATE(2024,1,1), 51539607552)", ErrKind::Num);
    // 1E19 previously overflowed i64 addition (panic in debug builds).
    assert_err(&wb, "=EDATE(DATE(2024,1,1), 1E19)", ErrKind::Num);
    assert_err(&wb, "=EOMONTH(DATE(2024,1,1), 1E19)", ErrKind::Num);
    assert_err(&wb, "=EDATE(DATE(2024,1,1), -1E19)", ErrKind::Num);
    assert_err(&wb, "=EOMONTH(DATE(2024,1,1), -1E19)", ErrKind::Num);

    // Normal calls and negative-fraction truncation toward 0 still work.
    assert_eq!(eval(&wb, "=EDATE(DATE(2024,1,15), 2)"), eval(&wb, "=DATE(2024,3,15)"));
    assert_eq!(eval(&wb, "=EDATE(DATE(2024,1,15), -0.5)"), eval(&wb, "=DATE(2024,1,15)"));
    assert_eq!(eval(&wb, "=EOMONTH(DATE(2024,1,15), 1)"), eval(&wb, "=DATE(2024,2,29)"));
}

#[test]
fn ocr_m23_pre_trunc_domain_validation_and_large_integer_args() {
    let wb = Workbook::new_blank();

    // Pre-truncation negative checks (must NOT truncate -0.5 -> 0 and accept!).
    for expr in [
        "=FACT(-0.5)",
        "=COMBIN(-0.5, 0)",
        "=COMBIN(5, -0.5)",
        "=COMBINA(-0.5, 0)",
        "=COMBINA(5, -0.5)",
        "=PERMUT(-0.5, 0)",
        "=PERMUT(5, -0.5)",
        "=PERMUTATIONA(-0.5, 0)",
        "=PERMUTATIONA(5, -0.5)",
        "=FACTDOUBLE(-1.5)",
        "=DATE(-0.5, 1, 1)",
        "=QUARTILE.INC({10,20,30}, -0.5)",
        "=QUARTILE.INC({10,20,30}, 5)",
        "=DOLLARDE(1.02, -0.5)",
        "=DOLLARFR(1.125, -0.5)",
        "=BINOM.DIST.RANGE(-0.5, 0.5, 0)",
        "=BINOM.DIST.RANGE(10, 0.5, -0.5, 5)",
        "=AMORLINC(2400, DATE(2024,1,1), DATE(2024,12,31), 300, -0.5, 0.15, 0)",
    ] {
        assert_err(&wb, expr, ErrKind::Num);
    }
    assert_num_near(&wb, "=QUARTILE.INC({10,20,30}, 4.5)", 30.0, 0.0);
    for expr in [
        "=ROMAN(-0.5)",
        "=ROMAN(10, -0.5)",
        "=VALUETOTEXT(1, -0.5)",
        "=ARRAYTOTEXT({1,2}, -0.5)",
        "=LEFTB(\"abc\", -0.5)",
        "=RIGHTB(\"abc\", -0.5)",
        "=MIDB(\"abc\", 1, -0.5)",
        "=REPLACEB(\"abc\", 1, -0.5, \"x\")",
        "=AGGREGATE(9, -0.5, {1,2,3})",
    ] {
        assert_err(&wb, expr, ErrKind::Value);
    }

    // Large >= 2^63 arguments must NOT silently saturate to i64::MAX (9.223e18).
    assert_num_near(&wb, "=COMBIN(1E20, 1)", 1e20, 1e6);
    assert_num_near(&wb, "=COMBINA(1E20, 1)", 1e20, 1e6);
    assert_num_near(&wb, "=PERMUT(1E20, 1)", 1e20, 1e6);
    assert_num_near(&wb, "=PERMUTATIONA(1E20, 1)", 1e20, 1e6);
    assert_err(&wb, "=DATE(2024, 1E20, 1)", ErrKind::Num);
    assert_err(&wb, "=TIME(0, 0, 1E20)", ErrKind::Num);

    // Valid Excel behaviors preserved: DOLLARDE(x, 0.5) -> #DIV/0!, FACTDOUBLE(-1) -> 1, ROUND(x, -0.5) -> truncates to 0 digits.
    assert_err(&wb, "=DOLLARDE(1.02, 0.5)", ErrKind::Div0);
    assert_num_near(&wb, "=FACTDOUBLE(-1)", 1.0, 0.0);
    assert_num_near(&wb, "=ROUND(12.34, -0.5)", 12.0, 0.0);
}

#[test]
fn ocr_m24_fisherinv_large_arguments_via_tanh() {
    let wb = Workbook::new_blank();
    assert_num_near(&wb, "=FISHERINV(400)", 1.0, 0.0);
    assert_num_near(&wb, "=FISHERINV(-400)", -1.0, 0.0);
    assert_num_near(&wb, "=FISHERINV(0)", 0.0, 0.0);
    assert_num_near(&wb, "=FISHERINV(0.5493061443340549)", 0.5, 1e-12);
}

#[test]
fn ocr_m25_delta_exact_equality() {
    let wb = Workbook::new_blank();
    assert_num_near(&wb, "=DELTA(0, 1E-16)", 0.0, 0.0);
    assert_num_near(&wb, "=DELTA(1E-20, 1E-17)", 0.0, 0.0);
    assert_num_near(&wb, "=DELTA(0, 0)", 1.0, 0.0);
    assert_num_near(&wb, "=DELTA(0)", 1.0, 0.0);
    assert_num_near(&wb, "=DELTA(1E-20, 1E-20)", 1.0, 0.0);
}

#[test]
fn ocr_m26_chisq_test_rejects_negative_expected() {
    let wb = Workbook::new_blank();
    assert_err(&wb, "=CHISQ.TEST({10,20}, {-5,20})", ErrKind::Num);
    assert_err(&wb, "=CHITEST({10,20}, {-5,20})", ErrKind::Num);
    // Negative expected value must still return #NUM! even if overall chi sum is positive.
    assert_err(&wb, "=CHISQ.TEST({10,100}, {-5,20})", ErrKind::Num);
    // Zero expected value continues to return #DIV/0!.
    assert_err(&wb, "=CHISQ.TEST({10,20}, {0,20})", ErrKind::Div0);
    // Valid case still matches Excel.
    assert_num_near(&wb, "=CHISQ.TEST({10,20,30}, {20,20,20})", 0.00673795, 1e-6);
}

#[test]
fn ocr_m27_rri_rejects_negative_fv() {
    let wb = Workbook::new_blank();
    assert_err(&wb, "=RRI(1, 100, -100)", ErrKind::Num);
    assert_err(&wb, "=RRI(0.5, 100, -100)", ErrKind::Num);
    assert_num_near(&wb, "=RRI(10, 100, 0)", -1.0, 1e-12);
    assert_num_near(&wb, "=RRI(10, 1000, 2000)", 0.071773463, 1e-8);
}
