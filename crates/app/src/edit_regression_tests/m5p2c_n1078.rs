#![cfg(test)]
use super::*;
use egui::{Event as E, Key, Pos2};

fn base(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a
}
fn input(events: Vec<E>, time: f64) -> egui::RawInput {
    egui::RawInput {
        events,
        time: Some(time),
        screen_rect: Some(egui::Rect::from_min_size(
            Pos2::ZERO,
            egui::vec2(1220., 820.),
        )),
        ..Default::default()
    }
}
fn ptr(pos: Pos2, pressed: bool) -> Vec<E> {
    vec![
        E::PointerMoved(pos),
        E::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}
fn find(shapes: &[egui::Shape], s: &str) -> Option<Pos2> {
    shapes.iter().find_map(|v| match v {
        egui::Shape::Text(t) if t.galley.text() == s => {
            Some(t.galley.rect.translate(t.pos.to_vec2()).center())
        }
        egui::Shape::Vec(v) => find(v, s),
        _ => None,
    })
}
fn frame(a: &mut SheetApp, ctx: &egui::Context, events: Vec<E>, time: f64) -> egui::FullOutput {
    ctx.run(input(events, time), |ctx| {
        crate::ui_kit::reset_dialog_blocking(ctx);
        let mut fr = eframe::Frame::_new_kittest();
        eframe::App::update(a, ctx, &mut fr);
    })
}
fn click(a: &mut SheetApp, ctx: &egui::Context, s: &str, t: f64) -> Option<Pos2> {
    for i in 0..3 {
        let _ = frame(a, ctx, vec![], t + 0.02 * i as f64);
    }
    let out = frame(a, ctx, vec![], t + 0.2);
    let pos = out
        .shapes
        .iter()
        .find_map(|v| find(std::slice::from_ref(&v.shape), s))?;
    let _ = frame(a, ctx, vec![E::PointerMoved(pos)], t + 0.22);
    let _ = frame(a, ctx, ptr(pos, true), t + 0.24);
    let _ = frame(a, ctx, ptr(pos, false), t + 0.26);
    Some(pos)
}
fn filtered(a: &mut SheetApp) {
    use crate::test_env::FixtureSheets as _;
    for index in 0..a.wb.sheets.len() {
        let sh = a.wb.fixture_sheet_mut(index);
        sh.set(0, 0, text("Name"));
        sh.set(0, 1, text("Amount"));
        for r in 1..=3 {
            sh.set(r, 0, text("A"));
            sh.set(r, 1, number(r as f64 * 10.));
        }
        let mut f = sheetcore::sort_filter::Filter::new(0, 0, 3, 1);
        f.criteria.insert(
            1,
            sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "15"),
        );
        sh.filter = Some(f.clone());
        sh.hidden_rows = f.hidden_rows(sh).into();
        sh.set(0, 3, formula("=SUBTOTAL(9,B2:B4)"));
    }
    a.recalc_all_and_deps_adaptive();
}

#[test]
fn m5p2c_1078_toast_action_releases_pointer_on_click_and_sheet_change() {
    let _env = crate::test_env::TestEnv::new("qcevs-toast");
    let _lang = _env.chinese_controls();
    for exit in ["timeout", "banner", "sheet", "click"] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.wb.sheets.push(sheetcore::Sheet::new("Other"));
        filtered(&mut a);
        for i in 0..4 {
            let _ = frame(&mut a, &ctx, vec![], i as f64 * 0.03);
        }
        a.sel = (0, 0);
        a.sel_end = (2, 0);
        a.ribbon_action("MergeCells", &ctx);
        let _ = frame(&mut a, &ctx, vec![key_event(Key::F6, false)], 0.2);
        let out = frame(&mut a, &ctx, vec![], 0.45);
        let pos = out
            .shapes
            .iter()
            .find_map(|v| find(std::slice::from_ref(&v.shape), "清除筛选"))
            .unwrap();
        assert!(crate::ui_kit::pointer_over_floating_window(&ctx, pos));
        match exit {
            "sheet" => {
                a.switch_sheet_view(1);
            }
            "click" => {
                click(&mut a, &ctx, "清除筛选", 0.50).unwrap();
            }
            "banner" => {
                let text = crate::frame_pipeline::floating_toast_text(&ctx).unwrap();
                a.set_notice(crate::NoticeBanner {
                    level: crate::NoticeLevel::Warn,
                    title: text,
                    detail: String::new(),
                    actions: vec![],
                    tag: None,
                    target_doc_uid: None,
                });
                a.app.feedback.note_new_message();
            }
            _ => {}
        }
        let _ = frame(&mut a, &ctx, vec![], 0.9);
        if exit != "timeout" {
            assert!(
                crate::frame_pipeline::floating_toast_text(&ctx).is_none(),
                "{exit}"
            );
            assert!(
                !crate::ui_kit::pointer_over_floating_window(&ctx, pos),
                "{exit}"
            );
        }
        for t in [1.2, 11., 11.2] {
            let _ = frame(&mut a, &ctx, vec![], t);
        }
        assert_eq!(a.wb.sheet(0).hidden_rows.contains(&1), exit != "click");
        assert!(a.wb.sheet(1).hidden_rows.contains(&1));
        assert!(crate::frame_pipeline::floating_toast_text(&ctx).is_none());
        assert!(
            !crate::ui_kit::pointer_over_floating_window(&ctx, pos),
            "exit={exit}"
        );
    }
}
