#![cfg(test)]

use super::*;

#[test]
fn m5p2a_540_status_statistics_keep_cents_across_chunk_boundaries() {
    let _env = crate::test_env::TestEnv::new("m5p2a-status-cents");
    for vals in [
        [1e14, 0.01, -1e14],
        [-1e14, 1e14, 0.01],
        [0.01, -1e14, 1e14],
        [0.01, 0., 0.],
    ] {
        let mut sheet = sheetcore::Sheet::new("总计");
        for (i, v) in vals.into_iter().enumerate() {
            sheet.set(
                i as u32,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(v),
                    formula: None,
                },
            );
        }
        for split in 0..3 {
            let mut acc = compute_stats_acc(&sheet, &[(0, 0, split, 0)], None);
            if split < 2 {
                acc.merge(compute_stats_acc(&sheet, &[(split + 1, 0, 2, 0)], None));
            }
            let (display, copy) = acc.stat_text(8, StatNumberSep::None);
            let (_, avg) = acc.stat_text(1, StatNumberSep::None);
            assert_eq!(
                (display, copy),
                ("0.01".into(), "0.01".into()),
                "split at {split} for {vals:?}"
            );
            assert!(
                (avg.parse::<f64>().unwrap() - 0.01 / 3.).abs() < 1e-16,
                "{avg}"
            );
        }
    }
}
