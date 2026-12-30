#![cfg(test)]
use super::*;
use eframe::egui;
use sheetcore::{Cell, Value};

fn view_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.name_onboarded = true;
    a
}
fn draw_view(a: &mut SheetApp, ctx: &egui::Context) -> egui::FullOutput {
    let screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(1320., 920.),
    ));
    ctx.run(
        egui::RawInput {
            screen_rect,
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
        },
    )
}

#[test]
fn m5p2b_s_1111_forecast_visits_numeric_samples_instead_of_empty_coordinates() {
    let env = crate::test_env::TestEnv::new("s-view-forecast");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for (width, last) in [(2, 2047), (64, 2047), (16384, 1048575)] {
        let mut a = view_app(&ctx);
        for (r, c, v) in [(0, 0, 1.), (1, 0, 2.), (last, width - 1, 3.)] {
            a.wb.sheet_mut(0).set(
                r,
                c,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
        }
        assert_eq!(
            a.clamp_rect_to_used((0, 0, 1048575, 16383)),
            Some((0, 0, last, width - 1))
        );
        crate::m5p2b_s_work::take();
        a.forecast_run_opts("A1:XFD1048576", 2, 0, 95).unwrap();
        let work = crate::m5p2b_s_work::take();
        eprintln!("width={width}, last={last}, visits={work}");
        let sh = a.wb.sheets.last().unwrap();
        assert_eq!(sh.value(1, 1), Value::Number(1.));
        assert_eq!(sh.value(2, 1), Value::Number(2.));
        assert!(matches!(sh.value(4, 3), Value::Number(_)));
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        assert_eq!(a.wb.sheets.len(), 1);
        assert!(
            (3..=64).contains(&work),
            "width {width}, coordinate visits {work}"
        );
    }
}

#[test]
fn m5p2b_s_1119_lock_hatching_counts_only_visible_diagonals() {
    let env = crate::test_env::TestEnv::new("s-view-lock");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = view_app(&ctx);
    a.net = Some(crate::net::host_for_test(1, "local", "view-test", "pw").0);
    a.wb.sheets[0].merge_range(0, 0, 999, 0);
    a.sel = (1, 4);
    a.sel_end = a.sel;
    let now = a.lock_now();
    a.doc.collab.locks.request(0, 0, 0, 2, "peer", now);
    for r in [0, 100, 101] {
        a.doc.view.scroll.y = a.wb.sheet(0).rows.pos(r);
        let out = draw_view(&mut a, &ctx);
        let mut count = 0;
        let mut origin = None::<f32>;
        for s in &out.shapes {
            if let egui::Shape::LineSegment { points, stroke } = &s.shape
                && stroke.color.a() == 44
                && stroke.width == 1.0
            {
                let [p, q] = *points;
                if (p.x - q.x).abs() < 0.1 || ((p.x + p.y) - (q.x + q.y)).abs() > 0.2 {
                    continue;
                }
                let phase = p.x + p.y;
                let anchor = *origin.get_or_insert(phase);
                let k = (phase - anchor) / 9.0;
                assert!((k - k.round()).abs() < 0.02, "phase changed {k}");
                count += 1;
            }
        }
        eprintln!("row={r}, lock stripes={count}");
        assert!(
            (10..=128).contains(&count),
            "visible lock stripes at row {r}: {count}"
        );
    }
}

#[test]
fn m5p2b_s_1121_merged_pattern_mesh_is_bounded_by_the_visible_window() {
    let env = crate::test_env::TestEnv::new("s-view-mesh");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = view_app(&ctx);
    let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([180, 216, 234]),
        ..Default::default()
    });
    a.wb.styles.set_pattern(
        sid,
        sheetcore::style_ext::FillPattern {
            kind: "darkGray".into(),
            fg: Some([22, 150, 230]),
            ..Default::default()
        },
    );
    let whole = egui::Rect::from_min_size(egui::pos2(7., -137.), egui::vec2(92., 240.));
    let part = egui::Rect::from_min_max(egui::pos2(31., -42.), egui::pos2(86., 72.));
    let interior = |clip| {
        let pat = sheetcore::style_ext::FillPattern {
            kind: "darkGray".into(),
            ..Default::default()
        };
        let mut mesh = egui::Mesh::default();
        SheetApp::append_pattern_to_mesh(&mut mesh, whole, &pat, clip);
        mesh.vertices
            .into_iter()
            .filter(|v| part.shrink(3.).contains(v.pos))
            .map(|v| (v.pos.x.to_bits(), v.pos.y.to_bits()))
            .collect::<Vec<_>>()
    };
    let all = interior(whole);
    assert!(!all.is_empty());
    assert_eq!(
        all,
        interior(part),
        "clipping must preserve dot phase and parity"
    );
    let sh = &mut a.wb.sheets[0];
    sh.merge_range(0, 0, 249, 0);
    sh.set_style(0, 0, sid);
    sh.set(
        251,
        1,
        Cell {
            value: Value::text("end"),
            formula: None,
        },
    );
    let ink = egui::Color32::from_rgba_unmultiplied(22, 150, 230, 220);
    for row in [0, 50, 51] {
        a.doc.view.scroll.y = a.wb.sheet(0).rows.pos(row);
        let out = draw_view(&mut a, &ctx);
        let mut vertices = 0;
        let mut off = 0;
        for s in &out.shapes {
            if let egui::Shape::Mesh(mesh) = &s.shape {
                for v in mesh.vertices.iter().filter(|v| v.color == ink) {
                    vertices += 1;
                    if !s.clip_rect.expand(3.).contains(v.pos) {
                        off += 1;
                    }
                }
            }
        }
        eprintln!("row={row}, vertices={vertices}, offscreen={off}");
        assert!(vertices > 1000, "pattern disappeared");
        assert!(
            off == 0 && vertices < 60_000,
            "scroll row {row}, pattern vertices {vertices}, offscreen {off}"
        );
    }
}

#[test]
fn m5p2b_s_1645_empty_sheet_horizontal_scrolling_evicts_distant_columns() {
    let env = crate::test_env::TestEnv::new("s-view-cache");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = view_app(&ctx);
    let _ = draw_view(&mut a, &ctx);
    let window = a.caches.cf_inputs.grid.cells.len();
    assert!(window > 100);
    for i in 1..=64 {
        a.doc.view.scroll = egui::vec2((i * 24 * 72) as f32, 0.);
        a.interaction.scroll_target = None;
        let _ = draw_view(&mut a, &ctx);
    }
    let g = &a.caches.cf_inputs.grid;
    let size = g.cells.len();
    let cap = g.cells.capacity();
    eprintln!("window={window}, size={size}, capacity={cap}");
    assert!(
        g.cells.keys().any(|&(_, c)| c > 1000),
        "exercise real scrolling"
    );
    assert!(
        size <= 24_576 + window,
        "cells {size} capacity {cap} visible {window}"
    );
    assert!(cap <= 65_536, "retained capacity {cap}");
    a.doc.view.scroll = egui::Vec2::ZERO;
    let _ = draw_view(&mut a, &ctx);
    assert!(a.caches.cf_inputs.grid.cells.contains_key(&(0, 0)));
    // Both visible rectangles and their frozen strips remain. The two
    // off-diagonal intersections are not visible in either pane.
    let g = &mut a.caches.cf_inputs.grid;
    let sample = g.cells[&(0, 0)].clone();
    for row in 0..25_000 {
        g.cells.insert((row, 0), sample.clone());
    }
    for row in [0, 200, 2200] {
        for col in [0, 80, 880] {
            g.cells.insert((row, col), sample.clone());
        }
    }
    g.begin_split_frame();
    g.record_split_window((199, 201, 1), (79, 81, 1));
    g.prune_window((2199, 2201, 1), (879, 881, 1));
    assert!(g.cells.contains_key(&(200, 880)));
    g.finish_split_frame();
    for key in [
        (0, 0),
        (0, 80),
        (0, 880),
        (200, 0),
        (2200, 0),
        (200, 80),
        (2200, 880),
    ] {
        assert!(g.cells.contains_key(&key), "evicted visible {key:?}");
    }
    assert!(!g.cells.contains_key(&(200, 880)));
    assert!(!g.cells.contains_key(&(2200, 80)));
}
