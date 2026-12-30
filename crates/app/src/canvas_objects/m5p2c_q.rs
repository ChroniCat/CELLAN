#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1437_visible_callout_tip_remains_drawn_and_selectable() {
    use crate::test_env::TestEnv;
    use crate::{
        SheetApp,
        shape_geometry::*,
        shape_ui::{ShapeQuickAction, WPS_PALETTE_ROWS},
    };
    use eframe::egui::{self, Color32, Event, Pos2, Rect, Shape, Vec2};
    use sheetcore::{
        Workbook,
        textbox::{ShapeKind, ShapeLineDash, TextBox},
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
    fn reload(w: &Workbook, p: &std::path::Path) -> Workbook {
        sheetcore::xlsx::save_atomic(p, w).unwrap();
        sheetcore::xlsx::load(p).unwrap()
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, grid: bool, events: Vec<Event>) -> egui::FullOutput {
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
    let _e = TestEnv::new("qhshapp_callout");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    ctx.set_fonts(crate::font_defs());
    let fill = Color32::from_rgb(40, 250, 77);
    for scroll in [0., 405.] {
        let mut a = mk();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let s = a.wb.sheet_mut(0);
        let mut t = rect_1(ShapeKind::RectCallout, 2);
        t.set_rect_px(&s.cols, &s.rows, 5., 80., 200., 80.);
        let r = Rect::from_min_size(Pos2::new(5., 80.), Vec2::new(200., 80.));
        apply_adj_drag(r, &mut t, 0, Pos2::new(565., 120.));
        s.textboxes.push(t.clone());
        a.doc.view.scroll.x = scroll;
        for _ in 0..2 {
            let _ = frame(&mut a, &ctx, true, vec![]);
        }
        let o = frame(&mut a, &ctx, true, vec![]);
        let snap = a.interaction.last_grid_hit.as_ref().unwrap();
        let screen = Rect::from_min_size(
            egui::pos2(
                snap.body.x + 5. * snap.zoom - snap.scroll.x,
                snap.body.y + 80. * snap.zoom - snap.scroll.y,
            ),
            Vec2::new(200., 80.) * snap.zoom,
        );
        let tip = adj_handle_points(screen, &t)[0].pos;
        let in_view = screen
            .expand(screen.width().hypot(screen.height()) * 0.5 + 48.)
            .right()
            >= snap.body.x;
        let exact = hit_test_shape_body(screen, &t, tip);
        let meshes = o
            .shapes
            .iter()
            .filter(|s| matches!(&s.shape,Shape::Mesh(m) if m.vertices.iter().any(|v|v.color==fill)))
            .count();
        assert!(exact, "expected tip hit");
        assert!(meshes > 0, "tip={tip:?} scroll={scroll} in_view={in_view}");
    }
}

#[test]
fn m5p2c_q_1455_line_resize_preserves_zero_axis_and_undo() {
    use crate::shape_ui::ShapeQuickAction;
    use crate::test_env::TestEnv;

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
    fn reload(w: &Workbook, p: &std::path::Path) -> Workbook {
        sheetcore::xlsx::save_atomic(p, w).unwrap();
        sheetcore::xlsx::load(p).unwrap()
    }
    let e = TestEnv::new("qhshapp_resize");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    for (kind, vertical) in [
        (ShapeKind::Line, false),
        (ShapeKind::Line, true),
        (ShapeKind::Rect, false),
    ] {
        let mut a = mk();
        let s = a.wb.sheet_mut(0);
        let mut t = rect_1(kind, 2);
        let (w, h) = if vertical { (0., 100.) } else { (100., 0.) };
        t.set_rect_px(&s.cols, &s.rows, 50., 60., w, h);
        s.textboxes.push(t);
        s.textboxes_dirty = true;
        a.tb_select_single(Some(0));
        let dim = |w: &Workbook| {
            let s = w.sheet(0);
            let (_, _, w, h) = s.textboxes[0].rect_px(&s.cols, &s.rows);
            (w, h)
        };
        let before = dim(&a.wb);
        let (w, h) = if vertical {
            (before.0, 150.)
        } else {
            (150., before.1)
        };
        a.tb_apply_quick_action(ShapeQuickAction::ResizePx(w, h));
        let after = dim(&a.wb);
        let r = reload(&a.wb, &e.path("resized.xlsx"));
        a.do_undo(false);
        if kind.is_line_like() {
            assert_eq!(after, (w, h));
            assert_eq!(dim(&r), (w, h));
        } else {
            assert!(after.0 >= 16. && after.1 >= 12.);
        }
        assert_eq!(dim(&a.wb), before);
    }
}
