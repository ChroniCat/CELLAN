#![cfg(test)]
use super::*;
use crate::test_env::FixtureSheets as _;
use egui::{Event as E, Pos2};
use sheetcore::{model::CellRef, notes::Note};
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
fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
    let mut f = eframe::Frame::_new_kittest();
    ctx.run(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(1200., 840.),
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
fn note(a: &mut SheetApp, r: u32, c: u32, s: &str) {
    a.wb.fixture_sheet_mut(0).notes.insert(
        CellRef::new(r, c),
        Note {
            r,
            c,
            text: s.into(),
            author: "测试甲".into(),
        },
    );
}

#[test]
fn m5p2c_1097_comment_budget_is_spent_only_on_visible_anchors() {
    let _env = crate::test_env::TestEnv::new("qccards-cap");
    for (all, prior, variant) in [
        (true, 63, "plain"),
        (true, 64, "plain"),
        (false, 31, "plain"),
        (false, 32, "plain"),
        (true, 64, "merged"),
        (true, 64, "hidden"),
        (false, 32, "hidden"),
    ] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.app.show_all_comments = all;
        a.app.auto_show_selected_comment = false;
        let hidden = variant == "hidden";
        let anchor = if variant == "merged" {
            assert!(a.wb.fixture_sheet_mut(0).merges.merge_range(493, 0, 499, 0));
            493
        } else {
            499
        };
        if hidden {
            a.wb.fixture_sheet_mut(0).hidden_rows.insert(497);
        }
        for r in (0..prior).chain([anchor]).chain(hidden.then_some(497)) {
            note(&mut a, r, 0, "文本");
            if !all {
                assert!(a.toggle_pin_comment(0, r, 0));
            }
        }
        a.wb.fixture_sheet_mut(0).set(515, 0, text("末行"));
        a.doc.view.scroll.y = a.wb.sheet(0).rows.pos(495);
        for _ in 0..4 {
            let _ = frame(&mut a, &ctx, 0, vec![]);
        }
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        let pos = h.rect.min
            + h.header
            + egui::vec2(10., a.wb.sheet(0).rows.pos(499) - a.doc.view.scroll.y + 9.);
        let visible = a.interaction.last_comment_callout_rects.len();
        for _ in 0..5 {
            let _ = frame(&mut a, &ctx, 0, vec![E::PointerMoved(pos)]);
        }
        assert_eq!(visible, 1, "all={all} prior={prior} {variant}");
        assert_eq!(a.interaction.last_comment_callout_rects.len(), 1);
        assert_eq!(
            a.wb.sheet(0).notes.len(),
            prior as usize + 1 + usize::from(hidden)
        );
    }
}
