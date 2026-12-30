#![cfg(test)]
use super::*;
use crate::m5p2b_s_work as work;
use sheetcore::{Cell, Sheet, Value};

#[test]
fn m5p2b_s_1481_stationary_comparison_panel_draws_only_visible_column_choices() {
    let env = crate::test_env::TestEnv::new("s-view-reconcile");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.wb.sheets.truncate(1);
    a.wb.sheets.push(Sheet::new("Second"));
    for sh in &mut a.wb.sheets {
        for col in 0..512 {
            sh.set(
                0,
                col,
                Cell {
                    value: Value::text(format!("Field {col}")),
                    formula: None,
                },
            );
            for row in 1..4 {
                sh.set(
                    row,
                    col,
                    Cell {
                        value: Value::Number((row + col) as f64),
                        formula: None,
                    },
                );
            }
        }
    }
    a.open_data_tool("ReconcileTables");
    let mut d = a.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.reconcile.as_mut().unwrap();
    panel.settle(&a.split_view());
    let paired = panel.chosen();
    assert!(paired.len() > 500 && paired.iter().all(|(l, r)| l == r));
    a.dialogs.data.wps_data_dialog = Some(d);
    for _ in 0..3 {
        let _ = split_tests::frame(&mut a, &ctx, vec![]);
    }
    for _ in 0..3 {
        work::take();
        let _ = split_tests::frame(&mut a, &ctx, vec![]);
        let visible = work::take();
        eprintln!("paired={}, visible={visible}", paired.len());
        assert!(
            (1..=32).contains(&visible),
            "column choices created per stationary frame {visible}"
        );
        assert_eq!(
            a.dialogs
                .data
                .wps_data_dialog
                .as_ref()
                .unwrap()
                .reconcile
                .as_ref()
                .unwrap()
                .chosen(),
            paired
        );
    }
}

#[test]
fn m5p2b_s_1467_unchanged_manual_header_is_not_rescanned() {
    let env = crate::test_env::TestEnv::new("s-view-payroll");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    let sh = a.wb.sheet_mut(0);
    split_tests::fill(sh, 0, &[&["姓名", "金额"], &["甲", "10"]]);
    sh.set(
        512,
        127,
        Cell {
            value: Value::Number(99.),
            formula: None,
        },
    );
    let mut panel = payslip::PayslipPanel::new(a.wb.sheet(0).identity, (0, 0), None);
    let view = a.split_view();
    panel.refresh_source(&view);
    let initial = panel.work_counts().0;
    panel.manual_header = Some((0, 511));
    panel.refresh_source(&view);
    let once = panel.work_counts().0;
    assert_eq!(once, initial + 1);
    for _ in 0..3 {
        panel.refresh_source(&view);
    }
    assert_eq!(panel.work_counts().0, once);
    eprintln!(
        "initial={initial}, manual={once}, after 3 idle frames={}",
        panel.work_counts().0
    );
}
