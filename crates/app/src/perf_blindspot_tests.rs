//! Anti-blind-spot app performance gate suite (`scripts/test-blindspot-performance.ps1`).
//!
//! Covers the 7 real-world UI/collab/print/AI blind spots beyond `perf_wave_bench`
//! and `shared_perf_tests`:
//! 1. `ctrl_a_axis_anti_explosion`
//! 2. `rich_collab_host_idle_frames`
//! 3. `split_pane_budgeted_cf_convergence`
//! 4. `cf_manager_500_fragmented_rules`
//! 5. `pivot_ctx_menu_and_field_settings_high_card`
//! 6. `print_preview_60_images_lru_and_cleanup`
//! 7. `ai_read_obs_and_preview_rects_ui_budget`
//!
//! Every test runs inside an isolated `TestEnv`, asserts correctness + hard limits
//! in Rust, and prints a structured `PERF_BLINDSPOT_JSON:` line parsed by
//! `scripts/blindspot-performance-results.ps1`.

use super::*;
use crate::shared_perf_tests::{cursor, start};
use egui::Pos2;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::charts::{Chart, ChartKind, Series};
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::mem::rss_mb;
use sheetcore::model::CellRef;
use sheetcore::pic::Picture;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{AxisFieldExt, DistinctFieldItem, FieldKind, PivotTableModel};
use sheetcore::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::sync::{Peer, MAX_COLS, MAX_ROWS};
use sheetcore::xlinks::{ExternalBook, ExternalCache};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Deterministic real-sized PNG generator (F69): creates distinct image bytes per index so
/// print-preview tests exercise decoding, uploading, and evicting 60 real textures instead of
/// sharing one 69-byte 1x1 `Arc`.
pub(crate) fn make_distinct_test_png(index: u32, width: u32, height: u32) -> Vec<u8> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{ExtendedColorType, ImageEncoder};

    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    let r_seed = ((index.wrapping_mul(37)) & 0xFF) as u8;
    let g_seed = ((index.wrapping_mul(73).wrapping_add(41)) & 0xFF) as u8;
    let b_seed = ((index.wrapping_mul(113).wrapping_add(89)) & 0xFF) as u8;
    let stripe_period = (index % 11) + 5;
    for y in 0..height {
        for x in 0..width {
            let band = (((x + y + index * 3) / stripe_period) & 1) as u8 * 48;
            let r = r_seed.wrapping_add(((x * 255) / width.max(1)) as u8).wrapping_add(band);
            let g = g_seed.wrapping_add(((y * 255) / height.max(1)) as u8);
            let b = b_seed.wrapping_add((((x ^ y) + index) & 0x7F) as u8);
            rgb.push(r);
            rgb.push(g);
            rgb.push(b);
        }
    }
    let mut out = Vec::with_capacity(4096);
    let enc = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::NoFilter);
    enc.write_image(&rgb, width, height, ExtendedColorType::Rgb8)
        .expect("encode deterministic test PNG");
    out
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text_cell(s: impl Into<String>) -> Cell {
    Cell {
        value: Value::Text(s.into().into()),
        formula: None,
    }
}

fn formula_cell(v: f64, f: impl Into<String>) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: Some(f.into().into()),
    }
}

fn draw_frame_with_pointer(
    app: &mut SheetApp,
    ctx: &egui::Context,
    pointer: Option<Pos2>,
) -> (f64, egui::FullOutput) {
    let mut events = Vec::new();
    if let Some(pos) = pointer {
        events.push(egui::Event::PointerMoved(pos));
    }
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        events,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let t = Instant::now();
    let out = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    (t.elapsed().as_secs_f64() * 1000.0, out)
}

/// Nearest-rank P95 aligned with `docs/performance-governance.md:59` and `shared_perf_tests.rs`:
/// `ceil(n * 0.95)` (1-indexed), i.e. `(n * 95).div_ceil(100) - 1` (0-indexed).
pub(crate) fn p95(samples: &[f64]) -> f64 {
    assert!(!samples.is_empty());
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = (sorted.len() * 95).div_ceil(100) - 1;
    sorted[idx]
}

fn emit_blindspot_json(case: &str, metrics: serde_json::Value) {
    let payload = serde_json::json!({
        "case": case,
        "passed": true,
        "metrics": metrics,
    });
    println!("PERF_BLINDSPOT_JSON: {}", payload);
}

#[test]
fn blindspot_ctrl_a_axis_anti_explosion() {
    let env = crate::test_env::TestEnv::new("blindspot-ctrl-a");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    let base_fill = app.wb.styles.intern(CellStyle {
        fill: Some([238, 245, 255]),
        ..Default::default()
    });
    let red_fill = app.wb.styles.intern(CellStyle {
        fill: Some([255, 210, 210]),
        ..Default::default()
    });
    let green_fill = app.wb.styles.intern(CellStyle {
        fill: Some([210, 255, 210]),
        ..Default::default()
    });

    {
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style_range(0, MAX_COLS - 1, base_fill);
        sh.set(0, 0, text_cell("Key"));
        sh.set(0, 1, text_cell("Val"));
        sh.set(0, 2, text_cell("Double"));
        for r in 1..=50_000u32 {
            let group = if r % 2 == 0 { "Keep" } else { "Drop" };
            sh.set(r, 0, text_cell(group));
            sh.set(r, 1, num_cell(r as f64));
            sh.set(r, 2, formula_cell((r * 2) as f64, format!("=B{}*2", r + 1)));
            if r % 100 == 1 {
                sh.hidden_rows.insert(r);
            }
        }
        // Criteria block for whole-column Advanced Filter copy-to-location.
        sh.set(0, 6, text_cell("Key"));
        sh.set(1, 6, text_cell("Keep"));
    }

    let rss_before = rss_mb();
    let t0 = Instant::now();

    // (a) 1x1 Format Painter onto Ctrl+A must route via col_styles with 0 explicit tail styles.
    app.clipboard.format_painter = Some(FormatPainter {
        rect: (0, 0, 0, 0),
        styles: vec![vec![red_fill]],
        merges: Vec::new(),
        cf_blocks: Vec::new(),
        cf_dxfs: Vec::new(),
        continuous: false,
        wb_epoch: app.workspace.wb_epoch,
        sheet: 0,
    });
    app.sel = (0, 0);
    app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
    app.apply_format_painter();
    assert_eq!(
        app.wb.sheet(0).col_styles.get(&(MAX_COLS - 1)),
        Some(&red_fill),
        "Format Painter onto Ctrl+A must propagate via col_styles"
    );
    assert!(
        app.wb
            .sheet(0)
            .styles
            .get(&CellRef::new(MAX_ROWS - 1, MAX_COLS - 1))
            .is_none(),
        "Format Painter onto Ctrl+A must not materialize explicit tail styles"
    );

    // (b) Full-width tail clear_rects on rows 10,000..MAX_ROWS-1 stays compact.
    app.sel = (10_000, 0);
    app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
    app.clear_rects(ClearPart::All);
    assert_eq!(app.wb.sheet(0).value(10_000, 1), Value::Empty);
    assert!(
        app.wb
            .sheet(0)
            .styles
            .get(&CellRef::new(MAX_ROWS - 1, MAX_COLS - 1))
            .is_none()
    );

    // (c) Filtered Ctrl+A Copy + Paste Special Values into Sheet2 streams sparsely without OOM.
    app.sel = (0, 0);
    app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
    app.clip_copy(false, &ctx);
    app.wb.sheets.push(sheetcore::model::Sheet::new("Dest"));
    app.switch_sheet_view(1);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.dialogs.cell_sheet.ps_kind = 1; // PasteValues
    app.paste_special_apply_text(&ctx, None);
    // Source row 1 is hidden (1 % 100 == 1), so Dest row 1 = source row 2 (4.0) and Dest row 2 = source row 3 (6.0).
    assert_eq!(app.wb.sheet(1).value(1, 2), Value::Number(4.0));
    assert_eq!(app.wb.sheet(1).value(2, 2), Value::Number(6.0));
    assert_eq!(app.wb.sheet(1).formula_of(1, 2), None);
    assert_eq!(app.wb.sheet(1).formula_of(2, 2), None);

    // (d) Single styled blank cell copied and pasted onto Ctrl+A (OversizedTiled) stays compact.
    app.switch_sheet_view(1);
    app.wb.sheet_mut(1).set_style(0, 10, green_fill);
    app.sel = (0, 10);
    app.sel_end = (0, 10);
    app.clip_copy(false, &ctx);
    app.sel = (0, 0);
    app.sel_end = (MAX_ROWS - 1, MAX_COLS - 1);
    app.clip_paste(false, None);
    assert_eq!(
        app.wb.sheet(1).col_styles.get(&(MAX_COLS - 1)),
        Some(&green_fill),
        "OversizedTiled blank paste must route via col_styles"
    );
    let explicit_tail_styles = u64::from(
        app.wb
            .sheet(1)
            .styles
            .get(&CellRef::new(MAX_ROWS - 1, MAX_COLS - 1))
            .is_some(),
    );
    assert_eq!(explicit_tail_styles, 0);

    // (e) Whole-column Advanced Filter copy-to-location on Sheet1. The output may not land on
    // rows a filter hides, so lift the filter's hidden rows for the copy.
    app.switch_sheet_view(0);
    let filtered_rows = std::mem::take(&mut app.wb.sheet_mut(0).hidden_rows);
    app.apply_adv_filter_dlg(&AdvFilterDlg {
        list_range: "A1:B1048576".into(),
        criteria_range: "G1:G2".into(),
        copy_to: "I1".into(),
        in_place: false,
        unique_only: false,
        msg: String::new(),
    })
    .expect("whole-column advanced filter copy-to-location must succeed quickly");
    assert_eq!(app.wb.sheet(0).value(0, 8), Value::Text("Key".into()));
    assert_eq!(app.wb.sheet(0).value(1, 8), Value::Text("Keep".into()));
    app.wb.sheet_mut(0).hidden_rows = filtered_rows;

    // (f) Collab Host seed_snapshot + Guest loopback join with Ctrl+A col_styles intact.
    let (host, port) = net::host_for_test(1, "Host", "ctrl_a_room", "pw");
    let mut peer = Peer::new(1);
    peer.seed_workbook(&app.wb);
    host.seed_snapshot(&peer, &app.wb, cursor(1, 0));

    let guest_ctx = egui::Context::default();
    let mut guest_app = start(&guest_ctx);
    guest_app.doc.collab.peer = Some(Peer::new(2));
    guest_app.undo.set_site(2);
    let guest_net = net::join_with_base(
        2,
        "Guest".into(),
        "ctrl_a_room".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
        String::new(),
    )
    .expect("guest loopback join");
    guest_net.enable_fast_snapshot_handoff();
    guest_app.net = Some(guest_net);

    let join_start = Instant::now();
    loop {
        guest_app.poll_net_frame(&guest_ctx);
        if guest_app.doc.collab.joined_doc && !guest_app.doc.collab.in_snapshot {
            break;
        }
        assert!(
            join_start.elapsed() < Duration::from_secs(15),
            "Ctrl+A collab guest join timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.wb.sheet(0).row_styles.get(&0).is_some()
            && app.wb.sheet(0).row_styles.get(&10_000).is_none(),
        "Host Sheet0 tail clear_rects must leave compact row_styles on 0..9999"
    );
    assert!(
        app.wb.sheet(1).col_styles.get(&(MAX_COLS - 1)).is_some(),
        "Host Sheet1 must retain Ctrl+A col_styles span"
    );
    assert!(
        guest_app.wb.sheet(0).row_styles.get(&0).is_some()
            && guest_app.wb.sheet(0).row_styles.get(&10_000).is_none(),
        "Guest Sheet0 must receive compact row_styles span from tail clear_rects"
    );
    assert!(
        guest_app
            .wb
            .sheet(1)
            .col_styles
            .get(&(MAX_COLS - 1))
            .is_some(),
        "Guest Sheet1 must receive compact Ctrl+A col_styles span"
    );
    if let Some(g) = guest_app.net.take() {
        g.shutdown();
    }
    host.shutdown();

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let rss_delta_mb = (rss_mb() - rss_before).max(0.0);

    assert!(
        elapsed_ms <= 4_000.0,
        "ctrl_a_axis_anti_explosion elapsed {elapsed_ms:.1} ms exceeded 4000 ms"
    );
    assert!(
        rss_delta_mb <= 128.0,
        "ctrl_a_axis_anti_explosion RSS delta {rss_delta_mb:.1} MiB exceeded 128 MiB"
    );
    emit_blindspot_json(
        "ctrl_a_axis_anti_explosion",
        serde_json::json!({
            "elapsed_ms": elapsed_ms,
            "rss_delta_mb": rss_delta_mb,
            "explicit_tail_styles": explicit_tail_styles,
        }),
    );
}

#[test]
fn blindspot_rich_collab_host_idle_frames() {
    let env = crate::test_env::TestEnv::new("blindspot-collab-host-idle");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    let build_rich_wb = || {
        let mut wb = sheetcore::Workbook::new_blank();
        let st = wb.styles.intern(CellStyle {
            fill: Some([245, 250, 255]),
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set_col_style_range(0, MAX_COLS - 1, st);
            sh.set(0, 0, text_cell("Cat"));
            sh.set(0, 1, text_cell("Val"));
            for r in 1..=5_000u32 {
                sh.set(r, 0, text_cell(format!("C{:04}", r % 500)));
                sh.set(r, 1, num_cell(r as f64));
            }
            for i in 0..2_000u32 {
                sh.hyperlinks.insert(
                    (i, 2),
                    Hyperlink {
                        target: format!("https://example.invalid/link/{i}"),
                        external: true,
                        ..Default::default()
                    },
                );
            }
            let allows: HashSet<String> = (0..10_000u32).map(|i| format!("C{i:04}")).collect();
            let mut filter = Filter {
                range: (0, 0, 5_000, 1),
                ..Default::default()
            };
            filter.allows.insert(0, allows);
            sh.filter = Some(filter);

            for c_idx in 0..2u32 {
                let vals: Vec<f64> = (0..10_000).map(|i| (i % 100) as f64).collect();
                let cats: Vec<String> = (0..10_000).map(|i| format!("P{i}")).collect();
                sh.charts.push(Chart {
                    kind: ChartKind::Line,
                    title: format!("RichChart{c_idx}"),
                    anchor: (2 + c_idx * 16, 4, 16 + c_idx * 16, 12),
                    series: vec![Series {
                        name: format!("S{c_idx}"),
                        cats,
                        vals,
                        val_ref: "Sheet1!$B$2:$B$5001".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
        }
        let mut ext_cache = ExternalCache::new();
        for r in 0..20_000u32 {
            ext_cache.insert((0, r, 0), Value::Number(r as f64));
        }
        wb.links.push(ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "linked.xlsx".into(),
            sheets: vec!["Data".into()],
            cache: ext_cache,
            ..Default::default()
        });
        let spec = PivotSpec2 {
            source: (0, 0, 5_000, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("Sum".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: Default::default(),
        };
        wb.pivots.push(PivotTableModel::new(
            "RichPivot".into(),
            "Sheet1".into(),
            Some(wb.sheet(0).identity),
            0,
            (1, 14),
            spec,
        ));
        wb
    };

    // Tab 0: hosted rich workbook (will become parked after opening Tab 1).
    let wb0 = build_rich_wb();
    app.wb = wb0;
    let (host0, _) = net::host_for_test(1, "Host", "rich_tab_0", "pw");
    let mut peer0 = Peer::new(1);
    peer0.seed_workbook(&app.wb);
    host0.seed_snapshot(&peer0, &app.wb, cursor(1, 0));
    app.doc.collab.peer = Some(peer0);
    app.net = Some(host0);

    // Tab 1: second hosted rich workbook (active).
    app.new_document();
    app.wb = build_rich_wb();
    let (host1, _) = net::host_for_test(1, "Host", "rich_tab_1", "pw");
    let mut peer1 = Peer::new(1);
    peer1.seed_workbook(&app.wb);
    host1.seed_snapshot(&peer1, &app.wb, cursor(1, 0));
    app.doc.collab.peer = Some(peer1);
    app.net = Some(host1);

    // Warmup 4 frames so initial overlay fingerprints are stamped on both active & parked hosts.
    for i in 0..4u32 {
        let _ = draw_frame_with_pointer(
            &mut app,
            &ctx,
            Some(Pos2::new(220.0 + i as f32 * 5.0, 220.0)),
        );
    }

    let overlay_runs = |a: &SheetApp| -> u64 {
        a.workspace
            .tabs
            .iter()
            .map(|tab| match tab {
                TabSlot::Active => a.net.as_ref().unwrap().overlay_hash_runs_for_test(),
                TabSlot::Parked(d) => d.core.net.as_ref().unwrap().overlay_hash_runs_for_test(),
            })
            .sum()
    };
    let before_rehash = overlay_runs(&app);

    let mut frame_ms = Vec::with_capacity(60);
    for i in 0..60u32 {
        let pos = Pos2::new(180.0 + (i % 20) as f32 * 18.0, 210.0 + (i / 20) as f32 * 24.0);
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, Some(pos));
        frame_ms.push(dt);
    }
    let after_rehash = overlay_runs(&app);
    let idle_rehash_count = after_rehash.saturating_sub(before_rehash);

    for net in crate::shared_perf_tests::nets(&app) {
        net.shutdown();
    }

    let frame_p95_ms = p95(&frame_ms);
    let frame_peak_ms = frame_ms.iter().copied().fold(0.0_f64, f64::max);

    assert_eq!(
        idle_rehash_count, 0,
        "Rich collab host must perform 0 overlay rehashes during 60 idle/hover frames"
    );
    assert!(
        frame_p95_ms <= 16.0,
        "rich_collab_host_idle_frames P95 {frame_p95_ms:.2} ms exceeded 16 ms"
    );
    assert!(
        frame_peak_ms <= 50.0,
        "rich_collab_host_idle_frames peak {frame_peak_ms:.2} ms exceeded 50 ms"
    );
    emit_blindspot_json(
        "rich_collab_host_idle_frames",
        serde_json::json!({
            "frame_p95_ms": frame_p95_ms,
            "frame_peak_ms": frame_peak_ms,
            "idle_rehash_count": idle_rehash_count,
        }),
    );
}

#[test]
fn blindspot_split_pane_budgeted_cf_convergence() {
    let _env = crate::test_env::TestEnv::new("blindspot-split-cf");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..100_000u32 {
            sh.set(r, 0, num_cell((r % 25_000) as f64));
            sh.set(r, 1, num_cell(r as f64));
        }
        let dxf_dup_idx = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            fill: Some([255, 224, 224]),
            ..Default::default()
        });
        let dxf_formula_idx = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            fill: Some([224, 245, 224]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 99_999, 0)],
            rules: vec![
                CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Dup {
                        unique: false,
                        dxf: dxf_dup_idx,
                    },
                },
                CfRule {
                    priority: 2,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=A1>50000".into(),
                        dxf: dxf_formula_idx,
                    },
                },
            ],
            pivot: false,
        });
    }
    app.doc.view.split_panes = Some((10, 4));

    let (first_frame_ms, _) = draw_frame_with_pointer(&mut app, &ctx, None);

    // Wait up to 30 frames for split-pane viewport & budgeted CF workers to converge
    // to idle (no permanent immediate `request_repaint()` storm).
    let mut settle_frames = 0u32;
    let mut quiet_streak = 0u32;
    let mut converged = false;
    for f in 1..=30u32 {
        std::thread::sleep(Duration::from_millis(5));
        let (_, out) = draw_frame_with_pointer(&mut app, &ctx, None);
        let populated = app.caches.cf_cache.is_some();
        let repaint_delay = out
            .viewport_output
            .values()
            .next()
            .map_or(Duration::MAX, |v| v.repaint_delay);
        let not_immediate_storm = repaint_delay > Duration::from_millis(20);
        if populated && not_immediate_storm {
            quiet_streak += 1;
            if quiet_streak >= 2 {
                settle_frames = f;
                converged = true;
                break;
            }
        } else {
            quiet_streak = 0;
        }
    }
    assert!(
        converged,
        "4-quadrant split pane + 100k Dup/Formula CF failed to converge within 30 frames"
    );

    let mut steady = Vec::with_capacity(20);
    for _ in 0..20 {
        let (dt, out) = draw_frame_with_pointer(&mut app, &ctx, None);
        let repaint_delay = out
            .viewport_output
            .values()
            .next()
            .map_or(Duration::MAX, |v| v.repaint_delay);
        assert!(
            repaint_delay > Duration::from_millis(20),
            "settled split-pane CF re-entered immediate repaint loop (delay={repaint_delay:?})"
        );
        steady.push(dt);
    }
    let steady_frame_p95_ms = p95(&steady);

    assert!(
        first_frame_ms <= 100.0,
        "split_pane_budgeted_cf_convergence first_frame_ms {first_frame_ms:.2} exceeded 100 ms"
    );
    assert!(
        steady_frame_p95_ms <= 16.0,
        "split_pane_budgeted_cf_convergence steady P95 {steady_frame_p95_ms:.2} exceeded 16 ms"
    );
    emit_blindspot_json(
        "split_pane_budgeted_cf_convergence",
        serde_json::json!({
            "first_frame_ms": first_frame_ms,
            "steady_frame_p95_ms": steady_frame_p95_ms,
            "settle_frames": settle_frames,
        }),
    );
}

#[test]
fn blindspot_cf_manager_500_fragmented_rules() {
    let _env = crate::test_env::TestEnv::new("blindspot-cf-mgr");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    for s in 1..5 {
        app.wb.sheets.push(sheetcore::model::Sheet::new(&format!("Sheet{}", s + 1)));
    }
    for s in 0..5usize {
        let sh = app.wb.sheet_mut(s);
        for r in 0..200u32 {
            sh.set(r, 0, num_cell(r as f64));
        }
        for i in 0..100u32 {
            let dxf_idx = sh.cf.dxfs.len();
            sh.cf.dxfs.push(Dxf {
                fill: Some([(i % 255) as u8, 220, 240]),
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(i * 2, 0, i * 2 + 1, 3)],
                rules: vec![CfRule {
                    priority: i + 1,
                    stop: false,
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: format!("{}", i % 10),
                        b: String::new(),
                        dxf: dxf_idx,
                    },
                }],
                pivot: false,
            });
        }
    }

    app.dialogs.cell_sheet.cf_mgr = true;
    let (first_frame_ms, _) = draw_frame_with_pointer(&mut app, &ctx, Some(Pos2::new(600.0, 400.0)));

    let mut steady = Vec::with_capacity(30);
    for i in 0..30u32 {
        let pos = Pos2::new(560.0 + (i % 10) as f32 * 14.0, 360.0 + (i / 10) as f32 * 22.0);
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, Some(pos));
        steady.push(dt);
    }
    let steady_frame_p95_ms = p95(&steady);

    assert!(
        first_frame_ms <= 300.0,
        "cf_manager_500_fragmented_rules first_frame_ms {first_frame_ms:.2} exceeded 300 ms"
    );
    assert!(
        steady_frame_p95_ms <= 16.0,
        "cf_manager_500_fragmented_rules steady P95 {steady_frame_p95_ms:.2} exceeded 16 ms"
    );
    emit_blindspot_json(
        "cf_manager_500_fragmented_rules",
        serde_json::json!({
            "first_frame_ms": first_frame_ms,
            "steady_frame_p95_ms": steady_frame_p95_ms,
        }),
    );
}

#[test]
fn blindspot_pivot_ctx_menu_and_field_settings_high_card() {
    let _env = crate::test_env::TestEnv::new("blindspot-pivot-ui");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    const ROWS: u32 = 100_000;
    const DISTINCT: u32 = 50_000;
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("Item"));
        sh.set(0, 1, text_cell("Amount"));
        for r in 1..=ROWS {
            sh.set(r, 0, text_cell(format!("Item_{:05}", (r - 1) % DISTINCT)));
            sh.set(r, 1, num_cell((r % 100) as f64));
        }
        sh.filter = Some(Filter {
            range: (0, 0, ROWS, 1),
            ..Default::default()
        });
    }
    app.wb.sheets.push(sheetcore::model::Sheet::new("PivotSheet"));
    let spec = PivotSpec2 {
        source: (0, 0, ROWS, 1),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("Sum of Amount".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: Default::default(),
    };
    let mut model = PivotTableModel::new(
        "HighCardPivot".into(),
        "Sheet1".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        spec,
    );
    model.rect = (0, 0, 100, 1);
    let pid = model.id;
    app.wb.pivots.push(model);
    app.switch_sheet_view(1);
    app.sel = (1, 0);
    app.sel_end = (1, 0);

    // (a) 30 hover frames of Pivot right-click context menu.
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: Pos2::new(220.0, 220.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    let _ = draw_frame_with_pointer(&mut app, &ctx, Some(Pos2::new(250.0, 240.0)));
    let mut menu_frames = Vec::with_capacity(30);
    for i in 0..30u32 {
        let pos = Pos2::new(250.0, 235.0 + (i % 10) as f32 * 22.0);
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, Some(pos));
        menu_frames.push(dt);
    }
    app.interaction.ctx_menu = None;
    let menu_frame_p95_ms = p95(&menu_frames);

    // (b) 30 frames of FieldSettingsPopup::Axis with 50,000 distinct items and active search.
    let items: Vec<DistinctFieldItem> = (0..DISTINCT)
        .map(|i| {
            let s = format!("Item_{i:05}");
            DistinctFieldItem {
                key: s.clone(),
                label: s,
            }
        })
        .collect();
    let selected: HashSet<String> = items.iter().take(200).map(|d| d.key.clone()).collect();
    app.pivot_ui.field_settings = Some(crate::pivot_ui::FieldSettingsPopup::Axis {
        pivot_id: pid,
        is_row: true,
        field_idx: 0,
        field: AxisField::plain(0),
        ext: AxisFieldExt::default(),
        field_kind: FieldKind::Text,
        bucket_step: String::new(),
        top_n_count: String::new(),
        search: "Item_123".into(),
        selected,
        distinct_items: items,
        scope: Default::default(),
    });
    let _ = draw_frame_with_pointer(&mut app, &ctx, Some(Pos2::new(500.0, 400.0)));
    let mut dlg_frames = Vec::with_capacity(30);
    for i in 0..30u32 {
        let pos = Pos2::new(500.0 + (i % 6) as f32 * 10.0, 380.0 + (i / 6) as f32 * 15.0);
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, Some(pos));
        dlg_frames.push(dt);
    }
    let field_dlg_frame_p95_ms = p95(&dlg_frames);

    assert!(
        menu_frame_p95_ms <= 16.0,
        "pivot ctx menu P95 {menu_frame_p95_ms:.2} ms exceeded 16 ms"
    );
    assert!(
        field_dlg_frame_p95_ms <= 24.0,
        "pivot FieldSettingsPopup 50k items P95 {field_dlg_frame_p95_ms:.2} ms exceeded 24 ms"
    );
    emit_blindspot_json(
        "pivot_ctx_menu_and_field_settings_high_card",
        serde_json::json!({
            "menu_frame_p95_ms": menu_frame_p95_ms,
            "field_dlg_frame_p95_ms": field_dlg_frame_p95_ms,
        }),
    );
}

#[test]
fn blindspot_print_preview_60_images_lru_and_cleanup() {
    let _env = crate::test_env::TestEnv::new("blindspot-print-preview");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("PrintPreviewImages"));
        for i in 0..60u32 {
            let r = (i / 6) * 2;
            let c = i % 6;
            // Distinct 256x192 PNG per picture (each owns its own Arc<Vec<u8>>).
            let png_bytes = make_distinct_test_png(i, 256, 192);
            debug_assert!(png_bytes.len() >= 1024);
            sh.pictures.push(Picture {
                rect: (r, c, r + 1, c + 1),
                off: [0; 4],
                part: format!("xl/media/blindspot_{i}.png"),
                data: Some(Arc::new(png_bytes)),
                ext: "png".into(),
                name: format!("Pic {i}"),
                rot_deg: 0.0,
                crop: [0.0; 4],
                ..Default::default()
            });
        }
    }

    app.dialogs.page_setup.print_preview = true;
    // Frame 1 decodes & uploads all 60 textures into LRU cache (cap >= 128).
    let _ = draw_frame_with_pointer(&mut app, &ctx, None);
    let mut steady = Vec::with_capacity(15);
    for _ in 0..15 {
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, None);
        steady.push(dt);
    }
    let textures_loaded = app.print_studio.preview_textures.len();
    assert!(
        textures_loaded >= 60,
        "Print preview LRU must hold >= 60 textures without 48-entry wipe thrash, got {textures_loaded}"
    );

    // Closing Print Preview must immediately release all preview GPU textures.
    app.dialogs.page_setup.print_preview = false;
    let _ = draw_frame_with_pointer(&mut app, &ctx, None);
    let textures_after_close = app.print_studio.preview_textures.len();
    assert_eq!(
        textures_after_close, 0,
        "Closing print preview must leave 0 retained preview textures"
    );

    let steady_frame_p95_ms = p95(&steady);
    assert!(
        steady_frame_p95_ms <= 35.0,
        "print_preview_60_images steady P95 {steady_frame_p95_ms:.2} ms exceeded 35 ms"
    );
    emit_blindspot_json(
        "print_preview_60_images_lru_and_cleanup",
        serde_json::json!({
            "steady_frame_p95_ms": steady_frame_p95_ms,
            "textures_loaded": textures_loaded,
            "textures_after_close": textures_after_close,
        }),
    );
}

#[test]
fn blindspot_ai_read_obs_and_preview_rects_ui_budget() {
    let _env = crate::test_env::TestEnv::new("blindspot-ai-ui");
    let ctx = egui::Context::default();
    let mut app = start(&ctx);

    app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..10u32 {
            sh.set(0, c, text_cell(format!("H{c}")));
        }
        for r in 1..100_000u32 {
            sh.set(r, 0, num_cell(r as f64));
            if r % 2 == 1 {
                sh.hidden_rows.insert(r);
            }
        }
        // Populate wide anchor so used_bounds spans 100k x 10.
        sh.set(99_999, 9, num_cell(99_999.0));
    }

    // (a) InspectSheet read obs clamping + 10 baseline refreshes + unchanged-sheet drift short-circuit.
    let (read_obs_and_drift_ms, win_rows, win_cols) = app.perf_blindspot_inspect_and_drift(&ctx);
    assert!(
        win_rows <= 40 && win_cols <= 16,
        "inspect_sheet read window must stay clamped, got {win_rows}x{win_cols}"
    );
    assert!(
        read_obs_and_drift_ms <= 80.0,
        "AI inspect_sheet read obs + 10 refreshes + drift check took {read_obs_and_drift_ms:.2} ms (limit 80 ms)"
    );

    // (b) Filtered style_range approval preview must cap fragmented rects <= 256 and paint smoothly.
    let call = crate::ai_agent::ToolCallSpec {
        name: "style_range".into(),
        arguments: serde_json::json!({
            "sheet": "Sheet1",
            "range": "A1:C2000",
            "bold": true
        }),
    };
    let preview = app
        .build_ai_pending_preview(&call)
        .expect("style_range on filtered sheet must produce bounded preview");
    let preview_rects = preview.rects.len();
    assert!(
        preview_rects >= 1 && preview_rects <= 256,
        "filtered approval preview_rects {preview_rects} out of bounded range 1..=256"
    );
    app.ai.pending_preview = Some(Arc::new(preview));

    let _ = draw_frame_with_pointer(&mut app, &ctx, None);
    let mut frames = Vec::with_capacity(30);
    for i in 0..30u32 {
        let pos = Pos2::new(260.0 + (i % 10) as f32 * 16.0, 240.0);
        let (dt, _) = draw_frame_with_pointer(&mut app, &ctx, Some(pos));
        frames.push(dt);
    }
    let preview_frame_p95_ms = p95(&frames);

    assert!(
        preview_frame_p95_ms <= 16.0,
        "AI filtered approval preview P95 {preview_frame_p95_ms:.2} ms exceeded 16 ms"
    );
    emit_blindspot_json(
        "ai_read_obs_and_preview_rects_ui_budget",
        serde_json::json!({
            "read_obs_and_drift_ms": read_obs_and_drift_ms,
            "preview_frame_p95_ms": preview_frame_p95_ms,
            "preview_rects": preview_rects,
        }),
    );
}
