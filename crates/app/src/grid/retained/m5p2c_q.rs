#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1092_center_across_skips_hidden_width_and_extends_past_32() {
    use crate::SheetApp;
    use crate::grid_render_cache::PreparedText;
    use eframe::egui;
    use egui::{Event as E, Pos2, Rect, vec2};
    use sheetcore::style::CellStyle;
    use sheetcore::{Cell, Value};
    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.grid_density = 1;
        a.doc.view.zoom = 1.;
        a.doc.view.show_headings = true;
        a
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, events: Vec<E>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1200., 840.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            },
        )
    }

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }
    let _env = crate::test_env::TestEnv::new("qctype-across");
    for (cols, hidden, wd) in [(4, false, 80.), (4, true, 80.), (4, true, 400.), (40, false, 20.)] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        let id = a.wb.styles.intern(CellStyle {
            halign: 4,
            ..Default::default()
        });
        let sh = &mut a.wb.sheets[0];
        sh.cols = sheetcore::layout::Axis::new(if cols == 4 { 80. } else { 20. });
        sh.cols.set(1, wd);
        if hidden {
            sh.hidden_cols.insert(1);
        }
        sh.set(0, 0, text("标题"));
        for i in 0..cols {
            sh.set_style(0, i, id);
        }
        let _ = frame(&mut a, &ctx, vec![]);
        let shown = a.view_axes().0.pos(cols);
        if let PreparedText::Single { galley, offset, .. } = &a.caches.cf_inputs.grid.cells[&(0, 0)].text {
            let actual = offset.x + galley.size().x * 0.5;
            assert!(
                (actual - shown * 0.5).abs() < 2.0,
                "{cols},hidden={hidden}: {actual} vs {}",
                shown * 0.5
            );
        } else {
            panic!("missing title")
        }
    }
}

#[test]
fn m5p2c_q_1143_shape_text_rotates_about_the_shape_center() {
    use crate::SheetApp;
    use eframe::egui;
    use egui::{Event as E, Pos2, Rect, vec2};
    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.grid_density = 1;
        a.doc.view.zoom = 1.;
        a.doc.view.show_headings = true;
        a
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, events: Vec<E>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1200., 840.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            },
        )
    }

    let env = crate::test_env::TestEnv::new("qctype-rotate");
    for deg in [0., 90.] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        let sh = &mut a.wb.sheets[0];
        sh.cols = sheetcore::layout::Axis::new(80.);
        sh.rows = sheetcore::layout::Axis::new(20.);
        sh.textboxes.push(sheetcore::textbox::TextBox {
            id: 1,
            name: "矩形".into(),
            kind: sheetcore::textbox::ShapeKind::Rect,
            fill: Some([90, 160, 150]),
            text: "测试".into(),
            from: (2, 0, 10, 0),
            to: (5, 0, 12, 0),
            rot_deg: deg,
            align: 0,
            ..Default::default()
        });
        let out = frame(&mut a, &ctx, vec![]);
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        let start = h.content_rect.min;
        let rect = Rect::from_min_size(start + vec2(160., 200.), vec2(240., 40.));
        let bounds = if deg == 0. {
            rect
        } else {
            Rect::from_center_size(rect.center(), vec2(40., 240.))
        };
        let path = env.path("shape.xlsx");
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let read = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(read.sheet(0).textboxes[0].rot_deg, deg);
        let t = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "测试" => Some(t),
                _ => None,
            })
            .expect("visible title");
        let center = t.pos + egui::emath::Rot2::from_angle(t.angle) * t.galley.rect.center().to_vec2();
        assert!((t.angle - deg.to_radians()).abs() < 0.01);
        assert!(bounds.contains(center), "{center:?} vs {bounds:?}");
        assert!(crate::shape_geometry::hit_test_shape_body(
            rect,
            &a.wb.sheets[0].textboxes[0],
            center
        ));
    }
}
