#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1117_last_sheet_cell_fits_below_headings() {
    use crate::SheetApp;
    use egui::{Event as E, Pos2, Rect, pos2, vec2};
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
    let _env = crate::test_env::TestEnv::new("qcpages-end");
    for (headings, outline) in [(true, false), (false, false), (true, true)] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.doc.view.show_headings = headings;
        let r = 1048575;
        let c = 16383;
        let sh = &mut a.wb.sheets[0];
        sh.rows.set(r, 18.);
        if outline {
            sh.row_levels.insert(r, 2);
            sh.col_levels.insert(c, 1);
        }
        sh.cols.set(c, 30.);
        sh.set(
            r,
            c,
            sheetcore::Cell {
                formula: None,
                value: sheetcore::Value::Text("END".into()),
            },
        );
        for _ in 0..2 {
            let _ = frame(&mut a, &ctx, vec![]);
        }
        a.sel = (r, c);
        a.sel_end = a.sel;
        a.ensure_visible();
        let wanted = a.doc.view.scroll;
        for _ in 0..3 {
            let _ = frame(&mut a, &ctx, vec![]);
        }
        let out = frame(&mut a, &ctx, vec![]);
        let (cols, rows) = a.view_axes();
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        let v = GridViewport::new(
            h.rect,
            h.header,
            h.body,
            (&cols, &rows),
            h.frozen,
            h.scroll,
            h.split_scroll,
            h.split,
            h.page.as_deref(),
            h.zoom,
        );
        let last = Rect::from_min_max(
            pos2(v.x.position(c), v.y.position(r)),
            pos2(v.x.end_position(c), v.y.end_position(r)),
        );
        let shown = out
            .shapes
            .iter()
            .any(|v| matches!(&v.shape,egui::Shape::Text(t) if t.galley.text()=="END"));
        assert!(
            h.rect.expand(2.).contains_rect(last) && shown,
            "headings={headings} last={last:?} grid={:?} target={wanted:?}",
            h.rect
        );
    }
}
