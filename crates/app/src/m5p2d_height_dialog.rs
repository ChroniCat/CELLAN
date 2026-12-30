#![cfg(test)]

use crate::{
    SheetApp,
    audit_history_tests::{num, open, save},
    test_env::TestEnv,
};
use eframe::egui;
use sheetcore::{Workbook, sync::MAX_ROWS, xlsx};

#[test]
fn m5p2d_270_confirm_all_rows_save_and_reopen_the_actual_file() {
    let env = TestEnv::new("270-dialog");
    env.sc("SC_AUTO_SHARE", "0");
    let p = env.path("rows.xlsx");
    let mut w = Workbook::new_blank();
    w.sheets[0].set(0, 0, num(100.));
    xlsx::save_atomic(&p, &w).unwrap();
    let ctx = egui::Context::default();
    let mut a = open(&p, "Editor");
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.sel = (0, 0);
    a.sel_end = (MAX_ROWS - 1, 16383);
    a.ribbon_action("RowHeight", &ctx);
    assert!(a.dialogs.cell_sheet.size_dlg.is_some());
    a.dialogs.cell_sheet.size_dlg = Some((false, 40.0));
    let frame = |a: &mut SheetApp, events| {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1300., 760.),
                )),
                ..Default::default()
            },
            |ctx| a.size_dialog(ctx),
        )
    };
    for _ in 0..4 {
        let _ = frame(&mut a, vec![]);
    }
    let out = frame(&mut a, vec![]);
    let button = out
        .shapes
        .iter()
        .find_map(|v| match &v.shape {
            egui::Shape::Text(t) if matches!(t.galley.text(), "确定" | "OK") => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            _ => None,
        })
        .unwrap();
    let _ = frame(&mut a, vec![egui::Event::PointerMoved(button)]);
    for pressed in [true, false] {
        let _ = frame(
            &mut a,
            vec![
                egui::Event::PointerMoved(button),
                egui::Event::PointerButton {
                    pos: button,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    assert!(a.dialogs.cell_sheet.size_dlg.is_none() && a.wb.dirty);
    save(&mut a);
    let disk = xlsx::load(&p).unwrap();
    env.retain_xlsx("calc-270-height", &p);
    for r in [0, MAX_ROWS / 2, MAX_ROWS - 1] {
        assert_eq!(a.wb.sheet(0).rows.size(r), 40.);
        assert!((disk.sheet(0).rows.size(r) - 40.).abs() < 0.1);
    }
}
