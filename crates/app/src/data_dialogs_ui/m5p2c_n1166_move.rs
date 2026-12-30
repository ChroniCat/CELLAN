#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1166_reorder_tracks_visible_rule_and_deletes_only_the_target() {
    use crate::SheetApp;
    use egui::{Event as E, Modifiers as M};
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = crate::test_env::TestEnv::new("cf-reorder-focus");
    let _lang = _env.chinese_controls();
    let block = |c: u32, dxf: usize, priority: u32| CfBlock {
        ranges: vec![(0, c, 0, c)],
        rules: vec![CfRule {
            kind: CfKind::Blanks { blank: false, dxf },
            stop: true,
            priority,
        }],
        pivot: false,
    };
    use crate::test_env::FixtureSheets as _;
    for toolbar in [false, true] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        let sh = a.wb.fixture_sheet_mut(0);
        let sid = sh.identity;
        let cf = &mut sh.cf;
        cf.dxfs = (0..35)
            .map(|i| [255, i, 0])
            .map(|fill| Dxf {
                fill: Some(fill),
                ..Default::default()
            })
            .collect();
        cf.blocks = (0..35).map(|n| block(n, n as usize, n + 1)).collect();
        a.dialogs.cell_sheet.cf_mgr = true;
        set_cf_manager_selected(&ctx, sid, Some((0, 0)));
        let frame = std::cell::RefCell::new(eframe::Frame::_new_kittest());
        let render = |a: &mut SheetApp, events: Vec<E>| {
            let modifiers = events
                .iter()
                .find_map(|e| {
                    if let E::Key { modifiers, .. } = e {
                        Some(*modifiers)
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            ctx.run(
                egui::RawInput {
                    events,
                    modifiers,
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1440., 900.),
                    )),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut *frame.borrow_mut()),
            )
        };
        let id = cf_mgr_ui_state_id(sid);
        let st = || ctx.data(|d| d.get_temp::<CfMgrUiState>(id).unwrap_or_default());
        let key = |key, modifiers| E::Key {
            key,
            pressed: true,
            physical_key: None,
            repeat: false,
            modifiers,
        };
        let field = |bi: usize| egui::Id::new(("cf_mgr_sqref", sid, bi, 0usize));
        for _ in 0..10 {
            let _ = render(&mut a, vec![]);
        }

        let press = |a: &mut SheetApp, which, modifiers| {
            let _ = render(a, vec![key(which, modifiers)]);
            let _ = render(
                a,
                vec![E::Key {
                    key: which,
                    pressed: false,
                    physical_key: None,
                    repeat: false,
                    modifiers,
                }],
            );
        };
        let click = |a: &mut SheetApp, label: &str| {
            let out = render(a, vec![]);
            let bounds = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == egui::accesskit::Role::Button
                        && n.label() == Some(label)
                        && n.bounds().is_some_and(|b| b.x0 > 600. && b.y0 > 120.)
                })
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing button {label}"));
            let pos = egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.) as f32,
                ((bounds.y0 + bounds.y1) / 2.) as f32,
            );
            let _ = render(a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = render(
                    a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
        };
        let ensure_visible = |a: &mut SheetApp, i: usize| {
            for _ in 0..3 {
                let _ = render(a, vec![]);
            }
            assert!(ui_kit::companion_active(&ctx, CF_MGR_WINDOW));
            assert_eq!(st().selected, Some((i, 0)));
            assert!(
                ctx.read_response(field(i))
                    .is_some_and(|r| r.interact_rect.is_positive()),
                "active rule {i} has no visible editor, toolbar={toolbar}"
            );
        };
        let order = |a: &SheetApp| {
            a.wb.sheet(0)
                .cf
                .blocks
                .iter()
                .map(|b| b.ranges[0].1)
                .collect::<Vec<_>>()
        };
        let initial = order(&a);
        assert_eq!(initial, (0..35).collect::<Vec<_>>());
        for _ in 0..19 {
            if toolbar {
                click(&mut a, "下移");
            } else {
                press(&mut a, egui::Key::ArrowDown, M::ALT);
            }
        }
        let mut moved = initial.clone();
        moved[..20].rotate_left(1);
        assert_eq!(order(&a), moved);
        ensure_visible(&mut a, 19);
        if toolbar {
            for _ in 0..19 {
                click(&mut a, "上移");
            }
            assert_eq!(order(&a), initial);
            ensure_visible(&mut a, 0);
            continue;
        }
        press(&mut a, egui::Key::Delete, M::NONE);
        assert_eq!(order(&a), initial[1..]);
        let next = st().selected.unwrap().0;
        ensure_visible(&mut a, next);
        assert!(a.apply_undo(false));
        assert_eq!(order(&a), moved);
        for _ in 0..4 {
            let _ = render(&mut a, vec![]);
        }
        set_cf_manager_selected(&ctx, sid, Some((19, 0)));
        ensure_visible(&mut a, 19);
        for _ in 0..19 {
            press(&mut a, egui::Key::ArrowUp, M::ALT);
        }
        assert_eq!(order(&a), initial);
        ensure_visible(&mut a, 0);
        let depth = a.undo.depth();
        cf_ranges_applied(&ctx, sid, Some((30, 0)), &[]);
        ensure_visible(&mut a, 30);
        // A reveal is a single request. A user can still scroll to inspect
        // an earlier rule without changing the operation target.
        let pos = ctx.read_response(field(30)).unwrap().interact_rect.center();
        let _ = render(
            &mut a,
            vec![
                E::PointerMoved(pos),
                E::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., 2000.),
                    modifiers: M::NONE,
                },
            ],
        );
        for _ in 0..12 {
            let _ = render(&mut a, vec![]);
        }
        assert_eq!(st().selected, Some((30, 0)));
        assert!(
            ctx.read_response(field(0))
                .is_some_and(|r| r.interact_rect.is_positive())
        );
        let mut state = st();
        state.search = "Z1".into();
        ctx.data_mut(|d| d.insert_temp(id, state));
        set_cf_manager_selected(&ctx, sid, Some((19, 0)));
        ensure_visible(&mut a, 25);
        press(&mut a, egui::Key::Escape, M::NONE);
        assert!(!a.dialogs.cell_sheet.cf_mgr);
        assert_eq!(order(&a), initial);
        assert_eq!(a.undo.depth(), depth);
    }
}
