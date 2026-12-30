#![cfg(test)]

use super::*;
#[test]
fn m5p2a_l_1697_separate_duplicate_ranges_survive_confirming_the_rule_editor() {
    use egui::{Event as E, Modifiers as M, accesskit::Role};
    use sheetcore::{
        Cell, Sheet, Value,
        cf::{self, CfStats},
        xlsx,
    };
    let env = crate::test_env::TestEnv::new("qvmanagercf");
    let check = |sh: &Sheet, range: &[(u32, u32)], refresh: bool| {
        let mut stats = CfStats::default();
        if refresh {
            cf::refresh_stats(sh, &mut stats);
        }
        range
            .iter()
            .map(|&(r, c)| {
                cf::overlay_at(&sh.cf, &stats, sh, r, c, |_, _, _| false)
                    .fill
                    .is_some()
            })
            .collect::<Vec<_>>()
    };
    for mode in ["separate", "joint"] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut a = wps_app(&ctx);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.workspace.has_open_workbook = true;
        for (r, c, s) in [(0, 0, "甲"), (0, 1, "甲"), (1, 0, "乙"), (1, 1, "丙")] {
            a.wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Text(s.into()),
                    formula: None,
                },
            );
        }
        if mode == "separate" {
            for c in 0..2 {
                a.sel = (0, c);
                a.sel_end = (1, c);
                a.highlight_duplicates();
            }
        } else {
            a.sel = (0, 0);
            a.sel_end = (1, 1);
            a.highlight_duplicates();
        }
        let cells = &[(0, 0), (0, 1), (1, 0), (1, 1)];
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1010., 700.));
        let act = |a: &mut SheetApp, f: fn(&mut SheetApp, &egui::Context), name: &str| {
            for _ in 0..4 {
                let _ = compact_dialog_frame(a, &ctx, f, screen, vec![]);
            }
            let o = compact_dialog_frame(a, &ctx, f, screen, vec![]);
            let pos = dialog_control(&o, Role::Button, name).center();
            let _ = compact_dialog_frame(a, &ctx, f, screen, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = compact_dialog_frame(
                    a,
                    &ctx,
                    f,
                    screen,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
            let _ = compact_dialog_frame(a, &ctx, f, screen, vec![]);
        };
        let before = check(a.wb.sheet(0), cells, true);
        let depth = a.undo.depth();
        assert_eq!(before, vec![mode == "joint", mode == "joint", false, false]);
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.dialogs.cell_sheet.cf_mgr = true;
        crate::data_dialogs_ui::set_cf_manager_selected(&ctx, a.wb.sheet(0).identity, Some((0, 0)));
        act(&mut a, SheetApp::cf_manager, "编辑");
        assert!(a.dialogs.cell_sheet.cf_rule_dlg.is_some());
        act(&mut a, SheetApp::draw_cf_rule_dlg, "确定");
        assert!(a.dialogs.cell_sheet.cf_rule_dlg.is_none());
        assert_eq!(check(a.wb.sheet(0), cells, true), before);
        assert_eq!(a.undo.depth(), depth);
        let p = env.path(&format!("{mode}.xlsx"));
        xlsx::save_atomic(&p, &a.wb).unwrap();
        let disk = xlsx::load(&p).unwrap();
        assert_eq!(check(disk.sheet(0), cells, true), before);
    }
}
