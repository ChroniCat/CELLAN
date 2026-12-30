#![cfg(test)]

use super::*;
fn contains(shape: &egui::Shape, needle: &str) -> bool {
    match shape {
        egui::Shape::Text(t) => t.galley.text().contains(needle),
        egui::Shape::Vec(v) => v.iter().any(|s| contains(s, needle)),
        _ => false,
    }
}
fn backup_button(shape: &egui::Shape) -> Option<egui::Pos2> {
    match shape {
        egui::Shape::Text(t) if t.galley.text() == "备份中心" => {
            Some(t.pos + t.galley.size() * 0.5)
        }
        egui::Shape::Vec(children) => children.iter().find_map(backup_button),
        _ => None,
    }
}

#[test]
fn history_sidebar_explains_actual_autosave_and_manual_routing() {
    let env = crate::test_env::TestEnv::new("history-routes");
    let mut a = crate::document_tests::app();
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    a.workspace.has_open_workbook = true;
    a.open_version_history_sidebar(&ctx, &env.path("ledger.xlsx"));
    for (enabled, backup, label) in [
        (true, true, "32 MiB"),
        (true, false, "5 分钟"),
        (false, false, "已关闭"),
    ] {
        a.app.prefs.local_history = enabled;
        a.app.prefs.backup_enabled = backup;
        a.app.prefs.backup_on_save = backup;
        let run = |a: &mut SheetApp, events| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100., 840.),
                    )),
                    ..Default::default()
                },
                |ctx| a.draw_version_history_sidebar(ctx),
            )
        };
        for _ in 0..3 {
            let _ = run(&mut a, vec![]);
        }
        let out = run(&mut a, vec![]);
        for needle in [label, "备份中心"] {
            assert!(
                out.shapes.iter().any(|s| contains(&s.shape, needle)),
                "{needle}"
            );
        }

        if !enabled {
            let pos = out
                .shapes
                .iter()
                .find_map(|s| backup_button(&s.shape))
                .unwrap();
            assert!(!a.app.backup_center.open);
            for pressed in [true, false] {
                let _ = run(
                    &mut a,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(a.app.backup_center.open);
            assert_eq!(
                a.app.backup_center.ui_state.active_tab,
                crate::backup_center::types::BackupCenterTab::CurrentDoc
            );
        }
    }
}
