#![cfg(test)]

use std::collections::HashSet;
use std::path::Path;

use eframe::egui::{self, Color32, Event, Key, Modifiers, Pos2, RawInput, Rect, Shape, TextureId, Vec2};
use sheetcore::charts::{Chart, ChartKind, Series};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::pic::{PicturePlacement, px_to_emu};
use sheetcore::style::CellStyle;
use sheetcore::sync::{MAX_COLS, MAX_ROWS};
use sheetcore::xlsx::{self, SaveTarget};

use crate::SheetApp;
use crate::app_state::CanvasFocus;
use crate::cell_images::viewer::{
    ImageViewerMedia, ImageViewerModal, ImageViewerTarget, ImageViewerView,
};
use crate::chart_ctx_menu::ChartCtxAction;
use crate::chart_view::build_chart_shapes;
use crate::image_export::engine::{
    BatchScope, ClarityTier, ExportDestination, ImageExportConfig, ImageExportMode,
    ImageExportOutcome, ImageExportRequest, ImageFormat, PaddingPreset, build_batch_plan,
    compute_export_estimate, render_batch_filename_stem, spawn_image_export,
};
use crate::shape_geometry::{ShapeFrame, compute_rotated_resize};
use crate::test_env::TestEnv;

struct AppHarness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    time: f64,
}

impl AppHarness {
    fn new() -> Self {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.local_history = false;
        app.doc.collab.auto_share = false;
        Self {
            ctx,
            app,
            frame: eframe::Frame::_new_kittest(),
            time: 0.0_f64,
        }
    }

    fn run(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.time += 0.05_f64;
        let Self {
            ctx,
            app,
            frame,
            time,
        } = self;
        ctx.run(
            RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(1280.0_f32, 760.0_f32),
                )),
                time: Some(*time),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app.as_mut(), ctx, frame),
        )
    }
}

fn save_solid_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
    image::RgbaImage::from_pixel(w, h, image::Rgba(rgba))
        .save(path)
        .expect("save synthetic png");
}

fn count_circle_shapes(shapes: &[Shape]) -> usize {
    fn walk(shape: &Shape) -> usize {
        match shape {
            Shape::Circle(_) => 1,
            Shape::Vec(children) => children.iter().map(walk).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(walk).sum()
}

fn count_path_shapes(shapes: &[Shape]) -> usize {
    fn walk(shape: &Shape) -> usize {
        match shape {
            Shape::Path(_) => 1,
            Shape::Vec(children) => children.iter().map(walk).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(walk).sum()
}

fn count_mesh_shapes(shapes: &[Shape]) -> usize {
    fn walk(shape: &Shape) -> usize {
        match shape {
            Shape::Mesh(_) => 1,
            Shape::Vec(children) => children.iter().map(walk).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(walk).sum()
}

fn find_textured_mesh_bounds(out: &egui::FullOutput, tex_id: TextureId) -> Option<(Rect, Rect)> {
    fn walk(shape: &Shape, tex_id: TextureId) -> Option<Rect> {
        match shape {
            Shape::Mesh(m) if m.texture_id == tex_id => Some(m.calc_bounds()),
            Shape::Rect(r) if r.fill_texture_id() == tex_id => Some(r.rect),
            Shape::Vec(children) => children.iter().find_map(|s| walk(s, tex_id)),
            _ => None,
        }
    }
    out.shapes
        .iter()
        .find_map(|cs| walk(&cs.shape, tex_id).map(|b| (b, cs.clip_rect)))
}

fn collect_percent_labels(out: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &Shape, out_labels: &mut Vec<String>) {
        match shape {
            Shape::Text(t) => {
                let txt = t.galley.text();
                if txt.ends_with('%') {
                    out_labels.push(txt.to_owned());
                }
            }
            Shape::Vec(children) => {
                for child in children {
                    walk(child, out_labels);
                }
            }
            _ => {}
        }
    }
    let mut labels = Vec::new();
    for cs in &out.shapes {
        walk(&cs.shape, &mut labels);
    }
    labels
}

// ============================================================================
// #1489: Aspect-locked shape resize min size & slight cross-edge anchor drift
// ============================================================================

#[test]
fn m5p3c_1489_aspect_locked_resize_min_size_and_flip_edge_anchor() {
    let _env = TestEnv::new("m5p3c-1489");

    // 1) 120x120 square with aspect lock dragged below min size (SE handle -> 8x8 target)
    //    must remain a 1:1 square (>= 16x16) with NW pinned at (80, 100), not distort to 16x12.
    let square = Rect::from_min_max(
        Pos2::new(80.0_f32, 100.0_f32),
        Pos2::new(200.0_f32, 220.0_f32),
    );
    let (r_min, fh, fv) = compute_rotated_resize(
        square,
        0.0_f32,
        5,
        Pos2::new(88.0_f32, 108.0_f32),
        true,
        false,
    );
    assert!(!fh && !fv, "8x8 target inside box must not flip");
    assert!(
        (r_min.left() - 80.0_f32).abs() < 0.05_f32 && (r_min.top() - 100.0_f32).abs() < 0.05_f32,
        "NW anchor must stay pinned at (80, 100), got {:?}",
        r_min
    );
    assert!(
        r_min.width() >= 16.0_f32 && r_min.height() >= 12.0_f32,
        "min bounds must hold: {:?}",
        r_min.size()
    );
    assert!(
        (r_min.width() - r_min.height()).abs() < 0.05_f32,
        "aspect-locked square dragged below min size must stay square (16x16), got {}x{}",
        r_min.width(),
        r_min.height()
    );

    // Control above min size: 20x20 stays 20x20.
    let (r_ok, fh_ok, fv_ok) = compute_rotated_resize(
        square,
        0.0_f32,
        5,
        Pos2::new(100.0_f32, 120.0_f32),
        true,
        false,
    );
    assert!(!fh_ok && !fv_ok);
    assert!(
        (r_ok.width() - 20.0_f32).abs() < 0.05_f32 && (r_ok.height() - 20.0_f32).abs() < 0.05_f32,
        "control 20x20 expected, got {:?}",
        r_ok
    );

    // Portrait 120x240 (ratio 0.5) & Landscape 240x120 (ratio 2.0) dragged below min size.
    let portrait = Rect::from_min_max(
        Pos2::new(80.0_f32, 100.0_f32),
        Pos2::new(200.0_f32, 340.0_f32),
    );
    let (rp, _, _) = compute_rotated_resize(
        portrait,
        0.0_f32,
        5,
        Pos2::new(84.0_f32, 104.0_f32),
        true,
        false,
    );
    assert!(
        rp.width() >= 16.0_f32 && rp.height() >= 12.0_f32,
        "portrait min bounds: {:?}",
        rp.size()
    );
    assert!(
        ((rp.width() / rp.height()) - 0.5_f32).abs() < 0.01_f32,
        "portrait 1:2 aspect ratio must be preserved at min size, got {}x{}",
        rp.width(),
        rp.height()
    );

    let landscape = Rect::from_min_max(
        Pos2::new(80.0_f32, 100.0_f32),
        Pos2::new(320.0_f32, 220.0_f32),
    );
    let (rl, _, _) = compute_rotated_resize(
        landscape,
        0.0_f32,
        5,
        Pos2::new(84.0_f32, 104.0_f32),
        true,
        false,
    );
    assert!(
        rl.width() >= 16.0_f32 && rl.height() >= 12.0_f32,
        "landscape min bounds: {:?}",
        rl.size()
    );
    assert!(
        ((rl.width() / rl.height()) - 2.0_f32).abs() < 0.01_f32,
        "landscape 2:1 aspect ratio must be preserved at min size, got {}x{}",
        rl.width(),
        rl.height()
    );

    // Center-symmetric aspect-locked square below min size stays centered and 16x16.
    let (rc, _, _) = compute_rotated_resize(
        square,
        0.0_f32,
        5,
        square.center() + Vec2::new(2.0_f32, 2.0_f32),
        true,
        true,
    );
    assert!(rc.center().distance(square.center()) < 0.05_f32);
    assert!(
        (rc.width() - rc.height()).abs() < 0.05_f32 && rc.width() >= 16.0_f32,
        "from_center aspect-locked square must stay square >= 16x16, got {:?}",
        rc.size()
    );

    // 2) Dragging an edge handle slightly past the opposite fixed edge (1px across):
    //    the fixed edge MUST stay anchored while extending MIN_W / MIN_H on the flipped side.
    // Right handle (mode 4) crosses left edge (80) to x=79 -> flipped box must be 64..80, not 79..95!
    let (r_flip_r, fh_r, fv_r) = compute_rotated_resize(
        square,
        0.0_f32,
        4,
        Pos2::new(79.0_f32, 160.0_f32),
        false,
        false,
    );
    assert!(fh_r && !fv_r, "crossing left edge must set flipped_h");
    assert!(
        (r_flip_r.right() - 80.0_f32).abs() < 0.05_f32
            && (r_flip_r.left() - 64.0_f32).abs() < 0.05_f32,
        "fixed left edge (80) must stay anchored as flipped right edge (64..80), got {}..{}",
        r_flip_r.left(),
        r_flip_r.right()
    );

    // Bottom handle (mode 6) crosses top edge (100) to y=99 -> flipped box must be 88..100, not 99..111!
    let (r_flip_b, fh_b, fv_b) = compute_rotated_resize(
        square,
        0.0_f32,
        6,
        Pos2::new(140.0_f32, 99.0_f32),
        false,
        false,
    );
    assert!(!fh_b && fv_b, "crossing top edge must set flipped_v");
    assert!(
        (r_flip_b.bottom() - 100.0_f32).abs() < 0.05_f32
            && (r_flip_b.top() - 88.0_f32).abs() < 0.05_f32,
        "fixed top edge (100) must stay anchored as flipped bottom edge (88..100), got {}..{}",
        r_flip_b.top(),
        r_flip_b.bottom()
    );

    // Left handle (mode 8) crosses right edge (200) to x=201 -> 200..216.
    let (r_flip_l, fh_l, fv_l) = compute_rotated_resize(
        square,
        0.0_f32,
        8,
        Pos2::new(201.0_f32, 160.0_f32),
        false,
        false,
    );
    assert!(fh_l && !fv_l);
    assert!(
        (r_flip_l.left() - 200.0_f32).abs() < 0.05_f32
            && (r_flip_l.right() - 216.0_f32).abs() < 0.05_f32,
        "fixed right edge (200) must stay anchored (200..216), got {}..{}",
        r_flip_l.left(),
        r_flip_l.right()
    );

    // Top handle (mode 2) crosses bottom edge (220) to y=221 -> 220..232.
    let (r_flip_t, fh_t, fv_t) = compute_rotated_resize(
        square,
        0.0_f32,
        2,
        Pos2::new(140.0_f32, 221.0_f32),
        false,
        false,
    );
    assert!(!fh_t && fv_t);
    assert!(
        (r_flip_t.top() - 220.0_f32).abs() < 0.05_f32
            && (r_flip_t.bottom() - 232.0_f32).abs() < 0.05_f32,
        "fixed bottom edge (220) must stay anchored (220..232), got {}..{}",
        r_flip_t.top(),
        r_flip_t.bottom()
    );

    // Rotated 30 deg square dragged slightly past fixed NW corner with aspect lock stays square & pinned.
    let rot = 30.0_f32;
    let orig_frame = ShapeFrame::new(square, rot, false, false);
    let pinned_nw = orig_frame.box_uv_to_world(0.0_f32, 0.0_f32);
    let tiny_se = orig_frame.box_uv_to_world(0.05_f32, 0.05_f32);
    let (r_rot, fh_rot, fv_rot) = compute_rotated_resize(square, rot, 5, tiny_se, true, false);
    assert!(!fh_rot && !fv_rot);
    assert!(
        (r_rot.width() - r_rot.height()).abs() < 0.05_f32 && r_rot.width() >= 16.0_f32,
        "rotated square at min size must remain square, got {:?}",
        r_rot.size()
    );
    let new_nw = ShapeFrame::new(r_rot, rot, false, false).box_uv_to_world(0.0_f32, 0.0_f32);
    assert!(
        new_nw.distance(pinned_nw) < 0.2_f32,
        "rotated square NW anchor must stay pinned: {new_nw:?} vs {pinned_nw:?}"
    );
}

// ============================================================================
// #1528: Repeatedly selecting original chart & duplicating must not overlap
// ============================================================================

#[test]
fn m5p3c_1528_repeated_duplicate_from_original_chart_avoids_overlap_within_bounds() {
    let env = TestEnv::new("m5p3c-1528");
    env.sc("SC_AUTO_SHARE", "0");

    let build_chart_wb = |anchor: (u32, u32, u32, u32)| {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "Report".into();
        for (r, (label, val)) in [("Month", 0.0_f64), ("Jan", 100.0_f64), ("Feb", 550.0_f64)]
            .iter()
            .enumerate()
        {
            sh.set(
                r as u32,
                0,
                Cell {
                    value: Value::text(*label),
                    formula: None,
                },
            );
            sh.set(
                r as u32,
                1,
                Cell {
                    value: if r == 0 {
                        Value::text("Revenue")
                    } else {
                        Value::Number(*val)
                    },
                    formula: None,
                },
            );
        }
        let mut ch = sheetcore::chart_write::chart_from_selection(
            sh,
            &sh.name,
            (0, 0, 2, 1),
            "Sales by month",
            ChartKind::Column,
        );
        ch.anchor = anchor;
        sh.charts.push(ch);
        sh.charts_dirty = true;
        wb
    };

    // 1) Repeatedly re-select original chart 0 and duplicate 4 times.
    let mut h = AppHarness::new();
    h.app.wb = build_chart_wb((2, 2, 14, 7));
    h.app.set_canvas_focus(CanvasFocus::Chart(0));
    let _ = h.run(vec![]);

    for _ in 0..4 {
        h.app
            .apply_chart_ctx_action(0, ChartCtxAction::DuplicateChart);
    }
    let anchors: Vec<(u32, u32, u32, u32)> = h
        .app
        .wb
        .sheet(0)
        .charts
        .iter()
        .map(|c| c.anchor)
        .collect();
    assert_eq!(anchors.len(), 5, "original + 4 duplicates must all exist");
    assert_eq!(h.app.undo.depth(), (4, 0), "each duplicate must record one undo step");

    let unique: HashSet<_> = anchors.iter().copied().collect();
    assert_eq!(
        unique.len(),
        5,
        "repeatedly duplicating original chart 0 must produce 5 distinct anchors (no overlap): {anchors:?}"
    );
    for &(r1, c1, r2, c2) in &anchors {
        assert_eq!(
            (r2 - r1, c2 - c1),
            (12, 5),
            "duplicate chart span must stay preserved: {:?}",
            (r1, c1, r2, c2)
        );
        assert!(r2 < MAX_ROWS && c2 < MAX_COLS, "anchor must stay within sheet bounds");
    }

    // Save + reload .xlsx preserves all 5 distinct anchors.
    let saved = env.path("dup_original.xlsx");
    xlsx::save_atomic(&saved, &h.app.wb).expect("save duplicated charts");
    let reloaded = xlsx::load(&saved).expect("reload duplicated charts");
    let disk_anchors: Vec<_> = reloaded.sheet(0).charts.iter().map(|c| c.anchor).collect();
    assert_eq!(disk_anchors, anchors, "reloaded chart anchors must match live anchors");

    // Undo all 4 duplicates cleanly restores original chart only.
    for _ in 0..4 {
        h.app.do_undo_now(false);
    }
    assert_eq!(h.app.wb.sheet(0).charts.len(), 1);
    assert_eq!(h.app.wb.sheet(0).charts[0].anchor, (2, 2, 14, 7));

    // 2) Sequential duplication (duplicating the newly selected copy each time).
    let mut h_seq = AppHarness::new();
    h_seq.app.wb = build_chart_wb((2, 2, 14, 7));
    for step in 0..4 {
        h_seq
            .app
            .apply_chart_ctx_action(step, ChartCtxAction::DuplicateChart);
    }
    let seq_anchors: HashSet<_> = h_seq
        .app
        .wb
        .sheet(0)
        .charts
        .iter()
        .map(|c| c.anchor)
        .collect();
    assert_eq!(seq_anchors.len(), 5, "sequential duplicates must all have distinct anchors");

    // 3) Duplicating near sheet bottom-right boundary must stay within bounds and avoid overlap.
    let max_r = MAX_ROWS - 1;
    let max_c = MAX_COLS - 1;
    let mut h_edge = AppHarness::new();
    h_edge.app.wb = build_chart_wb((max_r - 12, max_c - 5, max_r, max_c));
    for _ in 0..3 {
        h_edge
            .app
            .apply_chart_ctx_action(0, ChartCtxAction::DuplicateChart);
    }
    let edge_anchors: Vec<_> = h_edge
        .app
        .wb
        .sheet(0)
        .charts
        .iter()
        .map(|c| c.anchor)
        .collect();
    assert_eq!(edge_anchors.len(), 4);
    let edge_unique: HashSet<_> = edge_anchors.iter().copied().collect();
    assert_eq!(
        edge_unique.len(),
        4,
        "boundary duplicates must still receive distinct anchors: {edge_anchors:?}"
    );
    for &(r1, c1, r2, c2) in &edge_anchors {
        assert!(
            r1 < r2 && r2 <= max_r && c1 < c2 && c2 <= max_c,
            "boundary duplicate anchor out of sheet bounds: {:?}",
            (r1, c1, r2, c2)
        );
        assert_eq!((r2 - r1, c2 - c1), (12, 5));
    }
}

// ============================================================================
// #1533: Radar style standard vs marker vs filled + empty default + 360/361
// ============================================================================

#[test]
fn m5p3c_1533_radar_style_standard_vs_marker_vs_filled_and_downsample_boundary() {
    let _env = TestEnv::new("m5p3c-1533");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0_f32, 420.0_f32));

    let render_radar = |style: &str, vals: Vec<f64>| -> (usize, usize, usize) {
        let chart = Chart {
            kind: ChartKind::Radar,
            legend: false,
            radar_style: style.to_owned(),
            series: vec![Series {
                name: "Score".into(),
                vals,
                cats: Vec::new(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut counts = (0usize, 0usize, 0usize);
        let _ = ctx.run(RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let shapes = build_chart_shapes(&painter, rect, &chart);
            counts = (
                count_circle_shapes(&shapes),
                count_path_shapes(&shapes),
                count_mesh_shapes(&shapes),
            );
        });
        counts
    };

    // Small 4-spoke radar:
    let small_vals = vec![45.0_f64, 63.0_f64, 38.0_f64, 34.0_f64];
    let (std_circles, std_paths, _) = render_radar("standard", small_vals.clone());
    assert_eq!(
        std_circles, 0,
        "radar_style='standard' must not draw vertex circle markers on canvas, got {std_circles}"
    );
    assert!(std_paths >= 1, "radar_style='standard' must still draw series outline path");

    let (mk_circles, mk_paths, _) = render_radar("marker", small_vals.clone());
    assert_eq!(
        mk_circles, 8,
        "radar_style='marker' must draw 4 vertex markers (fill+stroke = 8 circles), got {mk_circles}"
    );
    assert!(mk_paths >= 1);

    let (empty_circles, _, _) = render_radar("", small_vals.clone());
    assert_eq!(
        empty_circles, 8,
        "empty radar_style must preserve default marker compatibility (8 circles), got {empty_circles}"
    );

    let (filled_circles, _, filled_meshes) = render_radar("filled", small_vals);
    assert_eq!(filled_circles, 0, "radar_style='filled' must not draw vertex circles");
    assert!(filled_meshes >= 1, "radar_style='filled' must render filled polygon mesh");

    // 360 vs 361 downsample boundary (RADAR_MAX_SPOKES = 360):
    let vals_360: Vec<f64> = (0..360).map(|i| 10.0_f64 + (i % 50) as f64).collect();
    let vals_361: Vec<f64> = (0..361).map(|i| 10.0_f64 + (i % 50) as f64).collect();

    assert_eq!(
        render_radar("marker", vals_360.clone()).0,
        720,
        "360-spoke marker radar is at threshold and keeps markers (360*2=720 circles)"
    );
    assert_eq!(
        render_radar("", vals_360.clone()).0,
        720,
        "360-spoke empty-style radar keeps default markers"
    );
    assert_eq!(
        render_radar("standard", vals_360).0,
        0,
        "360-spoke standard radar must not draw vertex circles"
    );
    assert_eq!(
        render_radar("marker", vals_361.clone()).0,
        0,
        "361-spoke marker radar exceeds RADAR_MAX_SPOKES and must downsample without vertex circles"
    );
    assert_eq!(
        render_radar("", vals_361).0,
        0,
        "361-spoke empty-style radar exceeds RADAR_MAX_SPOKES and must downsample without vertex circles"
    );
}

// ============================================================================
// #1554: White-bg PNG / JPEG must blend translucent watermark over rendered pixels
// ============================================================================

#[test]
fn m5p3c_1554_white_bg_png_blends_watermark_over_rendered_cell_pixels() {
    let env = TestEnv::new("m5p3c-1554");

    let mut wb = Workbook::new_blank();
    let blue_fill = wb.styles.intern(CellStyle {
        fill: Some([10, 40, 200]),
        ..Default::default()
    });
    let sh = &mut wb.sheets[0];
    for c in 0..7u32 {
        sh.cols.set(c, 60.0_f32);
    }
    for r in 0..14u32 {
        sh.rows.set(r, 20.0_f32);
        for c in 0..7u32 {
            sh.set_style(r, c, blue_fill);
        }
    }

    let make_cfg = |fmt: ImageFormat, transparent_bg: bool, enable_wm: bool| {
        let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SelectionImage);
        cfg.format = fmt;
        cfg.transparent_bg = transparent_bg;
        cfg.jpeg_quality = 98;
        cfg.clarity = ClarityTier::X1;
        cfg.padding = PaddingPreset::None;
        cfg.show_gridlines = false;
        cfg.enable_watermark = enable_wm;
        cfg.watermark.text = "X".into();
        cfg.watermark.color = [220, 38, 38];
        cfg.watermark.opacity = 0.20_f32;
        cfg.watermark.font_size = 32.0_f32;
        cfg.watermark.angle_deg = 0.0_f32;
        cfg.watermark.tiled = false;
        cfg
    };

    let export_img = |book: &Workbook, name: &str, cfg: ImageExportConfig| -> image::RgbaImage {
        let path = env.path(name);
        let outcome = spawn_image_export(ImageExportRequest {
            doc_uid: 1554,
            book: book.clone(),
            sheet_idx: 0,
            sel_rects: vec![(0, 0, 11, 5)],
            needs_formula_refresh: false,
            config: cfg,
            dest: ExportDestination::SingleFile(SaveTarget::capture(&path).unwrap()),
            test_on_step: None,
        })
        .wait()
        .expect("export watermark test image");
        assert!(matches!(outcome, ImageExportOutcome::SingleFile { .. }));
        image::open(&path).expect("decode exported image").to_rgba8()
    };

    let img_none = export_img(&wb, "blue_none.png", make_cfg(ImageFormat::Png, false, false));
    let img_white = export_img(&wb, "blue_white.png", make_cfg(ImageFormat::Png, false, true));
    let img_trans = export_img(&wb, "blue_trans.png", make_cfg(ImageFormat::Png, true, true));
    let img_jpeg = export_img(&wb, "blue_white.jpg", make_cfg(ImageFormat::Jpeg, false, true));

    // Off control: every pixel stays pure blue [10, 40, 200, 255].
    let none_peak = img_none.pixels().max_by_key(|p| p[0]).unwrap().0;
    assert_eq!(none_peak, [10, 40, 200, 255]);

    // White-bg PNG over solid blue cell [10, 40, 200] with 20% red [220, 38, 38]:
    // Expected SRC_OVER interior color is ~[52, 40, 168], NOT white-preblended [248, 212, 212]!
    let changed = img_none
        .pixels()
        .zip(img_white.pixels())
        .filter(|(a, b)| a != b)
        .count();
    assert!(changed > 100, "watermark must render visible pixels, got {changed}");

    let white_peak = img_white.pixels().max_by_key(|p| p[0]).unwrap().0;
    let trans_peak = img_trans.pixels().max_by_key(|p| p[0]).unwrap().0;
    let jpeg_peak = img_jpeg.pixels().max_by_key(|p| p[0]).unwrap().0;

    assert!(
        (40..=70).contains(&white_peak[0])
            && (25..=55).contains(&white_peak[1])
            && (150..=185).contains(&white_peak[2])
            && white_peak[3] == 255,
        "white-bg PNG watermark over blue cell must blend with blue (~[52,40,168]), not white ([248,212,212]); got {white_peak:?}"
    );
    for ch in 0..3 {
        let diff = (i16::from(white_peak[ch]) - i16::from(trans_peak[ch])).abs();
        assert!(
            diff <= 8,
            "white-bg peak {white_peak:?} should match transparent-bg peak {trans_peak:?} over opaque blue cell"
        );
    }
    assert!(
        (36..=76).contains(&jpeg_peak[0]) && (144..=190).contains(&jpeg_peak[2]),
        "JPEG watermark over blue cell must also blend with blue (~[52,40,168]), got {jpeg_peak:?}"
    );

    // Control on plain white (unfilled) sheet: watermark blends over white to ~[248, 212, 212].
    let mut wb_plain = Workbook::new_blank();
    {
        let psh = &mut wb_plain.sheets[0];
        for c in 0..6u32 {
            psh.cols.set(c, 60.0_f32);
        }
        for r in 0..12u32 {
            psh.rows.set(r, 20.0_f32);
        }
        psh.set(
            0,
            0,
            Cell {
                value: Value::text(" "),
                formula: None,
            },
        );
    }
    let plain_img = export_img(
        &wb_plain,
        "plain_white.png",
        make_cfg(ImageFormat::Png, false, true),
    );
    let plain_min_g = plain_img.pixels().min_by_key(|p| p[1]).unwrap().0;
    assert!(
        plain_min_g[0] >= 238 && plain_min_g[1] <= 225 && plain_min_g[2] <= 225,
        "watermark over unfilled white cell must still blend to soft red over white (~[248,212,212]), got {plain_min_g:?}"
    );
}

// ============================================================================
// #1558: Batch export naming single-pass template token replacement
// ============================================================================

#[test]
fn m5p3c_1558_batch_export_naming_replaces_placeholders_single_pass() {
    let env = TestEnv::new("m5p3c-1558");

    // 1) Direct unit assertions on English, Chinese, repeated, and brace-wrapped tokens.
    assert_eq!(
        render_batch_filename_stem(
            "{sheet}-{workbook}-{page}-of-{total}",
            "Cost {page}",
            "FY{index}.xlsx",
            9,
            22,
            1,
            2,
        ),
        "Cost {page}-FY{index}.xlsx-09-of-22",
        "placeholders inside literal sheet/workbook names must never be re-expanded"
    );
    assert_eq!(
        render_batch_filename_stem(
            "{表名}_{工作簿}_{页码}_{总页数}_{序号}",
            "预算{页码}{工作簿}",
            "年度{序号}",
            3,
            12,
            2,
            15,
        ),
        "预算{页码}{工作簿}_年度{序号}_03_12_02",
        "Chinese tokens inside literal names must not be re-expanded"
    );
    assert_eq!(
        render_batch_filename_stem("{{page}}-{sheet}-{sheet}-{page}", "A{page}B", "Book", 4, 12, 1, 1),
        "{04}-A{page}B-A{page}B-04",
        "repeated tokens and literal outer braces must be handled in a single pass"
    );

    // 2) End-to-end estimate + batch export on a 22-page sheet whose sheet/workbook names contain tokens.
    let mut wb = Workbook::new_blank();
    wb.draft_title = Some("FY{index}".into());
    wb.sheets[0].name = "Cost {page}".into();
    wb.sheets[0].page.paper = 70;
    for r in 0..500u32 {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("Row{}", r + 1).into()),
                formula: None,
            },
        );
    }

    let out_dir = env.path("literal_batch");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::BatchPages);
    cfg.clarity = ClarityTier::X1;
    cfg.batch_name_template = "{sheet}-{workbook}-{page}-of-{total}".into();
    cfg.batch_page_range = "9,10".into();

    let plan = build_batch_plan(&wb, 0, &cfg).expect("build batch plan");
    let full_pages = plan.sheets[0].layout.total_pages();
    assert!(full_pages >= 10, "expected >= 10 pages, got {full_pages}");

    let est = compute_export_estimate(&wb, 0, &[], &cfg, Some(&out_dir));
    assert_eq!(
        est.sample_filename.as_deref(),
        Some(format!("Cost {{page}}-FY{{index}}.xlsx-09-of-{full_pages}.png").as_str()),
        "estimate sample filename must keep literal tokens in sheet/workbook names intact"
    );

    let outcome = spawn_image_export(ImageExportRequest {
        doc_uid: 1558,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg,
        dest: ExportDestination::BatchFolder(out_dir),
        test_on_step: None,
    })
    .wait()
    .expect("batch export with literal placeholders");

    let ImageExportOutcome::BatchFolder { folder, files, .. } = outcome else {
        panic!("expected BatchFolder outcome, got {outcome:?}");
    };
    assert_eq!(files, 2);
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            format!("Cost {{page}}-FY{{index}}.xlsx-09-of-{full_pages}.png"),
            format!("Cost {{page}}-FY{{index}}.xlsx-10-of-{full_pages}.png"),
        ],
        "exported batch filenames must preserve literal placeholders across all pages"
    );
}

// ============================================================================
// #1562: Custom page selection uses full sheet page count & zero-padding width
// ============================================================================

#[test]
fn m5p3c_1562_custom_page_selection_uses_full_sheet_total_and_padding() {
    let env = TestEnv::new("m5p3c-1562");

    let mut wb = Workbook::new_blank();
    wb.draft_title = Some("Daily_2026".into());
    wb.sheets[0].name = "Actual".into();
    wb.sheets[0].page.paper = 70;
    for r in 0..500u32 {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("Row{}", r + 1).into()),
                formula: None,
            },
        );
    }

    let make_cfg = |range: &str, tpl: &str| {
        let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::BatchPages);
        cfg.clarity = ClarityTier::X1;
        cfg.batch_scope = BatchScope::ActiveSheet;
        cfg.batch_page_range = range.into();
        cfg.batch_name_template = tpl.into();
        cfg
    };

    // 1) Selecting pages 9,10 out of a 22-page sheet: {page}/{total} use full sheet count (09/22, 10/22)
    //    while {index} uses selected batch count (1, 2).
    let dir_pair = env.path("pair");
    std::fs::create_dir_all(&dir_pair).unwrap();
    let cfg_pair = make_cfg("9,10", "{sheet}-{page}-of-{total}-idx{index}");
    let full_pages = build_batch_plan(&wb, 0, &cfg_pair)
        .expect("plan")
        .sheets[0]
        .layout
        .total_pages();
    assert!(full_pages >= 20, "expected >= 20 full pages, got {full_pages}");

    let est_pair = compute_export_estimate(&wb, 0, &[], &cfg_pair, Some(&dir_pair));
    assert_eq!(est_pair.batch_page_count, 2);
    assert_eq!(
        est_pair.sample_filename.as_deref(),
        Some(format!("Actual-09-of-{full_pages}-idx1.png").as_str()),
        "estimate must zero-pad page 9 to full sheet page count ({full_pages}), not selected count (2)"
    );

    let out_pair = spawn_image_export(ImageExportRequest {
        doc_uid: 1562,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_pair,
        dest: ExportDestination::BatchFolder(dir_pair),
        test_on_step: None,
    })
    .wait()
    .expect("batch export pair");
    let ImageExportOutcome::BatchFolder { folder, .. } = out_pair else {
        panic!("expected BatchFolder");
    };
    let mut pair_names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    pair_names.sort();
    assert_eq!(
        pair_names,
        vec![
            format!("Actual-09-of-{full_pages}-idx1.png"),
            format!("Actual-10-of-{full_pages}-idx2.png"),
        ],
        "sorted filenames must keep page 09 before page 10 using full sheet total"
    );

    // 2) Single high page selection ("10") out of full sheet must produce 10-of-{full_pages}, not 10-of-1.
    let dir_one = env.path("one");
    std::fs::create_dir_all(&dir_one).unwrap();
    let cfg_one = make_cfg("10", "{sheet}-{page}-of-{total}-idx{index}");
    let est_one = compute_export_estimate(&wb, 0, &[], &cfg_one, Some(&dir_one));
    assert_eq!(est_one.batch_page_count, 1);
    assert_eq!(
        est_one.sample_filename.as_deref(),
        Some(format!("Actual-10-of-{full_pages}-idx1.png").as_str()),
        "single selected page 10 must report 10-of-{full_pages}, never 10-of-1"
    );

    // 3) Cross-sheet WholeWorkbook: per-sheet {page}/{total} vs global zero-padded {index}.
    let mut wb_multi = Workbook::new_blank();
    wb_multi.sheets[0].name = "S1".into();
    wb_multi.sheets[0].page.paper = 70;
    for r in 0..160u32 {
        wb_multi.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("A{}", r + 1).into()),
                formula: None,
            },
        );
    }
    let mut s2 = Sheet::new("S2");
    s2.page.paper = 70;
    for r in 0..120u32 {
        s2.set(
            r,
            0,
            Cell {
                value: Value::Text(format!("B{}", r + 1).into()),
                formula: None,
            },
        );
    }
    wb_multi.sheets.push(s2);

    let dir_multi = env.path("multi");
    std::fs::create_dir_all(&dir_multi).unwrap();
    let mut cfg_multi =
        ImageExportConfig::from_sheet(&wb_multi.sheets[0], ImageExportMode::BatchPages);
    cfg_multi.clarity = ClarityTier::X1;
    cfg_multi.batch_scope = BatchScope::WholeWorkbook;
    cfg_multi.batch_name_template = "{sheet}-p{page}of{total}-i{index}".into();
    let plan_multi = build_batch_plan(&wb_multi, 0, &cfg_multi).expect("multi plan");
    let s1_pages = plan_multi.sheets[0].layout.total_pages();
    let s2_pages = plan_multi.sheets[1].layout.total_pages();
    assert!(
        s1_pages < 10 && s2_pages < 10 && s1_pages + s2_pages >= 10,
        "fixture must have <10 pages per sheet and >=10 pages total, got {s1_pages} + {s2_pages}"
    );
    let est_multi = compute_export_estimate(&wb_multi, 0, &[], &cfg_multi, Some(&dir_multi));
    assert_eq!(
        est_multi.sample_filename.as_deref(),
        Some(format!("S1-p1of{s1_pages}-i01.png").as_str()),
        "multi-sheet estimate must pad global index to batch total (>=10) while keeping per-sheet width"
    );

    // 4) Comment summary pages included in full sheet total.
    let mut wb_notes = Workbook::new_blank();
    wb_notes.sheets[0].name = "Notes".into();
    wb_notes.sheets[0].page.paper = 70;
    wb_notes.sheets[0].page.print_comments = 1;
    for r in 0..200u32 {
        wb_notes.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("N{}", r + 1).into()),
                formula: None,
            },
        );
    }
    for r in 0..30u32 {
        wb_notes.sheets[0].notes.insert(
            CellRef { row: r, col: 0 },
            Note {
                r,
                c: 0,
                author: "Auditor".into(),
                text: format!("Note item #{r} with audit remarks for pagination"),
            },
        );
    }
    let dir_notes = env.path("notes");
    std::fs::create_dir_all(&dir_notes).unwrap();
    let mut cfg_notes =
        ImageExportConfig::from_sheet(&wb_notes.sheets[0], ImageExportMode::BatchPages);
    cfg_notes.clarity = ClarityTier::X1;
    cfg_notes.batch_scope = BatchScope::ActiveSheet;
    cfg_notes.batch_name_template = "{sheet}-{page}-of-{total}".into();
    let plan_notes = build_batch_plan(&wb_notes, 0, &cfg_notes).expect("notes plan");
    assert!(
        plan_notes.sheets[0].comment_summary_count >= 1,
        "notes fixture must include at least 1 comment summary page"
    );
    let notes_total = plan_notes.sheets[0].layout.total_pages();
    assert!(notes_total >= 10, "notes total must be >= 10, got {notes_total}");
    let est_notes = compute_export_estimate(&wb_notes, 0, &[], &cfg_notes, Some(&dir_notes));
    assert_eq!(
        est_notes.sample_filename.as_deref(),
        Some(format!("Notes-01-of-{notes_total}.png").as_str())
    );
}

// ============================================================================
// #1578: Internal Paste event for floating picture preserves size & target bounds
// ============================================================================

#[test]
fn m5p3c_1578_internal_paste_floating_picture_preserves_size_and_target_within_bounds() {
    let env = TestEnv::new("m5p3c-1578");
    env.sc("SC_AUTO_SHARE", "0");

    let small_png = env.path("small_40x12.png");
    save_solid_png(&small_png, 40, 12, [50, 125, 31, 255]);
    let large_png = env.path("large_200x100.png");
    save_solid_png(&large_png, 200, 100, [31, 90, 200, 255]);

    let max_row = MAX_ROWS - 1;
    let max_col = MAX_COLS - 1;

    for (idx, (mode, target_cell, use_large)) in [
        ("twocell_mid", (10u32, 5u32), false),
        ("onecell_mid", (10, 5), false),
        ("absolute_mid", (10, 5), false),
        ("twocell_edge", (max_row, max_col), false),
        ("onecell_edge", (max_row, max_col), false),
        ("absolute_edge", (max_row, max_col), false),
        ("twocell_edge_large", (max_row, max_col), true),
        ("onecell_edge_large", (max_row, max_col), true),
        ("absolute_edge_large", (max_row, max_col), true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut h = AppHarness::new();
        h.app.sel = (1, 1);
        h.app.sel_end = (1, 1);
        let png_path = if use_large { &large_png } else { &small_png };
        h.app.insert_picture_file(png_path);

        let (want_w, want_h) = if use_large {
            (200.0_f32, 100.0_f32)
        } else {
            (40.0_f32, 12.0_f32)
        };
        let w_emu = px_to_emu(want_w);
        let h_emu = px_to_emu(want_h);
        {
            let sh = h.app.wb.sheet_mut(0);
            let x1 = px_to_emu(sh.cols.pos(1));
            let y1 = px_to_emu(sh.rows.pos(1));
            let mut p = sh.pictures[0].clone();
            if mode.starts_with("onecell") {
                p.placement = PicturePlacement::OneCell {
                    width_emu: w_emu,
                    height_emu: h_emu,
                };
                p.reconcile_rect_for_sheet(sh);
            } else if mode.starts_with("absolute") {
                p.placement = PicturePlacement::Absolute {
                    x_emu: x1,
                    y_emu: y1,
                    width_emu: w_emu,
                    height_emu: h_emu,
                };
                p.reconcile_rect_for_sheet(sh);
            }
            sh.pictures[0] = p;
        }

        let _ = h.run(vec![]);
        assert!(h.app.copy_picture_at(0), "{mode}: copy_picture_at failed");
        h.app.clear_canvas_focus();
        h.app.sel = target_cell;
        h.app.sel_end = target_cell;
        let _ = h.run(vec![]);
        let _ = h.run(vec![Event::Paste(String::new())]);

        let sh = h.app.wb.sheet(0);
        assert_eq!(sh.pictures.len(), 2, "{mode}: paste must append second picture");
        let p0 = &sh.pictures[0];
        let p1 = &sh.pictures[1];
        let (x0, y0, x1, y1) = p1.bounds_px(&sh.cols, &sh.rows);
        let (p0_x0, p0_y0, _, _) = p0.bounds_px(&sh.cols, &sh.rows);

        assert!(
            p1.rect.0 <= max_row
                && p1.rect.2 <= max_row
                && p1.rect.1 <= max_col
                && p1.rect.3 <= max_col,
            "{mode}: pasted rect {:?} overflows sheet bounds ({max_row}, {max_col})",
            p1.rect
        );
        assert!(
            (x0 - p0_x0).abs() > 10.0_f32 || (y0 - p0_y0).abs() > 10.0_f32,
            "{mode}: pasted picture at ({x0}, {y0}) must not overlap source at ({p0_x0}, {p0_y0})"
        );
        assert!(
            ((x1 - x0) - want_w).abs() <= 2.5_f32 && ((y1 - y0) - want_h).abs() <= 2.5_f32,
            "{mode}: pasted picture must preserve display size {want_w}x{want_h}, got {}x{} (rect={:?})",
            x1 - x0,
            y1 - y0,
            p1.rect
        );

        if !use_large {
            let exp_x = sh.cols.pos(target_cell.1);
            let exp_y = sh.rows.pos(target_cell.0);
            assert!(
                (x0 - exp_x).abs() <= 2.5_f32 && (y0 - exp_y).abs() <= 2.5_f32,
                "{mode}: pasted origin ({x0}, {y0}) must match target cell {target_cell:?} ({exp_x}, {exp_y})"
            );
        }

        // Save + reload .xlsx roundtrip
        let path = env.path(&format!("paste_{idx}_{mode}.xlsx"));
        xlsx::save_atomic(&path, &h.app.wb).expect("save pasted picture workbook");
        let reopened = xlsx::load(&path).expect("reload pasted picture workbook");
        let rsh = reopened.sheet(0);
        assert_eq!(rsh.pictures.len(), 2, "{mode}: disk roundtrip picture count");
        let rp1 = &rsh.pictures[1];
        let (rx0, ry0, rx1, ry1) = rp1.bounds_px(&rsh.cols, &rsh.rows);
        assert!(
            rp1.rect.0 <= max_row
                && rp1.rect.2 <= max_row
                && rp1.rect.1 <= max_col
                && rp1.rect.3 <= max_col,
            "{mode}: reopened rect {:?} out of sheet bounds",
            rp1.rect
        );
        if !use_large {
            assert!(
                ((rx1 - rx0) - want_w).abs() <= 2.5_f32 && ((ry1 - ry0) - want_h).abs() <= 2.5_f32,
                "{mode}: reopened size must stay {want_w}x{want_h}, got {}x{}",
                rx1 - rx0,
                ry1 - ry0
            );
            assert!(
                (rx0 - p0_x0).abs() > 10.0_f32 || (ry0 - p0_y0).abs() > 10.0_f32,
                "{mode}: reopened picture ({rx0}, {ry0}) must not overlap source ({p0_x0}, {p0_y0})"
            );
        }
    }
}

// ============================================================================
// #1594: Image viewer Fit-to-window (initial & 0 key) allows scale < 10%
// ============================================================================

#[test]
fn m5p3c_1594_image_viewer_fit_to_window_allows_scale_below_10_percent() {
    let _env = TestEnv::new("m5p3c-1594");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let tex = ctx.load_texture(
        "m5p3c-1594-tex",
        egui::ColorImage::new([2, 2], Color32::from_rgb(40, 128, 15)),
        egui::TextureOptions::LINEAR,
    );
    let tex_id = tex.id();

    let run_viewer = |modal: &mut ImageViewerModal,
                      view: &ImageViewerView,
                      key: Option<Key>|
     -> (Rect, Rect, Vec<String>) {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0_f32, 750.0_f32));
        if let Some(k) = key {
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    events: vec![Event::Key {
                        key: k,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |c| {
                    let _ = modal.show(c, view);
                },
            );
            let _ = ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    events: vec![Event::Key {
                        key: k,
                        physical_key: None,
                        pressed: false,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |c| {
                    let _ = modal.show(c, view);
                },
            );
        }
        let _ = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |c| {
                let _ = modal.show(c, view);
            },
        );
        let out = ctx.run(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |c| {
                let _ = modal.show(c, view);
            },
        );
        let (bbox, clip) = find_textured_mesh_bounds(&out, tex_id).unwrap_or_else(|| {
            panic!(
                "viewer must draw image mesh (tex={tex_id:?}, shapes={})",
                out.shapes.len()
            )
        });
        let pcts = collect_percent_labels(&out);
        (bbox, clip, pcts)
    };

    let make_view = |natural_size: (u32, u32), base_rot_deg: f32| ImageViewerView {
        title: "WideTest".into(),
        badge_label: "Floating".into(),
        ext: "png".into(),
        byte_len: Some(1024),
        natural_size: Some(natural_size),
        crop: [0.0_f32; 4],
        base_rot_deg,
        flip: [false, false],
        media: ImageViewerMedia::Ready {
            texture_id: tex_id,
            natural_size,
        },
        can_move_to_floating: false,
        can_extract_to_floating: false,
        float_disabled_reason: None,
        can_embed_to_cell: true,
        embed_disabled_reason: None,
        is_cell_image: false,
        has_exportable_bytes: true,
        gallery_pos: Some((1, 1)),
    };

    // 1) Ultra-wide 15000x60: initial open & after 1 -> + -> 0 must fit completely inside clip rect (<10%).
    for (case_name, dims, rot_deg, press_r) in [
        ("ultra_wide", (15_000u32, 60u32), 0.0_f32, false),
        ("ultra_tall", (60u32, 15_000u32), 0.0_f32, false),
        ("rotated_base_90", (15_000u32, 60u32), 90.0_f32, false),
        ("rotated_key_r", (15_000u32, 60u32), 0.0_f32, true),
    ] {
        let mut modal = ImageViewerModal::new(
            1,
            ImageViewerTarget::Floating {
                sheet: 0,
                index: 0,
                part: "xl/media/wide.png".into(),
                name: case_name.into(),
            },
            0,
        );
        let view = make_view(dims, rot_deg);
        if press_r {
            let _ = run_viewer(&mut modal, &view, Some(Key::R));
        }
        let (bbox_init, clip_init, pcts_init) = run_viewer(&mut modal, &view, None);
        assert!(
            bbox_init.width() <= clip_init.width() + 0.5_f32
                && bbox_init.height() <= clip_init.height() + 0.5_f32,
            "{case_name}: initial Fit-to-window must keep whole image inside viewport clip {:?}, got bbox {:?} (pcts={pcts_init:?})",
            clip_init.size(),
            bbox_init.size()
        );
        let vis_init = bbox_init.intersect(clip_init);
        assert!(
            (vis_init.width() - bbox_init.width()).abs() <= 1.0_f32
                && (vis_init.height() - bbox_init.height()).abs() <= 1.0_f32,
            "{case_name}: initial Fit-to-window must not clip any side of image"
        );
        assert!(
            pcts_init.iter().all(|s| s != "10%"),
            "{case_name}: ultra-sized fit zoom must not be clamped to 10% floor: {pcts_init:?}"
        );

        // Press '1' (100% actual size) -> '+' (125%) -> '0' (Fit to window again).
        let (bbox_100, _, pcts_100) = run_viewer(&mut modal, &view, Some(Key::Num1));
        assert!(
            pcts_100.iter().any(|s| s == "100%"),
            "{case_name}: '1' must switch to 100%, got {pcts_100:?}"
        );
        assert!(
            bbox_100.width().max(bbox_100.height()) > 10_000.0_f32,
            "{case_name}: 100% actual size must render full 15000px extent, got {:?}",
            bbox_100.size()
        );
        let _ = run_viewer(&mut modal, &view, Some(Key::Plus));
        let (bbox_fit, clip_fit, pcts_fit) = run_viewer(&mut modal, &view, Some(Key::Num0));
        assert!(
            bbox_fit.width() <= clip_fit.width() + 0.5_f32
                && bbox_fit.height() <= clip_fit.height() + 0.5_f32,
            "{case_name}: pressing '0' must return to exact Fit-to-window inside clip {:?}, got {:?} (pcts={pcts_fit:?})",
            clip_fit.size(),
            bbox_fit.size()
        );
        assert!(
            pcts_fit.iter().all(|s| s != "10%"),
            "{case_name}: pressing '0' must not clamp fit scale to 10%: {pcts_fit:?}"
        );
    }

    // 2) Normal control (3000x60): fits comfortably at ~27% and stays inside clip rect.
    let mut modal_ctrl = ImageViewerModal::new(
        2,
        ImageViewerTarget::Floating {
            sheet: 0,
            index: 0,
            part: "xl/media/ctrl.png".into(),
            name: "ctrl".into(),
        },
        0,
    );
    let view_ctrl = make_view((3000, 60), 0.0_f32);
    let (bbox_ctrl, clip_ctrl, pcts_ctrl) = run_viewer(&mut modal_ctrl, &view_ctrl, None);
    assert!(bbox_ctrl.width() <= clip_ctrl.width() + 0.5_f32);
    assert!(
        pcts_ctrl.iter().any(|s| s == "27%"),
        "3000x60 control should fit at 27%, got {pcts_ctrl:?}"
    );
}
