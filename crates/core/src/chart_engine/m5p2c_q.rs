#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1317_histogram_scale_and_endpoints() {
    for mult in [1., 0.01, 1e-9] {
        let vals = vec![mult, 2. * mult, 3. * mult, 4. * mult];
        let bins = compute_histogram(
            &Series {
                vals,
                ..Default::default()
            },
            Some(4),
            false,
        );
        assert_eq!(
            bins.iter().map(|b| b.count).collect::<Vec<_>>(),
            vec![1, 1, 1, 1],
            "scale {mult}"
        );
        assert!((bins[3].hi - 4. * mult).abs() < mult * 1e-8);
    }
    let constant = compute_histogram(
        &Series {
            vals: vec![0.2; 8],
            ..Default::default()
        },
        None,
        false,
    );
    assert_eq!(constant.len(), 1);
    assert_eq!(constant[0].count, 8);
}

#[test]
fn m5p2c_q_1321_positive_log_domain_not_reduced_to_tick_budget() {
    for x in [
        [1e-8, 1e-7, 1e-6],
        [1., 1e12, 1e14],
        [2., 3., 4.],
        [1e-22, 1e-20, 1e-18],
    ] {
        for manual in [false, true] {
            let cfg = AxisConfig {
                log_base: Some(10.),
                min: manual.then_some(x[0]),
                max: manual.then_some(x[2]),
                ..Default::default()
            };
            let axis = compute_axis_scale(x[0], x[2], &cfg, false, 5);
            let f = x.map(|n| axis.norm(n));
            assert!(f[0] < f[1] && f[1] < f[2], "{x:?} -> {f:?}");
            assert!(axis.ticks.len() <= 13);
            if manual {
                assert_eq!((axis.min, axis.max), (x[0], x[2]));
            }
        }
    }
}

#[test]
fn m5p2c_q_1329_switch_rows_keeps_first_amount() {
    use crate::model::{Cell, Workbook};
    fn text(sh: &mut Sheet, r: u32, c: u32, v: &str) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Text(v.into()),
                formula: None,
            },
        );
    }
    fn val(sh: &mut Sheet, r: u32, c: u32, v: f64) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }
    fn table(head: bool) -> Workbook {
        let mut w = Workbook::new_blank();
        w.sheets[0].name = "First".into();
        w.sheets.push(Sheet::new("Second"));
        for (n, sh) in w.sheets.iter_mut().enumerate() {
            if head {
                for (j, txt) in ["name", "red", "green", "blue"].into_iter().enumerate() {
                    text(sh, 0, j as u32, txt);
                }
            }
            for (r, name) in ["P", "Q", "R"].into_iter().enumerate() {
                let row = head as u32 + r as u32;
                text(sh, row, 0, name);
                for col in 1..=3 {
                    val(
                        sh,
                        row,
                        col,
                        (n * 1000 + (r + 1) * 10 + (col - 1) as usize) as f64,
                    );
                }
            }
        }
        w
    }
    fn sm(w: &Workbook, k: ChartKind, r: u32, c: u32, rev: bool) -> Chart {
        build_smart_chart(
            &w.sheets[0],
            "First",
            (0, 0, r, c),
            "Demo",
            k,
            rev,
            Some(&w.styles),
            w.date_system,
        )
    }
    for head in [true, false] {
        let w = table(head);
        let r = 2 + u32::from(head);
        let mut col = sm(&w, ChartKind::Column, r, 1, false);
        let expected = vec![10., 20., 30.];
        assert_eq!(col.series[0].vals, expected);
        assert!(switch_row_column(
            &mut col,
            &w.sheets,
            0,
            Some(&w.styles),
            w.date_system
        ));
        let mut roundtrip = col.clone();
        assert!(switch_row_column(
            &mut roundtrip,
            &w.sheets,
            0,
            Some(&w.styles),
            w.date_system
        ));
        assert_eq!(roundtrip.series[0].vals, expected);
        for ch in [col, sm(&w, ChartKind::Column, r, 1, true)] {
            let amounts = ch
                .series
                .iter()
                .flat_map(|s| s.vals.iter().copied())
                .collect::<Vec<_>>();
            assert_eq!(amounts, vec![10., 20., 30.], "head={head}");
            assert_eq!(ch.series[0].cat_ref.is_empty(), !head);
        }
    }
}
