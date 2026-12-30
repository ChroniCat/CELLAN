#![cfg(test)]
use super::*;

#[test]
fn m5p2d_544_growth_uses_whole_resize_rectangle_and_keeps_trigger_value() {
    use sheetcore::{
        pivot_engine::PivotTableModel,
        pivot_multi::{PivotLayout, PivotSpec2},
        sort_filter::Filter,
        table::Table,
    };
    let _env = crate::test_env::TestEnv::new("growth-neighbours");
    for rows in [true, false] {
        for mode in ["merge", "filter", "pivot", "clear"] {
            let mut a = app();
            let sh = a.wb.sheet_mut(0);
            sh.set(0, 0, text("Code"));
            sh.set(0, 1, text("Value"));
            sh.set(2, 0, text("prior"));
            sh.tables.push(Table {
                name: "Tab1".into(),
                display: "Tab1".into(),
                range: (0, 0, 2, 1),
                header_row: true,
                columns: vec!["Code".into(), "Value".into()],
                column_ids: vec![1, 2],
                filter: Some(Box::new(Filter::new(0, 0, 2, 1))),
                ..Default::default()
            });
            let (r, c) = if rows { (3, 1) } else { (1, 2) };
            if mode == "merge" {
                sh.merges.push((r, c, r, c + 1));
            }
            if mode == "filter" {
                sh.filter = Some(Filter::new(r, c, r + 3, c + 1));
                sh.set(r, c, text("other"));
            }
            if mode == "pivot" {
                let mut p = PivotTableModel::new(
                    "PT".into(),
                    sh.name.clone(),
                    Some(sh.identity),
                    0,
                    (r, c),
                    PivotSpec2 {
                        source: (0, 6, 2, 7),
                        rows: vec![],
                        cols: vec![],
                        values: vec![],
                        filters: vec![],
                        layout: PivotLayout::default(),
                    },
                );
                p.rect = (r, c, r + 2, c + 1);
                sh.set(r, c, text("other"));
                a.wb.pivots.push(p);
            }
            let at = if rows { (3, 0) } else { (0, 2) };
            a.sel = at;
            a.sel_end = at;
            a.begin_edit(Some("new".into()));
            assert!(a.commit_edit(None), "{}", a.status);
            let after = if mode != "clear" {
                (0, 0, 2, 1)
            } else if rows {
                (0, 0, 3, 1)
            } else {
                (0, 0, 2, 2)
            };
            let check = |wb: &Workbook| {
                assert_eq!(wb.sheet(0).tables[0].range, after, "{rows}/{mode}");
                assert_eq!(wb.sheet(0).value(at.0, at.1), Value::Text("new".into()));
                if matches!(mode, "pivot" | "filter") {
                    assert_eq!(wb.sheet(0).value(r, c), Value::Text("other".into()));
                }
            };
            check(&a.wb);
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).tables[0].range, (0, 0, 2, 1));
            a.do_undo(true);
            check(&a.wb);
        }
    }
}
