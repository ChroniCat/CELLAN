//! Products over long lists, whichever way the list is divided for the work.
use super::*;
use crate::formula::m5p1::{num, reopen, text};
use crate::{Sheet, Value, Workbook};

/// Rows 1.. hold the factors of each column; `Region` is always East.
fn report(columns: &[Vec<f64>], workers: bool) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let rows = columns[0].len() as u32;
    for (c, title) in ["Region", "First", "Second", "Third"].iter().enumerate().take(columns.len() + 1) {
        wb.sheet_mut(0).set(0, c as u32, text(title));
    }
    for r in 0..rows {
        wb.sheet_mut(0).set(r + 1, 0, text("East"));
        for (c, list) in columns.iter().enumerate() {
            wb.sheet_mut(0).set(r + 1, c as u32 + 1, num(list[r as usize]));
        }
    }
    let spec = PivotSpec2 {
        source: (0, 0, rows, columns.len() as u32),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: (1..=columns.len())
            .map(|col| ValueField {
                col: col as u32,
                agg: Agg::Product,
                label: Some(format!("P{col}")),
                show_as: ShowAs::Normal,
                base: None,
            })
            .collect(),
        filters: vec![],
        layout: Default::default(),
    };
    let mut pt = PivotTableModel::new("PT".into(), "Data".into(), None, 1, (0, 0), spec);
    pt.ensure_ext_synced();
    // While all helpers are taken, the calling thread does the whole table.
    let taken = (!workers).then(|| crate::parallel_budget::reserve_helpers(usize::MAX));
    let table = compute_table_with_styles(&wb.sheets[0], &wb.styles, &pt);
    drop(taken);
    let mut target = Sheet::new("Report");
    let mut styles = wb.styles.clone();
    write_table_styled(&mut target, &mut styles, pt.anchor, &table, &pt);
    let mut book = Workbook::new_blank();
    book.styles = styles;
    book.sheets.push(target);
    let disk = reopen(&book);
    let last = table.grid.rows.len() as u32;
    let cells = |r: u32| (1..=columns.len() as u32).map(|c| disk.sheet(1).value(r, c)).collect();
    // The header takes the first row of the report, then the only region and the total.
    (
        table.grid.rows.iter().map(|row| row[1..].to_vec()).collect(),
        (1..=last).map(cells).collect(),
    )
}

fn filled(rows: usize, head: (usize, f64), tail: &[(usize, f64)]) -> Vec<f64> {
    let mut list = vec![1.0; rows];
    list[..head.0].fill(head.1);
    let mut end = rows;
    for &(count, v) in tail.iter().rev() {
        list[end - count..end].fill(v);
        end -= count;
    }
    list
}

#[test]
fn m5p1_1620_a_product_does_not_depend_on_how_the_rows_are_divided() {
    for rows in [2_401usize, 7_679, 7_680, 7_935, 7_936, 10_000] {
        let columns = [
            filled(rows, (1000, 2.0), &[(1200, 0.5), (200, 2.0), (1, 125.0)]),
            filled(rows, (1000, 0.5), &[(1200, 2.0), (200, 0.5), (1, 125.0)]),
            filled(rows, (0, 1.0), &[(1, 125.0)]),
        ];
        for workers in [true, false] {
            let (table, disk) = report(&columns, workers);
            let want = vec![Value::Number(125.0); 3];
            assert_eq!(table, vec![want.clone(); 2], "{rows} {workers}");
            assert_eq!(disk, vec![want; 2], "{rows} {workers}");
        }
    }
}

#[test]
fn m5p1_1620_zero_sign_and_overflow_of_a_product_are_kept() {
    for rows in [2_400usize, 10_000] {
        let one = |head, tail: &[(usize, f64)]| {
            let (table, disk) = report(&[filled(rows, head, tail)], true);
            assert_eq!(table, disk);
            assert_eq!(table[0], table[1]);
            table[0][0].clone()
        };
        assert_eq!(one((1000, 2.0), &[(1000, 0.5), (1, 0.0)]), Value::Number(0.0));
        assert_eq!(one((1, 1e200), &[(1, 1e200), (1, 0.0)]), Value::Error(crate::formula::ErrKind::Num));
        assert_eq!(one((1, 0.0), &[(2, 1e200)]), Value::Number(0.0));
        assert_eq!(one((1001, -2.0), &[(1001, 0.5), (1, 3.0)]), Value::Number(-3.0));
        assert_eq!(one((1000, 2.0), &[(3, 1.0)]), Value::Number(2f64.powi(1000)));
        assert_eq!(one((1100, 2.0), &[(3, 1.0)]), Value::Error(crate::formula::ErrKind::Num));
        assert_eq!(one((1200, 2.0), &[(200, 0.5)]), Value::Number(2f64.powi(1000)));
        assert_eq!(one((1000, 0.5), &[(3, 1.0)]), Value::Number(0.5f64.powi(1000)));
        assert_eq!(one((1200, 0.5), &[(3, 1.0)]), Value::Number(0.0));
        // The exact product, up to the rounding of the four factors.
        let Value::Number(n) = one((2, 1e300), &[(1, 1e-300), (1, 1e-310)]) else { panic!() };
        assert!((n / 9.99999999999997e-11 - 1.0).abs() < 1e-15, "{n}");
        // Ordinary products keep the digits of a multiplication in sheet order.
        let list = filled(rows, (90, 1.1), &[(40, 0.7), (30, 1.3)]);
        let plain = list.iter().fold(1.0, |p, v| p * v);
        let (table, _) = report(&[list], false);
        assert_eq!(table[0][0], Value::Number(plain));
    }
}
