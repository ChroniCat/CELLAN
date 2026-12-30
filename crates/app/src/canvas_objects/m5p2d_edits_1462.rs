#![cfg(test)]
use crate::test_env::TestEnv;
use crate::{SheetApp, shape_ui::WPS_PALETTE_ROWS};
use eframe::egui::{self, Color32, Event, Pos2, Rect, Shape, Vec2};
use sheetcore::{
    Workbook,
    textbox::{ShapeKind, TextBox},
};

fn rect_1(kind: ShapeKind, id: u32) -> TextBox {
    TextBox {
        kind,
        id,
        name: format!("T{id}"),
        from: (1, 0, 1, 0),
        to: (4, 0, 8, 0),
        fill: Some([40, 250, 77]),
        line: Some([90, 133, 22]),
        ..Default::default()
    }
}
fn frame(
    a: &mut SheetApp,
    ctx: &egui::Context,
    grid: bool,
    events: Vec<Event>,
) -> egui::FullOutput {
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 1080.))),
        events,
        ..Default::default()
    };
    ctx.run(input, |ctx| {
        if grid {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
        } else {
            a.draw_shape_studio_sidebar(ctx);
        }
    })
}
fn click(a: &mut SheetApp, ctx: &egui::Context, grid: bool, p: Pos2, button: egui::PointerButton) {
    let _ = frame(a, ctx, grid, vec![Event::PointerMoved(p)]);
    for pressed in [true, false] {
        let _ = frame(
            a,
            ctx,
            grid,
            vec![
                Event::PointerMoved(p),
                Event::PointerButton {
                    pos: p,
                    button,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
}

#[test]
fn m5p2d_1462_palette_click_on_primary_color_applies_to_all_selected() {
    let _e = TestEnv::new("m5p2d-1462");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    ctx.set_fonts(crate::font_defs());
    for (tab, swatch) in [(0u8, 2), (0, 3), (2, 2), (2, 3)] {
        let mut a = mk();
        let s = a.wb.sheet_mut(0);
        let blue = WPS_PALETTE_ROWS[0][2];
        let rgb = WPS_PALETTE_ROWS[0][swatch];
        for (id, clr) in [(2, [200, 45, 10]), (3, blue)] {
            let mut t = rect_1(ShapeKind::Rect, id);
            t.fill = Some(clr);
            t.color = clr;
            t.text = "Name".into();
            s.textboxes.push(t);
        }
        a.tb_select_single(Some(0));
        a.tb_toggle_multi_select(1);
        a.tb_toggle_shape_studio();
        a.dialogs.collab_chart_app.shape_studio_tab = tab;
        for _ in 0..4 {
            let _ = frame(&mut a, &ctx, false, vec![]);
        }
        let o = frame(&mut a, &ctx, false, vec![]);
        let candidates = o
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                Shape::Rect(r)
                    if r.fill == Color32::from_rgb(rgb[0], rgb[1], rgb[2])
                        && (r.rect.width() - 18.).abs() < 0.1
                        && s.clip_rect.contains(r.rect.center()) =>
                {
                    Some(r.rect.center())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let values = |w: &Workbook| {
            w.sheet(0)
                .textboxes
                .iter()
                .map(|t| if tab == 0 { t.fill.unwrap() } else { t.color })
                .collect::<Vec<_>>()
        };
        let old = values(&a.wb);

        let point = *candidates.first().expect("palette item");
        click(&mut a, &ctx, false, point, egui::PointerButton::Primary);
        assert_eq!(values(&a.wb), vec![rgb, rgb], "{tab} {swatch}");
        assert!(a.wb.dirty);
        let depth = a.undo.depth();
        click(&mut a, &ctx, false, point, egui::PointerButton::Primary);
        assert_eq!(a.undo.depth(), depth, "reselecting a uniform color");
        a.tb_select_single(Some(1));
        for _ in 0..3 {
            frame(&mut a, &ctx, false, vec![]);
        }
        click(&mut a, &ctx, false, point, egui::PointerButton::Primary);
        assert_eq!(a.undo.depth(), depth, "reselecting a single object's color");
        a.do_undo(false);
        assert_eq!(values(&a.wb), old);
    }
}
