#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Sheet, Value};

fn seed() -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.wb.sheets[0].name = "Data".into();
    a.wb.sheets.push(Sheet::new("Report"));
    for (r, name, amount) in [
        (0, "Region", Value::text("Amount")),
        (1, "East", Value::Number(100.)),
        (2, "West", Value::Number(200.)),
    ] {
        let sh = &mut a.wb.sheets[0];
        sh.set(
            r,
            0,
            Cell {
                value: Value::text(name),
                formula: None,
            },
        );
        sh.set(
            r,
            1,
            Cell {
                value: amount,
                formula: None,
            },
        );
    }
    a
}

#[test]
fn ai_creation_refresh_and_manual_refresh_share_date_styles() {
    let env = TestEnv::new("m4x17-ai-date");
    for date in [true, false] {
        let mut a = seed();
        let style = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy/m/d".into(),
            ..Default::default()
        });
        for (r, v) in [(1, 44409.), (2, 44562.)] {
            a.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
            if date {
                a.wb.sheets[0].set_style(r, 0, style);
            }
        }
        let create =
            json!({"operation":"create","group_column":1,"value_column":2,"destination":"F1"});
        let create_plan = plan(&a, "manage_pivot", 0, (0, 0, 2, 1), &create).unwrap();
        create_plan.apply(&mut a).unwrap();
        let id = a.wb.pivots[0].id;
        assert_eq!(
            a.wb.display_cell(0, 1, 5),
            if date { "2021/8/1" } else { "44409" }
        );
        a.wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(44440.),
                formula: None,
            },
        );
        let refresh = json!({"operation":"refresh"});
        let expected = if date { "2021/9/1" } else { "44440" };
        for manual in [false, true, false] {
            if manual {
                assert!(a.recompute_pivot_by_id_checked(id, "manual", true));
            } else {
                let cmd = plan(&a, "manage_pivot", 0, (0, 5, 0, 5), &refresh).unwrap();
                cmd.apply(&mut a).unwrap();
            }
            assert_eq!(a.wb.display_cell(0, 1, 5), expected);
        }
        let path = env.path("dates.xlsx");
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().display_cell(0, 1, 5),
            expected
        );
        let stale = plan(&a, "manage_pivot", 0, (0, 5, 0, 5), &refresh).unwrap();
        a.wb.sheets[0].set_style(1, 0, if date { 0 } else { style });
        assert!(stale.apply(&mut a).is_err());
    }
}

#[test]
fn refresh_preview_and_commit_track_named_table_and_adjacent_report() {
    let env = TestEnv::new("m4x17-ai-source");
    for mode in ["name", "table", "adjacent", "gap", "removed"] {
        let mut a = seed();
        a.sheet_idx = 1;
        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            filters: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                show_as: Default::default(),
                label: None,
                base: None,
            }],
            layout: Default::default(),
        };
        let data_id = a.wb.sheets[0].identity;
        let mut p = PivotTableModel::new(
            "Sales".into(),
            "Data".into(),
            Some(data_id),
            1,
            (0, 0),
            spec.clone(),
        );
        p.options.auto_refresh = false;
        p.options.auto_expand_source = false;
        if matches!(mode, "name" | "removed") {
            a.wb.names
                .push(("Source".into(), None, "Data!$A$1:$B$3".into()));
            p.source_name = Some("Source".into());
        }
        if mode == "table" {
            let sh = &mut a.wb.sheets[0];
            sh.tables.push(sheetcore::table::Table {
                name: "SalesTable".into(),
                display: "SalesTable".into(),
                range: (0, 0, 2, 1),
                columns: vec!["Region".into(), "Amount".into()],
                column_ids: vec![1, 2],
                ..Default::default()
            });
            sh.tables_dirty = true;
            p.source_name = Some("SalesTable".into());
        }
        let id = p.id;
        a.wb.pivots.push(p);
        assert!(a.recompute_pivot_by_id_checked(id, "seed", false));
        let preview = |app: &SheetApp| {
            plan(
                app,
                "manage_pivot",
                1,
                (0, 0, 0, 0),
                &json!({"operation":"refresh"}),
            )
        };
        let old = preview(&a).unwrap();
        if mode == "table" {
            a.wb.sheets[0].tables[0].range.2 = 1;
        }
        if mode == "name" {
            a.wb.names[0].2 = "Data!$A$1:$B$2".into();
        }
        if mode == "removed" {
            a.wb.names.clear();
            assert!(old.apply(&mut a).is_err());
            assert!(preview(&a).is_err());
            assert!(!a.recompute_pivot_by_id_checked(id, "missing", true));
            assert_eq!(a.wb.pivots[0].spec.source, spec.source);
            continue;
        }
        if matches!(mode, "adjacent" | "gap") {
            let mut other = PivotTableModel::new(
                "Other".into(),
                "Data".into(),
                Some(data_id),
                0,
                (if mode == "gap" { 4 } else { 3 }, 0),
                spec,
            );
            other.options.auto_expand_source = false;
            let oid = other.id;
            a.wb.pivots.push(other);
            assert!(a.recompute_pivot_by_id_checked(oid, "seed", false));
            a.wb.pivots[0].options.auto_expand_source = true;
        } else {
            assert!(old.apply(&mut a).is_err());
        }
        let (end, amount) = if matches!(mode, "name" | "table") {
            (1, 100.)
        } else {
            (2, 300.)
        };
        let cmd = preview(&a).unwrap();
        assert!(cmd.summary().1.contains(&format!("B{}", end + 1)));
        cmd.apply(&mut a).unwrap();
        let verify = |wb: &sheetcore::Workbook| {
            let p = wb.pivots.iter().find(|p| p.name == "Sales").unwrap();
            assert_eq!(p.spec.source, (0, 0, end, 1), "{mode}");
            assert_eq!(wb.sheet(1).value(p.rect.2, p.rect.3), Value::Number(amount));
        };
        verify(&a.wb);
        let path = env.path("source.xlsx");
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        verify(&sheetcore::xlsx::load(&path).unwrap());
        assert!(a.recompute_pivot_by_id_checked(id, "manual", true));
        verify(&a.wb);
    }
}
