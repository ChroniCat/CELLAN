#![cfg(test)]
use super::*;

#[test]
fn explicit_row_height_counts_auto_to_manual_once_and_refuses_before_history() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = crate::test_env::TestEnv::new("m4x-heights");
    for (count, offline) in [(100001, false), (100000, false), (2, true)] {
        let (mut h, mut g) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            sh.rows.set(0, 77.);
            sh.auto_row_heights.insert(0);
        });
        g.sel = (0, 0);
        g.sel_end = (count - 1, 0);
        g.doc.collab.room_lost = offline;
        let depth = g.undo.depth();
        let generation = g.doc_gen;
        let shared_gen = g.doc.collab.shared_cell_generation;
        g.dialogs.cell_sheet.size_dlg = Some((false, 77.));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 600.));
        let mut frame = |events| ctx.run(
            egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
            |ctx| size_dialog(&mut *g, ctx),
        );
        let mut ok = None;
        for _ in 0..3 {
            if let Some(tree) = frame(vec![]).platform_output.accesskit_update {
                for (_, node) in &tree.nodes {
                    if node.role() == egui::accesskit::Role::Button
                        && matches!(node.label(), Some("确定" | "OK"))
                        && let Some(b) = node.bounds()
                    {
                        ok = Some(egui::pos2(((b.x0 + b.x1) / 2.) as f32, ((b.y0 + b.y1) / 2.) as f32));
                    }
                }
            }
        }
        let pos = ok.expect("row height dialog OK");
        for pressed in [true, false] {
            let _ = frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert!(g.dialogs.cell_sheet.size_dlg.is_none());
        if count > 100000 || offline {
            assert_eq!(g.undo.depth(), depth);
            assert_eq!(g.doc_gen, generation);
            assert_eq!(g.doc.collab.shared_cell_generation, shared_gen);
            for a in [&h, &g] {
                assert!(a.wb.sheet(0).auto_row_heights.contains(&0));
                assert_ne!(a.wb.sheet(0).rows.size(count - 1), 77.);
            }
        } else {
            until(&mut h, &mut g, |a, b| {
                [a, b].iter().all(|p| {
                    p.wb.sheet(0).rows.size(count - 1) == 77.
                        && !p.wb.sheet(0).auto_row_heights.contains(&0)
                })
            });
            assert!(g.undo.depth().0 > depth.0);
        }
    }
}
