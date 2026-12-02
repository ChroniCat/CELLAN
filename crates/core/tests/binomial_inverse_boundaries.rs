use sheetcore::formula::{FValue, eval_formula};
use sheetcore::{Cell, Value, Workbook};

fn check(n: u32, p: f64, alpha: f64, expected: u32) {
    let mut book = Workbook::new_blank();
    for (column, value) in [p, alpha].into_iter().enumerate() {
        book.sheets[0].set(
            0,
            column as u32,
            Cell {
                value: Value::Number(value),
                formula: None,
            },
        );
    }
    for name in ["BINOM.INV", "CRITBINOM"] {
        let formula = format!("={name}({n},A1,B1)");
        match eval_formula(&book, 0, &formula) {
            FValue::Number(value) => assert_eq!(
                value,
                f64::from(expected),
                "{formula}, p={p}, alpha={alpha:?}"
            ),
            value => panic!("{formula} returned {}", value.display()),
        }
    }
}

#[test]
fn quantile_compares_the_cdf_with_adjacent_representable_probabilities() {
    // Each fraction is the exact sum of the first k+1 binomial masses.
    for (n, p, k, cdf) in [
        (3, 0.25, 1, 27.0 / 32.0),
        (4, 0.375, 1, 2125.0 / 4096.0),
        (5, 0.9375, 3, 9019.0 / 262144.0),
        (6, 0.5, 3, 21.0 / 32.0),
        (7, 0.625, 3, 127413.0 / 524288.0),
    ] {
        let bits = f64::to_bits(cdf);
        check(n, p, f64::from_bits(bits - 1), k);
        check(n, p, cdf, k);
        check(n, p, f64::from_bits(bits + 1), k + 1);
    }
}

#[test]
fn odd_symmetric_median_separates_neighbors_and_preserves_calibrated_ties() {
    let bits = 0.5f64.to_bits();
    for n in [1, 3, 5, 7, 11, 13, 255, 1025] {
        check(n, 0.5, f64::from_bits(bits - 1), n / 2);
        check(n, 0.5, f64::from_bits(bits + 1), n / 2 + 1);
    }
    check(5, 0.5, 0.5, 3);
    check(4, 0.5, 1.0 / 16.0, 1);
}

#[test]
fn zero_success_endpoint_distinguishes_rounded_and_actual_ties() {
    check(3, 0.25, 27.0 / 64.0, 0);
    check(3, 0.5, 1.0 / 8.0, 0);
    // P(X=0) = 15^11 / 16^11 is exact in binary64. The usual
    // exp(n*log1p(-p)) evaluation rounds down to its predecessor.
    let endpoint = 15f64.powi(11) / 16f64.powi(11);
    check(11, 1.0 / 16.0, f64::from_bits(endpoint.to_bits() - 1), 0);
}
