#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1166_cf_keyboard_navigation_keeps_selected_rule_in_view() {
    use crate::SheetApp;
    use egui::{Event as E, Modifiers as M};
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = crate::test_env::TestEnv::new("ocr-cfreal08");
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
    for c in 0..4 {
        sh.set(
            0,
            c,
            sheetcore::Cell {
                value: sheetcore::Value::Number(9.),
                formula: None,
            },
        );
    }
    let cf = &mut sh.cf;
    cf.dxfs = [[255, 0, 0], [0, 0, 255], [0, 255, 0]]
        .map(|fill| Dxf {
            fill: Some(fill),
            ..Default::default()
        })
        .to_vec();
    cf.blocks = (0..35).map(|n| block(0, (n % 3) as usize, n + 1)).collect();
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
    for (arrow, repeats, target) in [
        (egui::Key::ArrowDown, 19, 19usize),
        (egui::Key::ArrowUp, 19, 0usize),
        (egui::Key::ArrowDown, 19, 19usize),
        (egui::Key::ArrowDown, 20, 34usize),
        (egui::Key::ArrowUp, 40, 0usize),
        (egui::Key::ArrowDown, 19, 19usize),
    ] {
        for _ in 0..repeats {
            let _ = render(&mut a, vec![key(arrow, M::NONE)]);
            let _ = render(
                &mut a,
                vec![E::Key {
                    key: arrow,
                    pressed: false,
                    physical_key: None,
                    repeat: false,
                    modifiers: M::NONE,
                }],
            );
        }
        let _ = render(&mut a, vec![]);
        assert!(ui_kit::companion_active(&ctx, CF_MGR_WINDOW));
        assert_eq!(st().selected.unwrap().0, target);
        let response = ctx.read_response(field(target)).unwrap_or_else(|| {
            panic!("selected rule {target} has no visible range editor after {arrow:?}")
        });
        assert!(response.interact_rect.is_positive());
        assert_eq!(a.wb.sheet(0).cf.blocks.len(), 35);
    }
    let _ = render(&mut a, vec![key(egui::Key::Delete, M::NONE)]);
    assert_eq!(a.wb.sheet(0).cf.blocks.len(), 34);
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).cf.blocks.len(), 35);

    let mut state = st();
    state.search = "UNMATCHED SEARCH".into();
    ctx.data_mut(|d| d.insert_temp(id, state));
    for _ in 0..3 {
        let _ = render(&mut a, vec![]);
    }
    assert_eq!(st().selected, None);
    let _ = render(&mut a, vec![key(egui::Key::ArrowDown, M::NONE)]);
    assert_eq!(st().selected, None);
    let mut state = st();
    state.search.clear();
    ctx.data_mut(|d| d.insert_temp(id, state));
    for _ in 0..3 {
        let _ = render(&mut a, vec![]);
    }
    assert_eq!(st().selected, Some((0, 0)));
    assert!(
        ctx.read_response(field(0))
            .unwrap()
            .interact_rect
            .is_positive()
    );
    assert_eq!(a.wb.sheet(0).cf.blocks.len(), 35);
}
