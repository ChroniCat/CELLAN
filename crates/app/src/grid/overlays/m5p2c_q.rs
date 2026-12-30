#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1113_frozen_panes_hide_scrolled_preview_and_presence() {
    use crate::SheetApp;
    use crate::ai_agent::AiPendingPreview;
    use egui::{Event as E, Pos2, Rect, vec2};
    use std::sync::Arc;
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
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1920., 900.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            },
        )
    }
    fn preview(r: u32, c: u32) -> Arc<AiPendingPreview> {
        Arc::new(AiPendingPreview {
            sheet_idx: 0,
            rects: vec![(r, c, r, c)],
            cells: vec![(r, c, "前".into(), format!("后{r}"))],
        })
    }
    let _env = crate::test_env::TestEnv::new("qcover-scope");
    for (row, col, dy, dx, freeze) in [
        (50, 0, 50, 0, Some((1, 0))),
        (50, 0, 51, 0, Some((1, 0))),
        (51, 0, 50, 0, Some((1, 0))),
        (0, 50, 0, 50, Some((0, 1))),
        (50, 0, 50, 0, None),
    ] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.wb.sheets[0].freeze = freeze;
        a.doc.view.scroll = vec2(a.wb.sheets[0].cols.pos(dx), a.wb.sheets[0].rows.pos(dy));
        a.ai.bound_doc_uid = Some(a.doc_uid);
        a.ai.bound_session_key = None;
        a.ai.pending_preview = Some(preview(row, col));
        a.doc
            .collab
            .remote
            .insert(9, (0, "测试远端".into(), 2, row, col, row, col));
        a.sel = (dy + 3, dx + 4);
        a.sel_end = a.sel;
        for _ in 0..3 {
            let _ = frame(&mut a, &ctx, vec![]);
        }
        let out = frame(&mut a, &ctx, vec![]);
        let rects = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(x) if x.fill.a() == 42 && x.rect.width() > 60. && x.rect.width() < 80. => {
                    Some(x.rect)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let labels = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t)
                    if t.galley.text().contains("预览") || t.galley.text().contains("测试远端") =>
                {
                    Some((t.galley.text(), t.pos))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let visible = freeze.is_none() || row > dy;
        assert_eq!(!rects.is_empty(), visible, "{freeze:?} {dy} {row} {rects:?}");
        if !visible {
            assert!(labels.is_empty(), "{labels:?}");
        }
    }
}
