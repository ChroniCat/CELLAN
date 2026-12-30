#![cfg(test)]
use super::*;

#[test]
fn table_arrows_reapply_and_repeat_preserve_subtotals_and_undo_explicit_masks() {
    use sheetcore::{sort_filter::Filter, table::Table};
    let env = TestEnv::new("m4x-tables");
    for mode in ["enable", "disable", "reapply", "different", "control"] {
        let (mut h, mut g) = collab_pair(&env, |w| {
            let s = w.sheet_mut(0);
            s.set(0, 0, text("Code"));
            s.set(0, 1, text("Value"));
            s.set(0, 3, text("Name"));
            s.set(0, 4, text("Sum"));
            s.set(0, 6, text("Name"));
            s.set(1, 6, text("keep"));
            s.set(0, 7, formula("=SUBTOTAL(9,E2:E4)"));
            for r in 1..=3 {
                s.set(r, 0, text(if r == 2 { "skip" } else { "keep" }));
                s.set(r, 1, num(r as f64));
                s.set(
                    r,
                    3,
                    text(
                        if r == if mode == "disable" || mode == "different" {
                            3
                        } else {
                            2
                        } {
                            "skip"
                        } else {
                            "keep"
                        },
                    ),
                );
                s.set(r, 4, num(r as f64 * 10.));
            }
            let mut f = Filter::new(0, 0, 3, 1);
            f.allows
                .insert(0, ["keep".to_string()].into_iter().collect());
            s.tables.push(Table {
                name: "Tab1".into(),
                display: "Tab1".into(),
                range: (0, 0, 3, 1),
                header_row: true,
                columns: vec!["Code".into(), "Value".into()],
                column_ids: vec![1, 2],
                filter: if mode == "enable" {
                    None
                } else {
                    Some(Box::new(f))
                },
                ..Default::default()
            });
            w.refresh_table_filter_rows(0);
            sheetcore::formula::recalc_all_force(w);
        });

        h.recalc_all_and_deps_adaptive();
        g.recalc_all_and_deps_adaptive();
        if mode != "control" {
            h.apply_adv_filter_dlg(&crate::AdvFilterDlg {
                list_range: "D1:E4".into(),
                criteria_range: "G1:G2".into(),
                in_place: true,
                copy_to: String::new(),
                unique_only: false,
                msg: String::new(),
            })
            .unwrap();
            until(&mut h, &mut g, |a, b| {
                [a, b]
                    .iter()
                    .all(|peer| peer.wb.sheet(0).in_place_advanced_filter)
            });
        }
        let prev = h.undo.depth().0;
        let before = h.wb.sheet(0).hidden_rows.clone();
        // Both value-filter actions must select "keep", not the "Code" header.
        h.sel = if matches!(mode, "different" | "control") { (1, 0) } else { (0, 0) };
        h.sel_end = h.sel;
        match mode {
            "enable" => h.start_filter(),
            "disable" => {
                h.disable_filter();
            }
            "different" | "control" => h.filter_by_cell_value(),
            _ => {
                h.reapply_filter();
            }
        }
        if mode == "control" {
            assert_eq!(prev, h.undo.depth().0);
            for peer in [&h, &g] {
                let sh = peer.wb.sheet(0);
                assert_eq!(sh.hidden_rows, before);
                assert!(!sh.in_place_advanced_filter);
                assert_eq!(sh.value(0, 7), Value::Number(40.));
            }
            continue;
        }
        assert_eq!(h.undo.depth().0, prev + 1, "{mode}: {}", h.status);
        until(&mut h, &mut g, |a, b| {
            [a, b].iter().all(|p| {
                let sh = p.wb.sheet(0);
                sh.in_place_advanced_filter == (mode == "enable")
                    && sh.filter_for_range((0, 0, 3, 1)).is_some() == (mode != "disable")
                    && sh.value(0, 7) == Value::Number(if mode == "disable" { 60. } else { 40. })
            })
        });
        assert!(h.apply_undo(false));
        until(&mut h, &mut g, |a, b| {
            [a, b].iter().all(|p| {
                let sh = p.wb.sheet(0);
                sh.in_place_advanced_filter
                    && sh.hidden_rows == before
                    && sh.filter_for_range((0, 0, 3, 1)).is_some() == (mode != "enable")
                    && sh.value(0, 7)
                        == Value::Number(if mode == "different" || mode == "disable" {
                            10.
                        } else {
                            40.
                        })
            })
        });
    }
}

#[test]
fn table_growth_unions_advanced_rows_across_undo_redo_and_save() {
    use sheetcore::{sort_filter::Filter, table::Table};
    let env = crate::test_env::TestEnv::new("m4x-table-grow");
    let ctx = egui::Context::default();
    for mode in ["adv", "plain"] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let s = a.wb.sheet_mut(0);
        s.set(6, 0, text("Code"));
        s.set(6, 1, text("Value"));
        let mut f = Filter::new(6, 0, 8, 1);
        let computed = mode.starts_with("formula");
        if computed {
            s.set(7, 0, num(1.));
            s.set(8, 0, num(2.));
            s.set(7, 1, formula("=A8"));
            s.set(8, 1, formula("=A9"));
            f.allows.insert(1, ["1".to_string()].into_iter().collect());
        } else {
            s.set(7, 0, text("keep"));
            s.set(8, 0, text("keep"));
            f.allows
                .insert(0, ["keep".to_string()].into_iter().collect());
        }
        s.tables.push(Table {
            name: "Tab1".into(),
            display: "Tab1".into(),
            range: (6, 0, 8, 1),
            header_row: true,
            columns: vec!["Code".into(), "Value".into()],
            column_ids: vec![1, 2],
            filter: Some(Box::new(f)),
            ..Default::default()
        });
        s.set(0, 3, text("Tag"));
        s.set(1, 3, text("yes"));
        s.set(2, 3, text("no"));
        s.set(0, 5, text("Tag"));
        s.set(1, 5, text("yes"));
        s.set(1, 4, num(10.));
        s.set(2, 4, num(90.));
        s.set(0, 7, formula("=SUBTOTAL(9,E2:E3)"));
        s.set(
            0,
            8,
            formula(if computed {
                "=SUBTOTAL(9,B8:B10)"
            } else {
                "=SUBTOTAL(3,A8:A10)"
            }),
        );
        a.recalc_all_and_deps_adaptive();
        a.recalc_filter_hidden();
        a.recalc_all_and_deps_adaptive();
        if mode == "adv" {
            a.apply_adv_filter_dlg(&crate::AdvFilterDlg {
                list_range: "D1:D3".into(),
                criteria_range: "F1:F2".into(),
                in_place: true,
                copy_to: String::new(),
                unique_only: false,
                msg: String::new(),
            })
            .unwrap();
        }

        a.sel = (9, 0);
        a.sel_end = a.sel;
        a.begin_edit(Some("drop".into()));
        assert!(a.commit_edit(None));
        for step in ["commit", "undo", "redo"] {
            if step == "undo" {
                assert!(a.apply_undo(false));
            }
            if step == "redo" {
                assert!(a.apply_undo(true));
            }
            let sh = a.wb.sheet(0);
            assert_eq!(sh.hidden_rows.contains(&2), mode == "adv");
            assert_eq!(sh.hidden_rows.contains(&9), step != "undo");
            assert_eq!(sh.in_place_advanced_filter, mode == "adv");
            let path = env.path(&format!("{mode}-{step}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            for wb in [&a.wb, &sheetcore::xlsx::load(&path).unwrap()] {
                assert_eq!(
                    wb.sheet(0).value(0, 7),
                    Value::Number(if mode == "adv" { 10. } else { 100. }),
                    "{mode} {step}"
                );
                assert_eq!(wb.sheet(0).value(0, 8), Value::Number(2.), "{mode} {step}");
            }
        }
    }
}
