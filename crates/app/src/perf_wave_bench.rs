//! Wave 0-4 App 端性能基线套件（隔离 TestEnv，默认 `#[ignore]` 不影响常规 `cargo test`）。
//!
//! 运行（release + offline）：
//!   cargo test --release --offline -p app --no-default-features --features glow --bin app perf_wave_bench -- --ignored --nocapture --test-threads=1
use super::*;
use sheetcore::cf::{CfBlock, CfKind, CfRule, CfSheet, Cfvo};
use sheetcore::charts::{Chart, ChartKind, Series};
use sheetcore::style::CellStyle;
use std::hint::black_box;
use std::time::Instant;

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Nearest-rank P95 matching docs/performance-governance.md L59 (`ceil(n * 0.95)` 1-indexed).
fn p95_nearest_rank(samples: &[f64]) -> f64 {
    assert!(!samples.is_empty());
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (sorted.len() * 95).div_ceil(100) - 1;
    sorted[idx]
}

fn emit(name: &str, value: serde_json::Value) {
    println!(
        "PERF_WAVE_APP_JSON: {}",
        serde_json::json!({ "bench": name, "metrics": value })
    );
}

fn run_frame_1440(app: &mut SheetApp, ctx: &egui::Context) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
}

#[test]
#[ignore = "Wave 0-4 performance benchmark suite (run explicitly with --ignored)"]
fn perf_wave_app_suite() {
    let _env = crate::test_env::TestEnv::new("perf-wave-app-bench");
    crate::clear_test_clipboard();

    // 1) Cold startup (SheetApp::new_with_context including install_fonts / UI system fonts)
    let ctx = egui::Context::default();
    let t_boot = Instant::now();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let cold_init_ms = ms(t_boot.elapsed());
    app.workspace.show_start = false;

    // Populate a realistic 500x20 grid so the viewport is dense
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..500u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("科目-{r:04}").into()), formula: None });
            for c in 1..20u32 {
                sh.set(r, c, Cell { value: Value::Number((r * 100 + c) as f64), formula: None });
            }
        }
    }

    // Warmup 3 frames
    for _ in 0..3 {
        let _ = run_frame_1440(&mut app, &ctx);
    }

    // 2) Idle repaint check + 1440px full UI frame throughput (Ribbon mid_tier + Grid Tier-2)
    let idle_out = run_frame_1440(&mut app, &ctx);
    let idle_repaint_ms = idle_out
        .viewport_output
        .values()
        .next()
        .map(|v| v.repaint_delay.as_secs_f64() * 1000.0)
        .unwrap_or(f64::INFINITY);

    let frames = 100usize;
    let t_ui = Instant::now();
    for _ in 0..frames {
        let out = run_frame_1440(&mut app, &ctx);
        black_box(out.shapes.len());
    }
    let ui_100frames_ms = ms(t_ui.elapsed());

    emit(
        "app_startup_and_1440_frames",
        serde_json::json!({
            "cold_init_ms": (cold_init_ms * 100.0).round() / 100.0,
            "idle_repaint_delay_ms": if idle_repaint_ms.is_finite() { (idle_repaint_ms * 10.0).round() / 10.0 } else { -1.0 },
            "frames_100_ms": (ui_100frames_ms * 100.0).round() / 100.0,
            "avg_frame_ms": ((ui_100frames_ms / frames as f64) * 1000.0).round() / 1000.0,
        }),
    );

    // 3) Single-cell edit invalidation cost across 30 consecutive single-cell edits
    let edits = 30u32;
    let t_edit = Instant::now();
    for i in 0..edits {
        app.wb.sheet_mut(0).set(2, 2, Cell { value: Value::Number(9000.0 + i as f64), formula: None });
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let out = run_frame_1440(&mut app, &ctx);
        black_box(out.shapes.len());
    }
    let edit_30frames_ms = ms(t_edit.elapsed());
    emit(
        "app_grid_single_edit_30frames",
        serde_json::json!({
            "edits": edits,
            "total_ms": (edit_30frames_ms * 100.0).round() / 100.0,
            "avg_frame_ms": ((edit_30frames_ms / edits as f64) * 1000.0).round() / 1000.0,
        }),
    );

    // 4) Chart scroll 100 frames (5 charts x 50k points) + 4x chart_at_sel per frame
    let n_pts = 50_000usize;
    let vals: Vec<f64> = (0..n_pts).map(|i| ((i as f64) * 0.01).sin() * 100.0).collect();
    let cats: Vec<String> = (0..n_pts).map(|i| format!("P{i}")).collect();
    let base_chart = Chart {
        kind: ChartKind::Line,
        title: "Perf Line".into(),
        series: vec![Series {
            name: "Series1".into(),
            cats,
            vals,
            ..Default::default()
        }],
        legend: true,
        anchor: (1, 1, 15, 8),
        legend_pos: "r".into(),
        part: "xl/charts/chart1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        axis_x: "X".into(),
        axis_y: "Y".into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).charts = (0..5).map(|_| base_chart.clone()).collect();
    app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));

    let mut chart_shapes_ms = 0.0;
    let mut chart_sel_ms = 0.0;
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
        ..Default::default()
    };
    let fonts_gen = system_fonts::generation();
    let _ = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let painter = ui.painter();
            let t_s = Instant::now();
            for frame_i in 0..50usize {
                for ci in 0..5usize {
                    let y = 40.0 + (ci as f32) * 180.0 - (frame_i as f32) * 3.0;
                    let rect = egui::Rect::from_min_size(egui::pos2(80.0, y), egui::vec2(420.0, 240.0));
                    let sh = app.wb.sheet(0);
                    let ch = &sh.charts[ci];
                    let shapes = app.caches.cf_inputs.chart_shapes(
                        painter,
                        sh,
                        app.doc_gen,
                        app.workspace.wb_epoch,
                        fonts_gen,
                        ci,
                        rect,
                        ch,
                    );
                    black_box(shapes.len());
                }
            }
            chart_shapes_ms = ms(t_s.elapsed());

            let t_sel = Instant::now();
            for _ in 0..200 {
                // 50 frames x 4 calls per frame
                let ch = app.chart_at_sel();
                black_box(ch.is_some());
            }
            chart_sel_ms = ms(t_sel.elapsed());
        });
    });
    app.wb.sheet_mut(0).charts.clear();
    app.clear_canvas_focus();

    emit(
        "app_chart_scroll_50frames",
        serde_json::json!({
            "charts": 5,
            "points_per_chart": n_pts,
            "chart_shapes_50frames_ms": (chart_shapes_ms * 100.0).round() / 100.0,
            "chart_at_sel_200calls_ms": (chart_sel_ms * 100.0).round() / 100.0,
        }),
    );

    // 5) AI set_cells footprint refresh on a 1,500-style workbook (500 cell edits)
    for i in 0..1500u32 {
        let mut s = CellStyle::default();
        s.fill = Some([(i % 256) as u8, ((i * 3) % 256) as u8, ((i * 7) % 256) as u8]);
        s.bold = i % 2 == 0;
        s.format = format!("#,##0.{i}");
        app.wb.styles.intern(s);
    }
    let ai_fp_ms = ms(app.bench_ai_set_cells_footprint(500));
    emit(
        "app_ai_set_cells_footprint_500x1500styles",
        serde_json::json!({
            "styles": app.wb.styles.len(),
            "edits": 500,
            "footprint_refresh_ms": (ai_fp_ms * 100.0).round() / 100.0,
        }),
    );

    // 6) Collab HostWatermark 100k clone + 20-peer 64KB broadcast seal
    let (wm_clone_ms, seal_20peers_ms, wire_bytes) = crate::net::bench_collab_hotpaths(100_000, 20);
    emit(
        "app_collab_watermark_and_broadcast",
        serde_json::json!({
            "watermark_entries": 100_000,
            "watermark_clone_ms": (wm_clone_ms * 100.0).round() / 100.0,
            "broadcast_20peers_64kb_ms": (seal_20peers_ms * 100.0).round() / 100.0,
            "total_wire_kb": ((wire_bytes as f64 / 1024.0) * 10.0).round() / 10.0,
        }),
    );

    // 7) F68: Real single-cell edit through begin_edit/commit_edit -> tx_exec/undo/recalc/CF + tessellation
    let real_edit = run_real_single_edit_bench(500, 30);
    emit("app_real_single_edit_30frames", real_edit);

    // 8) F68: Real chart scroll via production chart_screen_shapes_for_surface + per-frame ctx.run + tessellation
    let real_chart = run_real_chart_scroll_bench(5, n_pts, 50);
    emit("app_chart_scroll_real_50frames", real_chart);

    // 9) F67: Real multi-column autofit via SheetApp::autofit_sel_cols on 50k rows
    let autofit_metrics = run_autofit_cols_bench(50_000, 6);
    emit("app_autofit_cols_50k", autofit_metrics);
}

fn run_real_single_edit_bench(rows: u32, edits: u32) -> serde_json::Value {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("科目-{r:04}").into()), formula: None });
            for c in 1..20u32 {
                sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
            }
        }
        sh.cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 2, rows.saturating_sub(1), 2)],
                rules: vec![CfRule {
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo::min(), [248, 105, 107]),
                            (Cfvo::max(), [99, 190, 123]),
                        ],
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            ..Default::default()
        };
    }
    // Install dependent formulas through the real commit path so deps/caches are built identically to UI.
    app.sel = (2, 20);
    app.sel_end = (2, 20);
    app.begin_edit(Some("=C3*2+1".into()));
    assert!(app.commit_edit(None), "failed to seed dependent formula at (2, 20)");
    app.sel = (0, 20);
    app.sel_end = (0, 20);
    app.begin_edit(Some(format!("=SUM(C1:C{rows})")));
    assert!(app.commit_edit(None), "failed to seed SUM formula at (0, 20)");
    for _ in 0..3 {
        let _ = run_frame_1440(&mut app, &ctx);
    }
    let undo_before = app.undo.depth().0;
    app.wb.dirty = false;

    let mut frame_samples = Vec::with_capacity(edits as usize);
    let mut tess_total_ms = 0.0_f64;
    let t_all = Instant::now();
    for i in 0..edits {
        let next_val = 9000.0 + i as f64;
        let t_one = Instant::now();
        app.sel = (2, 2);
        app.sel_end = (2, 2);
        app.begin_edit(Some(format!("{}", 9000 + i)));
        let committed = app.commit_edit(None);
        assert!(committed, "real single-cell commit_edit must succeed at edit {i}");
        let out = run_frame_1440(&mut app, &ctx);
        let t_tess = Instant::now();
        let meshes = ctx.tessellate(out.shapes, out.pixels_per_point);
        tess_total_ms += ms(t_tess.elapsed());
        black_box(meshes.len());
        frame_samples.push(ms(t_one.elapsed()));

        assert_eq!(
            app.wb.sheet(0).value(2, 2),
            Value::Number(next_val),
            "edited cell value must be committed"
        );
        assert_eq!(
            app.wb.sheet(0).value(2, 20),
            Value::Number(next_val * 2.0 + 1.0),
            "dependent formula must recalculate after real single-cell edit"
        );
    }
    let total_ms = ms(t_all.elapsed());
    assert!(app.undo.can_undo(), "real single-cell edit must record undo history");
    assert!(
        app.undo.depth().0 >= undo_before + edits as usize,
        "expected at least {edits} undo entries, got {} -> {}",
        undo_before,
        app.undo.depth().0
    );
    assert!(app.wb.dirty, "real single-cell edit must mark workbook dirty");

    serde_json::json!({
        "edits": edits,
        "total_ms": round2(total_ms),
        "avg_frame_ms": round3(total_ms / edits as f64),
        "frame_p95_ms": round2(p95_nearest_rank(&frame_samples)),
        "tess_total_ms": round2(tess_total_ms),
    })
}

fn run_real_chart_scroll_bench(chart_count: usize, n_pts: usize, frames: usize) -> serde_json::Value {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;

    let vals: Vec<f64> = (0..n_pts).map(|i| ((i as f64) * 0.01).sin() * 100.0).collect();
    let cats: Vec<String> = (0..n_pts).map(|i| format!("P{i}")).collect();
    let base_chart = Chart {
        kind: ChartKind::Line,
        title: "Perf Line Real".into(),
        series: vec![Series {
            name: "Series1".into(),
            cats,
            vals,
            ..Default::default()
        }],
        legend: true,
        anchor: (1, 1, 15, 8),
        legend_pos: "r".into(),
        part: "xl/charts/chart1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        axis_x: "X".into(),
        axis_y: "Y".into(),
        ..Default::default()
    };
    app.wb.sheet_mut(0).charts = (0..chart_count).map(|_| base_chart.clone()).collect();
    let fonts_gen = system_fonts::generation();
    let date_sys = app.wb.date_system;
    let raw_input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };

    // Warmup 1 frame so chart local cache builds once before measuring scroll translation + tessellation.
    let _ = ctx.run(raw_input(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let painter = ui.painter();
            let sh = app.wb.sheet(0);
            for ci in 0..chart_count {
                let rect = egui::Rect::from_min_size(
                    egui::pos2(80.0, 40.0 + (ci as f32) * 180.0),
                    egui::vec2(420.0, 240.0),
                );
                let shapes = app.caches.cf_inputs.chart_screen_shapes_for_surface(
                    painter,
                    sh,
                    app.doc_gen,
                    app.workspace.wb_epoch,
                    fonts_gen,
                    ci,
                    rect,
                    &sh.charts[ci],
                    date_sys,
                    false,
                );
                painter.extend(shapes.iter().cloned());
            }
        });
    });

    let mut frame_samples = Vec::with_capacity(frames);
    let mut tess_total_ms = 0.0_f64;
    let mut triangles_max = 0usize;
    let t_all = Instant::now();
    for frame_i in 0..frames {
        let t_frame = Instant::now();
        let out = ctx.run(raw_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let sh = app.wb.sheet(0);
                for ci in 0..chart_count {
                    let y = 40.0 + (ci as f32) * 180.0 - ((frame_i + 1) as f32) * 3.0;
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(80.0, y),
                        egui::vec2(420.0, 240.0),
                    );
                    let shapes = app.caches.cf_inputs.chart_screen_shapes_for_surface(
                        painter,
                        sh,
                        app.doc_gen,
                        app.workspace.wb_epoch,
                        fonts_gen,
                        ci,
                        rect,
                        &sh.charts[ci],
                        date_sys,
                        false,
                    );
                    assert!(!shapes.is_empty(), "translated chart shapes must be non-empty");
                    painter.extend(shapes.iter().cloned());
                }
            });
        });
        let t_tess = Instant::now();
        let meshes = ctx.tessellate(out.shapes, out.pixels_per_point);
        tess_total_ms += ms(t_tess.elapsed());
        let tris: usize = meshes
            .iter()
            .map(|m| match &m.primitive {
                egui::epaint::Primitive::Mesh(mesh) => mesh.indices.len() / 3,
                _ => 0,
            })
            .sum();
        triangles_max = triangles_max.max(tris);
        black_box(tris);
        frame_samples.push(ms(t_frame.elapsed()));
    }
    let total_ms = ms(t_all.elapsed());
    assert!(triangles_max > 0, "chart scroll tessellation must produce triangles");

    serde_json::json!({
        "charts": chart_count,
        "points_per_chart": n_pts,
        "frames": frames,
        "total_ms": round2(total_ms),
        "frame_p95_ms": round2(p95_nearest_rank(&frame_samples)),
        "tess_total_ms": round2(tess_total_ms),
        "triangles_max": triangles_max,
    })
}

fn run_autofit_cols_bench(rows: u32, cols: u32) -> serde_json::Value {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    let cur_sid = app.wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..CellStyle::default()
    });
    let date_sid = app.wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    let bold_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        let depts = ["华东财务共享中心-上海总部", "华北业务部", "华南供应链运营中心", "西南研发中心"];
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(depts[(r as usize) % depts.len()].into()), formula: None });
            sh.set_style(r, 0, bold_sid);
            sh.set(r, 1, Cell { value: Value::Text(format!("ORD-2026-{r:06}-CN").into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(45292.0 + (r % 365) as f64), formula: None });
            sh.set_style(r, 2, date_sid);
            sh.set(r, 3, Cell { value: Value::Number((r as f64 + 1.0) * 1234.56), formula: None });
            sh.set_style(r, 3, cur_sid);
            for c in 4..cols {
                sh.set(r, c, Cell { value: Value::Number(((r * 17 + c * 31) % 100_000) as f64), formula: None });
            }
        }
    }
    let _ = run_frame_1440(&mut app, &ctx);
    let initial_col0 = app.wb.sheet(0).cols.size(0);
    let undo_before = app.undo.depth().0;
    app.sel = (0, 0);
    app.sel_end = (rows.saturating_sub(1), cols.saturating_sub(1));

    let t = Instant::now();
    app.autofit_sel_cols(&ctx);
    let autofit_cols_ms = ms(t.elapsed());

    assert!(app.undo.depth().0 > undo_before, "autofit_sel_cols must push an undo entry");
    assert!(
        app.wb.sheet(0).cols.size(0) > initial_col0,
        "autofit_sel_cols must widen column 0 for long CJK labels ({} -> {})",
        initial_col0,
        app.wb.sheet(0).cols.size(0)
    );

    serde_json::json!({
        "rows": rows,
        "cols": cols,
        "autofit_cols_ms": round2(autofit_cols_ms),
    })
}

#[test]
fn perf_wave_app_real_paths_smoke() {
    let _env = crate::test_env::TestEnv::new("perf-wave-app-real-smoke");
    crate::clear_test_clipboard();
    let edit = run_real_single_edit_bench(40, 3);
    assert_eq!(edit["edits"], 3);
    assert!(edit["total_ms"].as_f64().unwrap() >= 0.0);
    assert!(edit["tess_total_ms"].as_f64().unwrap() >= 0.0);

    let chart = run_real_chart_scroll_bench(2, 128, 3);
    assert_eq!(chart["charts"], 2);
    assert!(chart["triangles_max"].as_u64().unwrap() > 0);

    let af = run_autofit_cols_bench(200, 6);
    assert_eq!(af["rows"], 200);
    assert!(af["autofit_cols_ms"].as_f64().unwrap() >= 0.0);
}

#[test]
fn blindspot_p95_and_distinct_png_helpers_contract() {
    // F69: nearest-rank P95 = ceil(n * 0.95) (1-indexed), matching docs/performance-governance.md:59
    // and shared_perf_tests.rs. Verify n=1, 15, 20, 30, 60, 100.
    let seq = |n: usize| -> Vec<f64> { (1..=n).map(|x| x as f64).collect() };
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(1)), 1.0);
    // n=15: ceil(14.25)=15 (previous floor formula picked 14)
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(15)), 15.0);
    // n=20: ceil(19.0)=19
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(20)), 19.0);
    // n=30: ceil(28.5)=29 (previous floor formula picked 28)
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(30)), 29.0);
    // n=60: ceil(57.0)=57
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(60)), 57.0);
    // n=100: ceil(95.0)=95
    assert_eq!(crate::perf_blindspot_tests::p95(&seq(100)), 95.0);
    assert_eq!(p95_nearest_rank(&seq(15)), 15.0);
    assert_eq!(p95_nearest_rank(&seq(30)), 29.0);

    // F69: Case 6 real-sized distinct PNGs (non-trivial size, unique bytes, valid decodable dimensions)
    let p0 = crate::perf_blindspot_tests::make_distinct_test_png(0, 256, 192);
    let p1 = crate::perf_blindspot_tests::make_distinct_test_png(1, 256, 192);
    assert!(p0.len() >= 1024, "PNG should be real-sized, got {} bytes", p0.len());
    assert_ne!(p0, p1, "distinct indices must produce distinct PNG payloads");
    let decoded = image::load_from_memory(&p0).expect("PNG must decode");
    assert_eq!((decoded.width(), decoded.height()), (256, 192));
}
