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
fn m5p2c_1032_menu_tips_open_the_same_popups_and_y_selects_help() {
    use crate::ribbon::ui::PopupKind;
    use egui::Key;
    let _env = crate::test_env::TestEnv::new("keytip-menu-ownership");
    for (tab, keys, id) in [
        (1, vec![Key::E], "ClearMenu"),
        (2, vec![Key::S, Key::H], "InsertShapesMenu"),
        (4, vec![Key::I], "FnFinancialMenu"),
    ] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.chrome.keytips = true;
        a.chrome.keytip_tab = Some(tab);
        a.chrome.ribbon_tab = tab;
        let before = (a.undo.depth(), a.wb.dirty);
        for k in keys {
            run_keys(&mut a, &ctx, vec![key_event(k, false)]);
        }
        let pop = a.chrome.ribbon_popup.as_ref().expect(id);
        assert!(
            matches!(&pop.kind,PopupKind::Menu(menu) if menu.ctl.id==id && !menu.items.is_empty())
        );
        assert!(a.app.unhandled_action.is_none());
        assert_eq!((a.undo.depth(), a.wb.dirty), before);
        assert!(!a.chrome.keytips);
    }
    let ctx = egui::Context::default();
    let mut a = base(&ctx);
    a.chrome.keytips = true;
    a.chrome.keytip_tab = None;
    run_keys(&mut a, &ctx, vec![key_event(Key::Y, false)]);
    assert_eq!(a.chrome.keytip_tab, Some(8));
    assert_eq!(a.chrome.ribbon_tab, 8);
    assert_eq!(a.chrome.ribbon.tabs[8].id, "TabHelp");
}
