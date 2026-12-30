#![cfg(test)]
use super::*;
fn base(ctx: &egui::Context, cmp: bool) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    if cmp {
        a.doc.compare.compare = Some((
            Box::new(sheetcore::Workbook::new_blank()),
            0,
            egui::Vec2::ZERO,
        ));
    }
    a
}
fn frame(a: &mut SheetApp, ctx: &egui::Context, ev: Vec<egui::Event>) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            events: ev,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1230., 810.),
            )),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| a.draw_grid(ui, ctx));
        },
    )
}
fn button(pos: egui::Pos2, pressed: bool, secondary: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        pressed,
        button: if secondary {
            egui::PointerButton::Secondary
        } else {
            egui::PointerButton::Primary
        },
        modifiers: egui::Modifiers::NONE,
    }
}

#[test]
fn m5p2c_1011_side_by_side_close_keeps_owner_and_rejects_late_load() {
    let env = crate::test_env::TestEnv::new("p2c-compare-close");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    crate::install_fonts(&ctx);
    let mut a = base(&ctx, true);
    use crate::test_env::FixtureSheets as _;
    a.wb.fixture_sheet_mut(0).set(1, 1, number(181.0));
    a.sel = (1, 1);
    a.sel_end = (1, 1);
    let original = (a.doc_uid, a.undo.depth(), a.wb.dirty, a.sel);
    let (tx, result) = std::sync::mpsc::channel();
    a.doc.compare.loading = Some(crate::doc_session::CompareLoad {
        path: env.path("later.xlsx"),
        result,
    });
    for _ in 0..5 {
        let _ = frame(&mut a, &ctx, vec![]);
    }
    let out = frame(&mut a, &ctx, vec![]);
    let half = a.interaction.last_grid_hit.as_ref().unwrap().rect.width();
    assert!(a.caches.normal_page_breaks.compare_cf_inputs.is_some());
    assert!(a.doc.compare.interaction.is_some());
    let bounds = out
        .platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .find_map(|(_, n)| {
            matches!(n.label(), Some("关闭比较" | "Close Compare"))
                .then(|| n.bounds())
                .flatten()
        })
        .expect("the side-by-side grid must expose a Close Compare button");
    let pos = egui::pos2(
        ((bounds.x0 + bounds.x1) / 2.) as f32,
        ((bounds.y0 + bounds.y1) / 2.) as f32,
    );
    let _ = frame(&mut a, &ctx, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = frame(&mut a, &ctx, vec![button(pos, pressed, false)]);
    }
    let _ = frame(&mut a, &ctx, vec![]);
    assert!(a.doc.compare.compare.is_none());
    assert!(a.doc.compare.interaction.is_none());
    assert!(a.doc.compare.loading.is_none());
    assert!(a.caches.normal_page_breaks.compare_cf_inputs.is_none());
    assert!(a.caches.normal_page_breaks.compare_cf_cache.is_none());
    assert!(a.interaction.last_grid_hit.as_ref().unwrap().rect.width() > 1.8 * half);
    assert!(
        tx.send(Ok(Box::new(sheetcore::Workbook::new_blank())))
            .is_err()
    );
    assert_eq!((a.doc_uid, a.undo.depth(), a.wb.dirty, a.sel), original);
    assert_eq!(a.wb.display_cell(0, 1, 1), "181");
}
