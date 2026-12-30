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
use egui::{Event as E, Pos2};
fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
    let mut f = eframe::Frame::_new_kittest();
    let modifiers = events
        .iter()
        .find_map(|e| match e {
            E::PointerButton { modifiers, .. } | E::Key { modifiers, .. } => Some(*modifiers),
            _ => None,
        })
        .unwrap_or_default();
    ctx.run(
        egui::RawInput {
            modifiers,
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(2040., 840.),
            )),
            ..Default::default()
        },
        |ctx| {
            if mode == 1 {
                a.note_dialog(ctx);
            } else if mode == 2 {
                eframe::App::update(a, ctx, &mut f);
            } else {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            }
        },
    )
}

#[test]
fn m5p2c_1193_data_tips_render_and_route_distinct_prefixes() {
    let _env = crate::test_env::TestEnv::new("qckeyset_show");
    fn scan(sh: &egui::Shape, res: &mut Vec<String>) {
        match sh {
            egui::Shape::Text(t) => {
                let s = t.galley.text();
                if s.len() <= 2 && !s.is_empty() {
                    res.push(s.to_string());
                }
            }
            egui::Shape::Vec(list) => {
                for z in list {
                    scan(z, res)
                }
            }
            _ => {}
        }
    }
    use crate::test_env::FixtureSheets as _;
    let tab = 5usize;
    let ctx = egui::Context::default();
    let mut a = base(&ctx);
    a.chrome.ribbon_tab = tab;
    a.app.prefs.compact_ribbon = false;
    a.wb.fixture_sheet_mut(0).set(0, 0, text("name"));
    a.wb.fixture_sheet_mut(0).set(1, 0, text("alpha"));
    a.sel = (0, 0);
    a.sel_end = (1, 0);
    for _ in 0..6 {
        let _ = frame(&mut a, &ctx, 2, vec![]);
    }
    a.chrome.keytips = true;
    a.chrome.keytip_tab = Some(tab);
    let out = frame(&mut a, &ctx, 2, vec![]);
    let mut res = Vec::new();
    for x in out.shapes {
        scan(&x.shape, &mut res);
    }
    let actions = a.keytip_actions();
    use crate::key_dispatch::{KeyFrameSnapshot, KeyTipsOutcome, KeyTipsState, step_keytips};
    for (tip, command) in [
        ("F", "Filter"),
        ("XF", "FlashFill"),
        ("XC", "ForecastSheet"),
    ] {
        let (shown, _) = actions.iter().find(|(_, c)| c == command).unwrap();
        assert!(res.contains(shown), "{shown} {res:?}");
        let mut state = KeyTipsState {
            active: true,
            tab: Some(tab),
            ..Default::default()
        };
        for (i, ch) in shown.chars().enumerate() {
            let k = egui::Key::from_name(&ch.to_string()).unwrap();
            let mut out = KeyTipsOutcome::Continue;
            let _ = ctx.run(
                egui::RawInput {
                    events: vec![key_event(k, false)],
                    ..Default::default()
                },
                |ctx| {
                    out = step_keytips(&mut state, &KeyFrameSnapshot::from_egui(ctx), || {
                        actions.clone()
                    });
                },
            );
            if i + 1 == shown.len() {
                assert_eq!(out, KeyTipsOutcome::TriggerRibbonAction(command.into()));
            } else {
                assert_eq!(
                    out,
                    KeyTipsOutcome::Consumed,
                    "{shown} prematurely triggered on {ch}"
                );
            }
        }
        assert_eq!(shown, tip);
    }
    run_keys(&mut a, &ctx, vec![key_event(egui::Key::F, false)]);
    assert!(a.wb.sheet(0).filter.is_some());
    // Every enabled keyboard shortcut on a standard ribbon tab needs a unique prefix.
    for i in 1..=8 {
        a.chrome.ribbon_tab = i;
        a.chrome.keytip_tab = Some(i);
        let choices = a.keytip_actions();
        for (tip, _) in &choices {
            assert!(
                !choices
                    .iter()
                    .any(|(other, _)| other != tip && tip.starts_with(other)),
                "ambiguous keytip {tip} on tab {i}"
            );
        }
    }
}
