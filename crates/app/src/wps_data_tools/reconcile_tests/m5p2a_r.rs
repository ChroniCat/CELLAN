#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1480_key_only_matching_never_claims_equal_contents() {
    let _env = crate::test_env::TestEnv::new("qhreconcile");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };
    for mode in ["key", "other", "manual"] {
        let mut a = mk();
        a.workspace.has_open_workbook = true;
        a.wb.sheets.push(Sheet::new("Other"));
        fill(a.wb.sheet_mut(0), 0, &[&["单号", "金额"], &["1", "10"]]);
        if mode == "key" {
            fill(a.wb.sheet_mut(1), 0, &[&["单号"], &["1"]]);
        } else {
            fill(a.wb.sheet_mut(1), 0, &[&["单号", "到账额"], &["1", "50"]]);
        }
        a.open_data_tool("ReconcileTables");
        let mut d = a.dialogs.data.wps_data_dialog.take().unwrap();
        let p = d.reconcile.as_mut().unwrap();
        p.settle(&a.split_view());
        if mode == "manual" {
            p.choose(1, Some(1));
            p.settle(&a.split_view());
        }
        let chosen = p.chosen();
        let keys = p.pair.keys.clone();
        a.dialogs.data.wps_data_dialog = Some(d);
        let lines = draw(&mut a, &ctx)
            .into_iter()
            .filter(|s| {
                s.contains("一致") || s.contains("未核对") || s.contains("仅核对")
                    || s.contains("能对上")
                    || s.contains("核对的列")
                    || s.contains("内容不同")
            })
            .collect::<Vec<_>>();
        if mode != "manual" {
            assert!(chosen.is_empty());
            assert!(!keys.is_empty());
            assert!(lines.iter().all(|t| !t.contains("两张表一致")), "{lines:?}");
            assert!(
                lines
                    .iter()
                    .any(|t| t.contains("未核对") || t.contains("仅核对")),
                "{lines:?}"
            );
        } else {
            assert!(!chosen.is_empty());
        }
    }
}
