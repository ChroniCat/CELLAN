#![cfg(test)]
use super::*;
fn base(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.user_name = "测试甲".into();
    a.app.my_name = "测试甲".into();
    a.app.prefs.name_onboarded = true;
    a
}

#[test]
fn m5p2c_1189_home_b_uses_all_edges_regardless_of_split_memory() {
    let _env = crate::test_env::TestEnv::new("qckeyset_border");
    for last in ["BorderNone", "BorderBottom", "BorderOuter", "BordersAll"] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.chrome.ribbon_tab = 1;
        a.sel = (0, 0);
        a.sel_end = (1, 1);
        a.ribbon_action("BordersAll", &ctx);
        a.sel = (6, 6);
        a.sel_end = a.sel;
        a.ribbon_action(last, &ctx);
        a.sel = (0, 0);
        a.sel_end = (1, 1);
        let edges = |a: &SheetApp| {
            [(0, 0), (0, 1), (1, 0), (1, 1)].map(|(r, c)| {
                a.wb.styles
                    .get(a.wb.sheet(0).style_of(r, c))
                    .border
                    .map(|b| b.style)
            })
        };
        let before = edges(&a);
        a.chrome.keytips = true;
        a.chrome.keytip_tab = Some(1);
        run_keys(&mut a, &ctx, vec![key_event(egui::Key::B, false)]);
        assert!(before.iter().flatten().all(|&edge| edge != 0));
        assert_eq!(edges(&a), before, "last={last}");
        assert_eq!(a.clipboard.last_border_action, "BordersAll");
        assert!(!a.chrome.keytips);
        a.ribbon_action("BorderNone", &ctx);
        assert!(edges(&a).iter().flatten().all(|&edge| edge == 0));
        a.chrome.keytips = true;
        a.chrome.keytip_tab = Some(1);
        run_keys(&mut a, &ctx, vec![key_event(egui::Key::B, false)]);
        assert_eq!(edges(&a), before);
        assert!(a.apply_undo(false));
        assert!(edges(&a).iter().flatten().all(|&edge| edge == 0));
    }
}
