use super::*;

fn eval(src: &str) -> FValue {
    eval_formula(&Workbook::new_blank(), 0, src)
}

fn number(src: &str) -> f64 {
    match eval(src).scalar() {
        FValue::Number(v) => v,
        other => panic!("{src}: {other:?}"),
    }
}

fn close(src: &str, want: f64, tol: f64) {
    let got = number(src);
    assert!(
        (got - want).abs() <= tol,
        "{src}: {got:e} expected {want:e} ± {tol:e}"
    );
}

#[test]
fn m5p2a_82_binomial_endpoint_agrees_with_range_and_cdf() {
    for (n, p) in [(1e9, 1e-9_f64), (1e12, 1e-12), (8., 0.1), (10., 0.)] {
        let q0 = (n * (-p).ln_1p()).exp();
        let q1 = q0 * n * p / (1. - p);
        for src in [
            format!("=BINOM.DIST(0,{n},{p},FALSE)"),
            format!("=BINOMDIST(0,{n},{p},TRUE)"),
            format!("=BINOM.DIST.RANGE({n},{p},0)"),
        ] {
            close(&src, q0, 2e-14);
        }
        close(&format!("=BINOM.DIST(1,{n},{p},FALSE)"), q1, 2e-13);
        close(&format!("=BINOM.DIST.RANGE({n},{p},0,1)"), q0 + q1, 2e-13);
    }
    close("=BINOM.DIST(2,2,1,FALSE)", 1., 0.);
}

#[test]
fn m5p2a_91_two_tailed_f_test_is_independent_of_sample_order() {
    for name in ["F.TEST", "FTEST"] {
        for a in ["{-1;1}", "{-1.00001;1.00001}", "{-0.99999;0.99999}"] {
            let b = "{-2;0;0;0;2}";
            let ab = number(&format!("={name}({a},{b})"));
            let ba = number(&format!("={name}({b},{a})"));
            assert!(
                (ab - ba).abs() < 1e-12 && (ab - 0.7478019326001184).abs() < 2e-5,
                "{a}: {ab}, {ba}"
            );
        }
    }
}

#[test]
fn m5p2a_120_large_beta_and_f_tails_are_monotone_and_complementary() {
    for n in [1e7, 1e8] {
        let cdf = |x: f64| number(&format!("=BETA.DIST({x},{n},{n},TRUE)"));
        let values = [cdf(0.499999), cdf(0.5), cdf(0.500001)];
        assert!(
            values[0] < values[1]
                && values[1] < values[2]
                && (values[1] - 0.5).abs() < 1e-11
                && (values[0] + values[2] - 1.).abs() < 2e-9,
            "n={n}: {values:?}"
        );
        for x in [0.99999_f64, 1., 1.00001] {
            let lo = number(&format!("=F.DIST({x},{n},{n},TRUE)"));
            let hi = number(&format!("=F.DIST.RT({x},{n},{n})"));
            assert!(
                (lo + hi - 1.).abs() < 2e-9
                    && (if x == 1. {
                        (lo - 0.5).abs() < 1e-11
                    } else {
                        (lo - 0.5).signum() == (x - 1.).signum()
                    }),
                "{x}: {lo}, {hi}"
            );
        }
    }
    close("=BETA.DIST(0.5,2,3,TRUE)", 0.6875, 1e-13);
}

#[test]
fn m5p2a_142_gamma_and_chi_square_converge_on_both_sides_of_the_mean() {
    let center = 0.5001329807608725;
    close("=GAMMA.DIST(1000000,1000000,1,TRUE)", center, 2e-10);
    close(
        "=GAMMA.DIST(1000001,1000000,1,TRUE)",
        0.5005319227420675,
        2e-10,
    );
    close("=CHISQ.DIST(2000000,2000000,TRUE)", center, 2e-10);
    close("=CHISQ.DIST.RT(2000000,2000000)", 1. - center, 2e-10);
    for p in [0.01, 0.25, 0.5, 0.8, 0.99] {
        close(
            &format!("=GAMMA.DIST(GAMMA.INV({p},1000000,1),1000000,1,TRUE)"),
            p,
            1e-9,
        );
    }
    close("=GAMMA.DIST(1,1,1,TRUE)", 1. - (-1f64).exp(), 1e-14);
}

#[test]
fn m5p2a_143_tiny_quantiles_keep_relative_accuracy() {
    for (src, want) in [
        ("=BETA.INV(0.01,0.1,1)", 1e-20),
        ("=GAMMA.INV(0.01,0.1,1)", 6.0730483624079095e-21),
        ("=CHISQ.INV(1e-10,1)", 1.5707963267948968e-20),
        ("=GAMMA.INV(1e-20,1,1)", 1e-20),
        ("=BETA.INV(1e-8,0.1,1)", 1e-80),
    ] {
        close(src, want, want * 1e-10);
    }
    close("=BETA.INV(0.5,1,1)", 0.5, 1e-13);
}

#[test]
fn m5p2a_88_matrix_pivots_are_compared_on_their_own_scale() {
    for (matrix, det, r, c) in [("{1E8,0;0,1E-8}", 1., 2, 2), ("{0,1E8;1E-8,0}", -1., 1, 2)] {
        close(&format!("=MDETERM({matrix})"), det, 1e-14);
        close(&format!("=INDEX(MINVERSE({matrix}),{r},{c})"), 1e8, 1e-6);
    }
    close("=MDETERM({1e-15,0;0,1e-15})", 1e-30, 1e-44);
    close("=MDETERM({1,2;2,4})", 0., 0.);
    assert_eq!(eval("=MINVERSE({1,2;2,4})"), FValue::Error(ErrKind::Num));
}

#[test]
fn m5p2a_104_regression_on_serial_dates_is_translation_invariant() {
    for origin in [45000, 0] {
        let xs = format!("{{{origin};{};{}}}", origin + 1, origin + 2);
        close(&format!("=TREND({{1;2;3}},{xs},{})", origin + 3), 4., 1e-8);
        close(&format!("=INDEX(LINEST({{1;2;3}},{xs}),1,1)"), 1., 1e-10);
        close(
            &format!("=INDEX(LINEST({{1;2;3}},{xs}),1,2)"),
            1. - origin as f64,
            1e-7,
        );
        close(&format!("=INDEX(LOGEST({{2;4;8}},{xs}),1,1)"), 2., 1e-10);
        close(
            &format!("=GROWTH({{2;4;8}},{xs},{})", origin + 3),
            16.,
            1e-7,
        );
    }
    close(
        "=TREND({1;4;3;6},{45000,0;45001,1;45002,0;45003,1},{45004,1})",
        7.,
        1e-8,
    );
    close("=TREND({2;4;6},{1;2;3},4,FALSE)", 8., 1e-10);
    assert!(matches!(
        eval("=LINEST({1;2;3},{1;1;1})"),
        FValue::Error(ErrKind::Num)
    ));
}
