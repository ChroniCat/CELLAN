#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1210_stationary_pointer_cannot_reclaim_keyboard_choice() {
    let _env = crate::test_env::TestEnv::new("ocr-docm08");
    let _lang = _env.chinese_controls();
    for (pointer, return_pointer) in [(true, false), (false, false), (false, true)] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut m = Some(DocTabMenuState::for_tab(42, Pos2::new(100., 80.), 0));
        let snap = DocTabMenuSnapshot {
            has_path: true,
            closeable_right_count: 2,
            closeable_all_count: 3,
            can_reopen_closed: true,
            ..Default::default()
        };
        let rows = build_doc_tab_menu_rows(&snap);
        let mut run = |events: Vec<egui::Event>| {
            let mut result = None;
            let out = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400., 900.))),
                    ..Default::default()
                },
                |ctx| {
                    let (act, _) = show_doc_tab_context_menu(ctx, &mut m, &snap);
                    if act.is_some() {
                        result = act;
                    }
                },
            );
            let selected = m.as_ref().and_then(|s| rows[s.key].act);
            (out, selected, result)
        };
        for _ in 0..20 {
            let _ = run(vec![]);
        }
        let (o, _, _) = run(vec![]);
        let bound = o
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("关闭全部标签页"))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        let pos = egui::pos2(
            ((bound.x0 + bound.x1) / 2.) as f32,
            ((bound.y0 + bound.y1) / 2.) as f32,
        );
        let evt = |key, pressed| egui::Event::Key {
            key,
            pressed,
            physical_key: None,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run(vec![egui::Event::PointerMoved(pos)]);
        if !pointer {
            let _ = run(vec![egui::Event::PointerMoved(egui::pos2(900., 12.))]);
        }
        let (_, before, _) = run(vec![]);
        let (_, on_key, _) = run(vec![evt(Key::ArrowDown, true)]);
        let (_, released, _) = run(vec![evt(Key::ArrowDown, false)]);
        let (_, idle, _) = run(vec![]);
        if return_pointer {
            let _ = run(vec![egui::Event::PointerMoved(pos)]);
        }
        let (_, _, act) = run(vec![evt(Key::Enter, true)]);

        assert_eq!(before, Some(DocTabMenuAction::CloseAllTabs));
        for s in [on_key, released, idle] {
            assert_eq!(s, Some(DocTabMenuAction::ReopenClosedTab));
        }
        assert_eq!(
            act.map(|(_, cmd)| cmd),
            Some(if return_pointer {
                DocTabMenuAction::CloseAllTabs
            } else {
                DocTabMenuAction::ReopenClosedTab
            })
        );
    }
}
