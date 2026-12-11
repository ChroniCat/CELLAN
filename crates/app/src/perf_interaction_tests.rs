//! Local profiling companion to the deterministic interaction tests. Run serially
//! with --ignored --nocapture. Receive times report the slowest complete poll.
use super::*;

#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_smooth_target() {
    let mut h = StatefulHarness::new("audit-scroll");
    h.app.wb.sheet_mut(0).set(0, 0, cell_num(1.0));
    h.app.doc.view.view_mode = 1;
    h.settle(6);
    for (which, to) in [("reachable", 60.0_f32), ("clamp", 1_000_000.0)] {
        h.app.doc.view.scroll = Vec2::new(0.0, to);
        h.app.interaction.scroll_target = None;
        h.settle(3);
        let start = h.app.doc.view.scroll.y;
        h.app.interaction.scroll_target = Some(Vec2::new(0.0, start + 60.0));
        let mut active = 0;
        let mut requested = 0;
        let mut times = Vec::new();
        for _ in 0..180 {
            let (metrics, out) = h.run_frame_measured(vec![], Modifiers::NONE);
            if h.app.interaction.scroll_target.is_some() {
                active += 1
            }
            if out
                .viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero())
            {
                requested += 1
            }
            times.push(metrics);
        }
        println!(
            "AUDIT scroll {which} start={start} current={} remaining={:?} active={active} immediate={requested} stats={}",
            h.app.doc.view.scroll.y,
            h.app.interaction.scroll_target,
            summarize_frames(&times)
        );
    }
}

#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_live_preview() {
    for n in [100_000u32, 1_000_000] {
        let mut h = StatefulHarness::new("audit-preview");
        let sh = h.app.wb.sheet_mut(0);
        for r in 0..n {
            sh.set(r, 0, cell_num(42.0));
            sh.set(r, 1, cell_num(99.0));
        }
        for kind in ["idle", "single", "range"] {
            h.app.sel = (0, 0);
            h.app.sel_end = if kind == "range" { (n - 1, 1) } else { (0, 0) };
            h.settle(5);
            let mut frames = vec![];
            for i in 0..34 {
                if kind != "idle" {
                    let name = if i % 2 == 0 {
                        "TableStyleMedium7"
                    } else {
                        "TableStyleMedium9"
                    };
                    let p = crate::wps_menus::LiveStylePreview::for_table_style(
                        name,
                        h.ctx.cumulative_pass_nr(),
                    )
                    .unwrap();
                    crate::wps_menus::set_live_style_preview(&h.ctx, p);
                }
                let m = h.run_frame_only(vec![], Modifiers::NONE);
                if i >= 4 {
                    frames.push(m);
                }
            }
            println!("AUDIT preview {n} {kind} {}", summarize_frames(&frames));
        }
    }
}

#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_receive_ops() {
    for n in [10_000u32, 100_000, 250_000] {
        for _ in 0..3 {
            let mut h = StatefulHarness::new("audit-receive");
            h.app.wb.path = Some(h._env.path("temp.xlsx"));
            h.app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
            h.app.net = Some(crate::net::host_for_test(1, "Host", "audit-room", "perf-only").0);
            h.app.undo.set_site(1);
            for start in (0..n).step_by(512) {
                let ops = (start..(start + 512).min(n))
                    .map(|row| sheetcore::sync::Op {
                        sheet: 0,
                        row,
                        col: 0,
                        value: sheetcore::sync::ValueWire::Number((row + 1) as f64),
                        formula: None,
                        ts: u64::from(row) + 1,
                        site: 2,
                    })
                    .collect();
                h.app
                    .net
                    .as_ref()
                    .unwrap()
                    .inject_event_for_test(crate::net::NetEvent::Ops(ops));
            }
            let t = Instant::now();
            let mut passes = Vec::new();
            loop {
                let first = Instant::now();
                h.app.poll_net_frame(&h.ctx);
                passes.push(dur_ms(first.elapsed()));
                if h.app.wb.sheet(0).value(n - 1, 0) == Value::Number(n as f64) {
                    break;
                }
                assert!(passes.len() <= n.div_ceil(512) as usize);
            }
            let total = dur_ms(t.elapsed());
            let ms = passes.iter().copied().fold(0.0, f64::max);
            eprintln!(
                "receive {n} in {} passes, cumulative {total:.3}ms",
                passes.len()
            );
            assert_eq!(h.app.wb.sheet(0).value(n - 1, 0), Value::Number(n as f64));
            println!("AUDIT receive {n} {ms:.3}");
        }
    }
}
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_formula_commit() {
    for n in [100_000u32, 500_000] {
        for _ in 0..3 {
            let mut h = StatefulHarness::new("audit-formula");
            h.settle(3);
            h.app.begin_edit(Some(format!("=SEQUENCE({n},1)")));
            let t = Instant::now();
            let ok = h.app.commit_edit(None);
            let ms = dur_ms(t.elapsed());
            println!(
                "AUDIT formula {n} {ms:.3} ok={ok} pending={} tail={:?}",
                h.app.tasks.recalc_pending(),
                h.app.wb.sheet(0).value(n - 1, 0)
            );
            assert!(ok);
            while h.app.wb.sheet(0).value(n - 1, 0) != Value::Number(n as f64) {
                assert!(
                    t.elapsed() < Duration::from_secs(30),
                    "missing spill at {n}"
                );
                h.run_frame_only(vec![], Modifiers::NONE);
                std::thread::sleep(Duration::from_millis(1));
            }
            eprintln!("formula {n} completed in {:?}", t.elapsed());
        }
    }
}

#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_cse_commit() {
    for n in [10_000u32, 20_000, 50_000] {
        for connected in [false, true] {
            for _ in 0..3 {
                let mut h = StatefulHarness::new("audit-cse");
                if connected {
                    h.app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
                    h.app.net =
                        Some(crate::net::host_for_test(1, "Host", "audit-cse", "perf-only").0);
                    h.app.undo.set_site(1);
                }
                h.app.sel = (0, 0);
                h.app.sel_end = (n - 1, 0);
                h.app.begin_edit(Some(format!("=SEQUENCE({n},1)")));
                h.app.editor.cse_pending = true;
                let t = Instant::now();
                let ok = h.app.commit_edit(None);
                let ms = dur_ms(t.elapsed());
                println!(
                    "AUDIT cse {n} {connected} {ms:.3} ok={ok} arrays={} tail={:?}",
                    h.app.wb.sheet(0).arrays.len(),
                    h.app.wb.sheet(0).value(n - 1, 0)
                );
                assert!(ok);
                assert_eq!(h.app.wb.sheet(0).arrays[0].1, (0, 0, n - 1, 0));
            }
        }
    }
}

#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_v24_scatter_hover() {
    use sheetcore::charts::{Chart, Series};
    use sheetcore::model::DateSystem;
    let _env = crate::test_env::TestEnv::new("audit-chart");
    for n in [20000usize, 100000] {
        for kind in ["control", "legend", "plot"] {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let rect = Rect::from_min_size(egui::pos2(40.0, 40.0), Vec2::new(540.0, 360.0));
            let series = (0..2usize)
                .map(|j| Series {
                    name: format!("Series {j}"),
                    xv: (0..n).map(|i| i as f64).collect(),
                    vals: (0..n)
                        .map(|i| {
                            (((i + j * 613) as u64)
                                .wrapping_mul(6364136223846793005)
                                .rotate_left(21)
                                % 100003) as f64
                                / 1000.0
                        })
                        .collect(),
                    ..Default::default()
                })
                .collect();
            let chart = Chart {
                kind: ChartKind::Scatter,
                legend: true,
                legend_pos: "t".into(),
                series,
                ..Default::default()
            };
            let mut times = Vec::new();
            let mut tess = Vec::new();
            let mut shape_count = 0usize;
            let mut triangles = 0;
            let mut legend = Pos2::ZERO;
            let mut plot = Pos2::ZERO;
            let raw = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
                ..Default::default()
            };
            let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("audit-chart"));
            let _ = ctx.run(raw(), |ctx| {
                let p = ctx.layer_painter(layer);
                let layout = crate::chart_view::compute_chart_layout_in(
                    Some(&p),
                    rect,
                    &chart,
                    DateSystem::D1900,
                );
                legend = layout.legend_items[0].rect.center();
                plot = layout.plot.center();
            });
            for i in 0..35 {
                let target = match kind {
                    "plot" => Some(plot + Vec2::new((i % 10) as f32, 0.0)),
                    "legend" => Some(legend),
                    _ => None,
                };
                let begin = Instant::now();
                let out = ctx.run(raw(), |ctx| {
                    let p = ctx.layer_painter(layer);
                    black_box(crate::chart_view::paint_chart_interactive_overlay(
                        &p,
                        rect,
                        &chart,
                        target,
                        None,
                        None,
                        false,
                        DateSystem::D1900,
                    ));
                });
                let update = dur_ms(begin.elapsed());
                let count = out.shapes.len();
                let t = Instant::now();
                let meshes = ctx.tessellate(out.shapes, out.pixels_per_point);
                let elapsed = dur_ms(t.elapsed());
                black_box(meshes.len());
                let tris: usize = meshes
                    .iter()
                    .map(|m| match &m.primitive {
                        egui::epaint::Primitive::Mesh(mesh) => mesh.indices.len() / 3,
                        _ => 0,
                    })
                    .sum();
                triangles = triangles.max(tris);
                if i >= 5 {
                    times.push(update);
                    tess.push(elapsed);
                    shape_count = shape_count.max(count);
                }
            }
            println!(
                "AUDIT scatter {n} {kind} {}",
                serde_json::json!({"overlay":summarize_durations(&times),"tess":summarize_durations(&tess),"shapes_max":shape_count, "triangles_max":triangles})
            );
        }
    }
}
