#![cfg(test)]

use super::*;
use crate::ctx_menu_ops::{CtxAct, CtxRow, HeadCtxMenuInput, build_head_ctx_menu_rows};
use crate::grid::{CellRenderCtx, CellTextInsets};
use crate::grid_render_cache::{
    BatchRecorder, MergeCache, PreparedText, QuadrantBorderBuilder, Rules,
};
use crate::selection_index::{CellRect, SelectionIndex, SelectionIndexKey};
use crate::spotlight::{
    AxisStrip, SpotlightMode, SpotlightSelection, VisibleCellSpan, compute_spotlight_quads,
};
use crate::structural_ops::{
    MAX_FREEZE_COLS, MAX_FREEZE_ROWS, apply_undo, effective_freeze_panes, freeze_to_axis,
    unfreeze_panes,
};
use crate::test_env::TestEnv;
use crate::wps_menus::LiveStylePreview;
use eframe::egui::{self, Color32, Pos2, Rect, Shape, Vec2};
use sheetcore::model::{Cell, Value};
use sheetcore::style::{Border, BorderSide, CellStyle};
use sheetcore::sync::MAX_ROWS;
use sheetcore::table::{Table, table_style_palette};
use std::collections::{HashMap, HashSet};

fn new_test_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app
}

fn new_render_ctx() -> egui::Context {
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |_| {});
    ctx
}

fn find_ctx_row<'a>(rows: &'a [CtxRow], target: CtxAct) -> Option<&'a CtxRow> {
    for row in rows {
        if row.act == Some(target) {
            return Some(row);
        }
        if let Some(found) = find_ctx_row(&row.children, target) {
            return Some(found);
        }
    }
    None
}

fn make_cell_render_ctx<'a>(
    app: &'a SheetApp,
    painter: &'a egui::Painter,
    error_marks: &'a HashSet<(u32, u32)>,
    locks: &'a sheetcore::sync::LockTable,
    cf_map: &'a HashMap<(u32, u32), sheetcore::cf::Overlay>,
    live_preview: Option<&'a LiveStylePreview>,
    preview_table_rect: Option<(u32, u32, u32, u32, bool)>,
) -> CellRenderCtx<'a> {
    CellRenderCtx {
        wb: &app.wb,
        sheet_idx: 0,
        layout_zoom: 1.0,
        font_zoom: 1.0,
        paint_scale: 1.0,
        show_formulas: false,
        text_spill: true,
        tabular_nums: false,
        ec_bg: false,
        ec_color: Color32::GREEN,
        error_marks,
        net_site: None,
        locks,
        has_notes: false,
        has_spanned_links: false,
        cf_map,
        grid_pal: theme::palette_for(theme::AppTheme::Light),
        painter,
        live_preview,
        preview_rects: &[],
        preview_table_rect,
    }
}

fn collect_shapes_recursive(
    shape: &Shape,
    clip: Rect,
    texts: &mut Vec<(String, Rect, Rect)>,
    hlines: &mut Vec<(f32, f32, f32)>,
) {
    match shape {
        Shape::Text(ts) => {
            let bounds = ts.galley.rect.translate(ts.pos.to_vec2());
            texts.push((ts.galley.text().to_owned(), bounds, clip));
        }
        Shape::LineSegment { points: [a, b], .. } => {
            if (a.y - b.y).abs() <= 0.5 && (b.x - a.x).abs() > 0.5 {
                let x0 = a.x.min(b.x);
                let x1 = a.x.max(b.x);
                hlines.push((x0, x1, a.y));
            }
        }
        Shape::Vec(v) => {
            for child in v {
                collect_shapes_recursive(child, clip, texts, hlines);
            }
        }
        _ => {}
    }
}

// ============================================================================
// #515: Freeze commands & header menu must enforce normal-view display limits
// ============================================================================

#[test]
fn m5p3c_515_freeze_commands_and_header_menu_enforce_view_display_limits() {
    let _env = TestEnv::new("m5p3c-515-freeze-limit");
    let ctx = egui::Context::default();
    let mut app = new_test_app(&ctx);

    // 1) Boundary 50 columns (AX = idx 49) succeeds and matches effective_freeze_panes.
    freeze_to_axis(&mut *app, true, MAX_FREEZE_COLS - 1);
    assert_eq!(app.wb.sheet(0).freeze, Some((0, MAX_FREEZE_COLS)));
    assert_eq!(
        effective_freeze_panes(0, app.wb.sheet(0).freeze),
        (0, MAX_FREEZE_COLS)
    );
    let depth_after_50 = app.undo.depth();

    // 2) Over-limit 51 columns (AY = idx 50) must be rejected without diverging from display cap.
    freeze_to_axis(&mut *app, true, MAX_FREEZE_COLS);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((0, MAX_FREEZE_COLS)),
        "51-col freeze must not record a value above effective_freeze_panes cap"
    );
    assert_eq!(
        app.undo.depth(),
        depth_after_50,
        "rejected 51-col freeze must not push an undo entry"
    );
    assert_eq!(
        effective_freeze_panes(0, app.wb.sheet(0).freeze),
        (0, MAX_FREEZE_COLS)
    );
    assert!(
        !app.status.contains("51"),
        "status must not claim 51 frozen columns: {}",
        app.status
    );

    // 3) Boundary 200 rows (idx 199) succeeds while preserving 50 frozen columns.
    freeze_to_axis(&mut *app, false, MAX_FREEZE_ROWS - 1);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((MAX_FREEZE_ROWS, MAX_FREEZE_COLS))
    );
    assert_eq!(
        effective_freeze_panes(0, app.wb.sheet(0).freeze),
        (MAX_FREEZE_ROWS, MAX_FREEZE_COLS)
    );
    let depth_after_200 = app.undo.depth();

    // 4) Over-limit 201 rows (idx 200) must be rejected cleanly.
    freeze_to_axis(&mut *app, false, MAX_FREEZE_ROWS);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((MAX_FREEZE_ROWS, MAX_FREEZE_COLS)),
        "201-row freeze must not record a value above effective_freeze_panes cap"
    );
    assert_eq!(
        app.undo.depth(),
        depth_after_200,
        "rejected 201-row freeze must not push an undo entry"
    );
    assert!(
        !app.status.contains("201"),
        "status must not claim 201 frozen rows: {}",
        app.status
    );

    // 5) Ribbon FreezePanes enforces the same (200, 50) boundary.
    unfreeze_panes(&mut *app);
    assert_eq!(app.wb.sheet(0).freeze, None);
    app.sel = (MAX_FREEZE_ROWS, MAX_FREEZE_COLS);
    app.sel_end = app.sel;
    app.ribbon_action("FreezePanes", &ctx);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((MAX_FREEZE_ROWS, MAX_FREEZE_COLS))
    );
    let depth_before_ribbon_over = app.undo.depth();

    app.sel = (MAX_FREEZE_ROWS + 1, 1);
    app.sel_end = app.sel;
    app.ribbon_action("FreezePanes", &ctx);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((MAX_FREEZE_ROWS, MAX_FREEZE_COLS)),
        "FreezePanes at row > 200 must be rejected"
    );
    assert_eq!(app.undo.depth(), depth_before_ribbon_over);

    app.sel = (1, MAX_FREEZE_COLS + 1);
    app.sel_end = app.sel;
    app.ribbon_action("FreezePanes", &ctx);
    assert_eq!(
        app.wb.sheet(0).freeze,
        Some((MAX_FREEZE_ROWS, MAX_FREEZE_COLS)),
        "FreezePanes at col > 50 must be rejected"
    );
    assert_eq!(app.undo.depth(), depth_before_ribbon_over);

    // 6) Header context menu enables 50th col / 200th row and disables 51st col / 201st row.
    let mut col_ok = HeadCtxMenuInput::default_for(true);
    col_ok.clicked_idx = MAX_FREEZE_COLS - 1;
    let col_ok_rows = build_head_ctx_menu_rows(&col_ok);
    assert!(
        find_ctx_row(&col_ok_rows, CtxAct::FreezeToCol)
            .expect("FreezeToCol row")
            .enabled
    );

    let mut col_over = HeadCtxMenuInput::default_for(true);
    col_over.clicked_idx = MAX_FREEZE_COLS;
    let col_over_rows = build_head_ctx_menu_rows(&col_over);
    assert!(
        !find_ctx_row(&col_over_rows, CtxAct::FreezeToCol)
            .expect("FreezeToCol row")
            .enabled,
        "FreezeToCol at col 51 must be disabled in header context menu"
    );

    let mut row_ok = HeadCtxMenuInput::default_for(false);
    row_ok.clicked_idx = MAX_FREEZE_ROWS - 1;
    let row_ok_rows = build_head_ctx_menu_rows(&row_ok);
    assert!(
        find_ctx_row(&row_ok_rows, CtxAct::FreezeToRow)
            .expect("FreezeToRow row")
            .enabled
    );

    let mut row_over = HeadCtxMenuInput::default_for(false);
    row_over.clicked_idx = MAX_FREEZE_ROWS;
    let row_over_rows = build_head_ctx_menu_rows(&row_over);
    assert!(
        !find_ctx_row(&row_over_rows, CtxAct::FreezeToRow)
            .expect("FreezeToRow row")
            .enabled,
        "FreezeToRow at row 201 must be disabled in header context menu"
    );
}

// ============================================================================
// #571: 2D Cartesian copy marching ants must stay visible after horizontal scroll & freeze
// ============================================================================

#[test]
fn m5p3c_571_2d_copy_outline_visible_keeps_all_rects_across_scroll_and_freeze() {
    let _env = TestEnv::new("m5p3c-571-copy-outline");
    let ctx = egui::Context::default();
    let mut app = new_test_app(&ctx);

    // 2D Cartesian selection: A1, F1, A3, F3.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(0, 5, 0, 5), (2, 0, 2, 0), (2, 5, 2, 5)];
    app.doc.view.bump_extra_sel_rev();
    app.clip_copy(false, &ctx);

    let clip = app.clipboard.clip.as_ref().expect("2D copy clip");
    let outline = &app.clipboard.clip_outline;

    // Scrolled horizontally to col F: BOTH F1 and F3 must be visible.
    assert_eq!(
        outline.visible(clip.rect, &[0, 1, 2], &[5], &[], &[]),
        vec![(0, 5, 0, 5), (2, 5, 2, 5)],
        "scrolling to col F must return both F1 and F3"
    );
    // At col A only: ONLY A1 and A3 should be returned (not offscreen F1).
    assert_eq!(
        outline.visible(clip.rect, &[0, 1, 2], &[0], &[], &[]),
        vec![(0, 0, 0, 0), (2, 0, 2, 0)],
        "viewport at col A must return A1 and A3 without offscreen col F rects"
    );
    // Frozen top row 0 + scrolled body row 2 + scrolled horizontally to col F: both F1 and F3 visible.
    assert_eq!(
        outline.visible(clip.rect, &[2], &[5], &[0], &[]),
        vec![(0, 5, 0, 5), (2, 5, 2, 5)],
        "frozen top row + horizontal scroll to col F must keep both F1 and F3"
    );
    // Frozen col A + scrolled horizontally to col F + rows 0..=2: all four blocks visible.
    assert_eq!(
        outline.visible(clip.rect, &[0, 1, 2], &[5], &[], &[0]),
        vec![(0, 0, 0, 0), (0, 5, 0, 5), (2, 0, 2, 0), (2, 5, 2, 5)],
        "frozen col A + body col F must show all four 2D blocks"
    );

    // 1D horizontal selection control: A1 + F1.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(0, 5, 0, 5)];
    app.doc.view.bump_extra_sel_rev();
    app.clip_copy(false, &ctx);
    let clip_h = app.clipboard.clip.as_ref().expect("1D horizontal clip");
    assert_eq!(
        app.clipboard
            .clip_outline
            .visible(clip_h.rect, &[0], &[5], &[], &[]),
        vec![(0, 5, 0, 5)]
    );

    // 1D vertical selection control: A1 + A3 (including empty col slices used by legacy callers).
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(2, 0, 2, 0)];
    app.doc.view.bump_extra_sel_rev();
    app.clip_copy(false, &ctx);
    let clip_v = app.clipboard.clip.as_ref().expect("1D vertical clip");
    assert_eq!(
        app.clipboard
            .clip_outline
            .visible(clip_v.rect, &[2], &[], &[0], &[]),
        vec![(0, 0, 0, 0), (2, 0, 2, 0)]
    );
}

// ============================================================================
// #1029: Spotlight cutouts must be invariant under multi-selection order
// ============================================================================

#[test]
fn m5p3c_1029_spotlight_multi_selection_order_independent_for_rows_cols_and_crosshair() {
    let uniform_strip = |start: u32, count: u32, origin: f32, step: f32| AxisStrip {
        clip_lo: origin,
        clip_hi: origin + count as f32 * step,
        cells: (0..count)
            .map(|i| VisibleCellSpan {
                idx: start + i,
                lo: origin + i as f32 * step,
                hi: origin + (i + 1) as f32 * step,
            })
            .collect(),
    };
    let point_covered = |quads: &[(Rect, Vec<Rect>)], p: Pos2| {
        quads
            .iter()
            .any(|(clip, rs)| clip.contains(p) && rs.iter().any(|r| r.contains(p)))
    };
    let assert_pairwise_disjoint = |quads: &[(Rect, Vec<Rect>)]| {
        let all: Vec<Rect> = quads.iter().flat_map(|(_, rs)| rs.iter().copied()).collect();
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                let inter = all[i].intersect(all[j]);
                assert!(
                    inter.width() <= 0.5 || inter.height() <= 0.5,
                    "overlapping spotlight quads: {:?} vs {:?}",
                    all[i],
                    all[j]
                );
            }
        }
    };
    let build_index = |primary: CellRect, extra: &[CellRect]| {
        let key = SelectionIndexKey::compute(1, 0, primary, 1, extra);
        SelectionIndex::build(key, extra, false, |_, _| None, |r| r)
    };

    let x = [uniform_strip(0, 6, 0.0, 72.0)]; // cols A..F
    let y = [uniform_strip(0, 6, 0.0, 22.0)]; // rows 1..6
    let center = |r: u32, c: u32| Pos2::new(c as f32 * 72.0 + 36.0, r as f32 * 22.0 + 11.0);

    // 1) Rows mode: B2 + D2 in both selection orders.
    for (primary, extra, tag) in [
        ((1, 1, 1, 1), vec![(1, 3, 1, 3)], "B2 then D2"),
        ((1, 3, 1, 3), vec![(1, 1, 1, 1)], "D2 then B2"),
    ] {
        let idx = build_index(primary, &extra);
        let sel = SpotlightSelection {
            primary,
            active_block: primary,
            extra_index: Some(&idx),
        };
        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Rows);
        assert_pairwise_disjoint(&quads);
        let cov = [
            point_covered(&quads, center(1, 1)),
            point_covered(&quads, center(1, 2)),
            point_covered(&quads, center(1, 3)),
        ];
        assert_eq!(
            cov,
            [false, true, false],
            "Rows spotlight ({tag}) must cut out both B2 and D2"
        );
        assert!(point_covered(&quads, center(1, 0)));
        assert!(point_covered(&quads, center(1, 4)));
    }

    // 2) Cols mode: B2 + B4 in both selection orders.
    for (primary, extra, tag) in [
        ((1, 1, 1, 1), vec![(3, 1, 3, 1)], "B2 then B4"),
        ((3, 1, 3, 1), vec![(1, 1, 1, 1)], "B4 then B2"),
    ] {
        let idx = build_index(primary, &extra);
        let sel = SpotlightSelection {
            primary,
            active_block: primary,
            extra_index: Some(&idx),
        };
        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Cols);
        assert_pairwise_disjoint(&quads);
        let cov = [
            point_covered(&quads, center(1, 1)),
            point_covered(&quads, center(2, 1)),
            point_covered(&quads, center(3, 1)),
        ];
        assert_eq!(
            cov,
            [false, true, false],
            "Cols spotlight ({tag}) must cut out both B2 and B4"
        );
        assert!(point_covered(&quads, center(0, 1)));
        assert!(point_covered(&quads, center(4, 1)));
    }

    // 3) Crosshair mode: same-row cells AND multi-whole-column selections in reversed order.
    for (primary, extra, tag) in [
        ((1, 1, 1, 1), vec![(1, 3, 1, 3)], "crosshair B2 then D2"),
        ((1, 3, 1, 3), vec![(1, 1, 1, 1)], "crosshair D2 then B2"),
    ] {
        let idx = build_index(primary, &extra);
        let sel = SpotlightSelection {
            primary,
            active_block: primary,
            extra_index: Some(&idx),
        };
        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&quads);
        assert!(!point_covered(&quads, center(1, 1)), "{tag}: B2 cut out");
        assert!(point_covered(&quads, center(1, 2)), "{tag}: C2 lit");
        assert!(!point_covered(&quads, center(1, 3)), "{tag}: D2 cut out");
        assert!(point_covered(&quads, center(0, 1)), "{tag}: B1 lit");
        assert!(point_covered(&quads, center(0, 3)), "{tag}: D1 lit");
    }

    let whole_b: CellRect = (0, 1, MAX_ROWS - 1, 1);
    let whole_d: CellRect = (0, 3, MAX_ROWS - 1, 3);
    for (primary, active, extra, tag) in [
        (whole_b, (0, 1, 0, 1), vec![whole_d], "whole col B then D"),
        (whole_d, (0, 3, 0, 3), vec![whole_b], "whole col D then B"),
    ] {
        let idx = build_index(primary, &extra);
        let sel = SpotlightSelection {
            primary,
            active_block: active,
            extra_index: Some(&idx),
        };
        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&quads);
        assert!(
            !point_covered(&quads, center(3, 1)),
            "{tag}: selected whole col B must not be shaded"
        );
        assert!(
            !point_covered(&quads, center(3, 3)),
            "{tag}: selected whole col D must not be shaded"
        );
    }
}

// ============================================================================
// #1105: Distributed alignment underline & strikethrough span distributed glyphs
// ============================================================================

#[test]
fn m5p3c_1105_distributed_alignment_decorations_span_first_to_last_glyph_in_retained_and_direct_paths() {
    let _env = TestEnv::new("m5p3c-1105-distributed-deco");
    let ctx = new_render_ctx();
    let mut app = new_test_app(&ctx);

    let wide_sid = app.wb.styles.intern(CellStyle {
        halign: 5,
        underline: true,
        double_underline: true,
        strikethrough: true,
        ..CellStyle::default()
    });
    let narrow_sid = app.wb.styles.intern(CellStyle {
        halign: 5,
        underline: true,
        double_underline: false,
        strikethrough: true,
        ..CellStyle::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(0, 240.0);
        sh.cols.set(1, 18.0);
        sh.set(0, 0, Cell { value: Value::text("AB"), formula: None });
        sh.set_style(0, 0, wide_sid);
        sh.set(0, 1, Cell { value: Value::text("AB"), formula: None });
        sh.set_style(0, 1, narrow_sid);
    }

    let wide_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(240.0, 24.0));
    let narrow_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(18.0, 24.0));

    // Path A: Retained cell build + emit.
    let painter = ctx.layer_painter(egui::LayerId::background());
    let error_marks = HashSet::new();
    let locks = sheetcore::sync::LockTable::new(30_000);
    let cf_map = HashMap::new();
    let rc = make_cell_render_ctx(&app, &painter, &error_marks, &locks, &cf_map, None, None);
    let mut caches = Rules::default();

    let wide_entry = SheetApp::build_prepared_cell(&rc, &mut caches, wide_rect, 0, 0, None);
    let mut fills = egui::Mesh::default();
    let mut text_rec = BatchRecorder::default();
    let mut border_builder = QuadrantBorderBuilder::default();
    let mut extra_sparks = Vec::new();
    let mut extra_icons = Vec::new();
    SheetApp::emit_prepared_cell(
        &rc,
        &wide_entry,
        wide_rect,
        wide_rect,
        wide_rect,
        0,
        0,
        &mut fills,
        &mut text_rec,
        &mut border_builder,
        &mut extra_sparks,
        &mut extra_icons,
    );

    let mut ret_texts = Vec::new();
    let mut ret_lines = Vec::new();
    for (clip, shapes) in text_rec
        .primary
        .iter()
        .chain(text_rec.batches.iter())
        .chain(text_rec.overlays.iter())
    {
        for s in shapes {
            collect_shapes_recursive(s, *clip, &mut ret_texts, &mut ret_lines);
        }
    }
    assert_eq!(ret_texts.len(), 2, "expected 2 distributed glyphs in retained path");
    let ret_first_x = ret_texts
        .iter()
        .map(|(_, b, _)| b.min.x)
        .fold(f32::INFINITY, f32::min);
    let ret_last_x = ret_texts
        .iter()
        .map(|(_, b, _)| b.max.x)
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        ret_last_x - ret_first_x > 200.0,
        "glyphs must be distributed across 240pt cell: [{ret_first_x}, {ret_last_x}]"
    );
    assert_eq!(
        ret_lines.len(),
        3,
        "expected double underline (2) + strikethrough (1) in retained path"
    );
    for &(x0, x1, y) in &ret_lines {
        assert!(
            (x0 - ret_first_x).abs() <= 1.0 && (x1 - ret_last_x).abs() <= 1.0,
            "retained decoration line at y={y} [{x0}, {x1}] must span distributed glyphs [{ret_first_x}, {ret_last_x}]"
        );
    }

    // Narrow column control: falls back to single galley and decorations match its span.
    let narrow_entry = SheetApp::build_prepared_cell(&rc, &mut caches, narrow_rect, 0, 1, None);
    assert!(
        matches!(narrow_entry.text, PreparedText::Single { .. }),
        "narrow column should fall back to non-distributed single galley"
    );

    // Path B: Direct paint_cell path.
    let direct_rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(240.0, 24.0));
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 120.0))),
        ..Default::default()
    };
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let mut dump = Vec::new();
                app.paint_cell(ui.painter(), direct_rect, 0, 0, None, None, false, &mut dump);
            });
    });
    let mut dir_texts = Vec::new();
    let mut dir_lines = Vec::new();
    for cs in &out.shapes {
        collect_shapes_recursive(&cs.shape, cs.clip_rect, &mut dir_texts, &mut dir_lines);
    }
    assert_eq!(dir_texts.len(), 2, "expected 2 distributed glyphs in direct paint_cell path");
    let dir_first_x = dir_texts
        .iter()
        .map(|(_, b, _)| b.min.x)
        .fold(f32::INFINITY, f32::min);
    let dir_last_x = dir_texts
        .iter()
        .map(|(_, b, _)| b.max.x)
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        dir_last_x - dir_first_x > 200.0,
        "direct path glyphs must distribute across 240pt cell: [{dir_first_x}, {dir_last_x}]"
    );
    assert_eq!(
        dir_lines.len(),
        3,
        "expected double underline (2) + strikethrough (1) in direct paint_cell path"
    );
    for &(x0, x1, y) in &dir_lines {
        assert!(
            (x0 - dir_first_x).abs() <= 1.0 && (x1 - dir_last_x).abs() <= 1.0,
            "direct decoration line at y={y} [{x0}, {x1}] must span distributed glyphs [{dir_first_x}, {dir_last_x}]"
        );
    }
}

// ============================================================================
// #1139: Right-aligned number & text indent shifts right edge consistently
// ============================================================================

#[test]
fn m5p3c_1139_right_aligned_number_indent_shifts_right_edge_and_matches_overflow_threshold() {
    let env = TestEnv::new("m5p3c-1139-right-indent");
    let ctx = new_render_ctx();
    let mut app = new_test_app(&ctx);

    let explicit_right_sid = app.wb.styles.intern(CellStyle {
        halign: 3,
        indent: 2,
        ..CellStyle::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.cols.set(0, 240.0);
        sh.cols.set(1, 240.0);
        sh.set(0, 0, Cell { value: Value::Number(12345.0), formula: None });
        sh.set(0, 1, Cell { value: Value::text("RIGHT"), formula: None });
        sh.set_style(0, 1, explicit_right_sid);
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    let measure_retained = |app: &SheetApp, r: u32, c: u32, width: f32| -> (String, f32, f32) {
        let painter = ctx.layer_painter(egui::LayerId::background());
        let error_marks = HashSet::new();
        let locks = sheetcore::sync::LockTable::new(30_000);
        let cf_map = HashMap::new();
        let rc = make_cell_render_ctx(app, &painter, &error_marks, &locks, &cf_map, None, None);
        let mut caches = Rules::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 24.0));
        let entry = SheetApp::build_prepared_cell(&rc, &mut caches, rect, r, c, None);
        match entry.text {
            PreparedText::Single { galley, offset, .. } => {
                (galley.text().to_owned(), offset.x, offset.x + galley.size().x)
            }
            _ => panic!("expected PreparedText::Single for ({r},{c})"),
        }
    };

    let measure_direct = |app: &SheetApp, r: u32, c: u32, width: f32| -> (String, f32, f32) {
        let cell_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 24.0));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width + 40.0, 60.0))),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let mut dump = Vec::new();
                    app.paint_cell(ui.painter(), cell_rect, r, c, None, None, false, &mut dump);
                });
        });
        let mut texts = Vec::new();
        let mut lines = Vec::new();
        for cs in &out.shapes {
            collect_shapes_recursive(&cs.shape, cs.clip_rect, &mut texts, &mut lines);
        }
        assert_eq!(texts.len(), 1, "expected 1 text shape for ({r},{c})");
        let (t, b, _) = texts.pop().unwrap();
        (t, b.min.x, b.max.x)
    };

    let base_insets = CellTextInsets::new_scaled(app.wb.styles.get(0), false, false, 1.0);
    let (txt0, _, ret_r0) = measure_retained(&app, 0, 0, 240.0);
    let (_, _, dir_r0) = measure_direct(&app, 0, 0, 240.0);
    assert_eq!(txt0, "12345");
    assert!((ret_r0 - 234.0).abs() <= 1.0, "baseline right edge={ret_r0}");
    assert!((dir_r0 - 234.0).abs() <= 1.0, "direct baseline right edge={dir_r0}");

    // Increase indent twice via real Ribbon action.
    app.ribbon_action("IncreaseIndent", &ctx);
    let st1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(st1.indent, 1);
    let indent1_px = CellTextInsets::new_scaled(st1, false, false, 1.0).horizontal()
        - base_insets.horizontal();
    let (txt1, _, ret_r1) = measure_retained(&app, 0, 0, 240.0);
    let (_, _, dir_r1) = measure_direct(&app, 0, 0, 240.0);
    assert_eq!(txt1, "12345");
    assert!(
        ((ret_r0 - ret_r1) - indent1_px).abs() <= 1.0,
        "retained right edge at indent=1 ({ret_r1}) must shift left by {indent1_px} from {ret_r0}"
    );
    assert!(
        ((dir_r0 - dir_r1) - indent1_px).abs() <= 1.0,
        "direct right edge at indent=1 ({dir_r1}) must shift left by {indent1_px} from {dir_r0}"
    );

    app.ribbon_action("IncreaseIndent", &ctx);
    let st2 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(st2.indent, 2);
    let indent2_px = CellTextInsets::new_scaled(st2, false, false, 1.0).horizontal()
        - base_insets.horizontal();
    let (txt2, _, ret_r2) = measure_retained(&app, 0, 0, 240.0);
    let (_, _, dir_r2) = measure_direct(&app, 0, 0, 240.0);
    assert_eq!(txt2, "12345");
    assert!(
        ((ret_r0 - ret_r2) - indent2_px).abs() <= 1.0,
        "retained right edge at indent=2 ({ret_r2}) must shift left by {indent2_px} from {ret_r0}"
    );
    assert!(
        ((dir_r0 - dir_r2) - indent2_px).abs() <= 1.0,
        "direct right edge at indent=2 ({dir_r2}) must shift left by {indent2_px} from {dir_r0}"
    );

    // Explicit right-aligned text (halign=3, indent=2) also shifts left by indent2_px.
    let (rtxt, _, rtxt_right) = measure_retained(&app, 0, 1, 240.0);
    assert_eq!(rtxt, "RIGHT");
    assert!(
        ((234.0 - rtxt_right) - indent2_px).abs() <= 1.0,
        "explicit right-aligned text right edge ({rtxt_right}) must shift left by {indent2_px}"
    );

    // Narrow cell at indent=2 (available <= ~5pt) overflows cleanly and remains inside cell x >= 0.
    let (narrow_txt, narrow_left, narrow_right) = measure_retained(&app, 0, 0, 70.0);
    assert!(
        narrow_txt.chars().all(|ch| ch == '#') || narrow_txt.contains('E') || narrow_txt.contains('e'),
        "narrow indented number should shrink or show hashes, got {narrow_txt:?}"
    );
    assert!(
        narrow_left >= -0.5 && narrow_right <= 70.0,
        "narrow indented number [{narrow_left}, {narrow_right}] must stay inside cell"
    );

    // XLSX save & reload preserves indent=2.
    let path = env.path("m5p3c_1139_indent.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save xlsx");
    let reloaded = sheetcore::xlsx::load(&path).expect("reload xlsx");
    assert_eq!(
        reloaded.styles.get(reloaded.sheet(0).style_of(0, 0)).indent,
        2
    );

    // Undo restores indent=1 and shifts right edge back to ret_r1.
    assert!(apply_undo(&mut *app, false));
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).indent, 1);
    let (_, _, ret_after_undo) = measure_retained(&app, 0, 0, 240.0);
    assert!(
        (ret_after_undo - ret_r1).abs() <= 1.0,
        "after undo right edge ({ret_after_undo}) must match indent=1 ({ret_r1})"
    );
}

// ============================================================================
// #1150: Applying a table theme preserves totals-row clean fill & double bottom border
// ============================================================================

#[test]
fn m5p3c_1150_table_theme_apply_matches_totals_row_preview_roundtrip_and_undo() {
    let env = TestEnv::new("m5p3c-1150-totals-theme");
    let ctx = new_render_ctx();
    let mut app = new_test_app(&ctx);

    let totals_fmt_sid = app.wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..CellStyle::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("Item"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("Amt"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("A"), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(2, 0, Cell { value: Value::text("B"), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
        sh.set(3, 0, Cell { value: Value::text("C"), formula: None });
        sh.set(3, 1, Cell { value: Value::Number(30.0), formula: None });
        sh.set(4, 0, Cell { value: Value::text("总计"), formula: None });
        sh.set(4, 1, Cell { value: Value::Number(60.0), formula: None });
        sh.set_style(4, 1, totals_fmt_sid);
        sh.tables.push(Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 4, 1),
            columns: vec!["Item".into(), "Amt".into()],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium2".into(),
            ..Table::default()
        });
    }
    app.sel = (1, 1);
    app.sel_end = (1, 1);

    let (green_hdr, _, green_even, green_odd, green_border) =
        table_style_palette("TableStyleMedium7");
    let painter = ctx.layer_painter(egui::LayerId::background());
    let error_marks = HashSet::new();
    let locks = sheetcore::sync::LockTable::new(30_000);
    let cf_map = HashMap::new();
    let cell_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 22.0));

    // 1) Measure live preview of green theme on totals row (row 4, col 1).
    let preview = LiveStylePreview {
        table_style_name: Some("TableStyleMedium7".into()),
        ..LiveStylePreview::default()
    };
    let preview_rc = make_cell_render_ctx(
        &app,
        &painter,
        &error_marks,
        &locks,
        &cf_map,
        Some(&preview),
        Some((0, 0, 4, 1, true)),
    );
    let mut caches = Rules::default();
    let preview_totals = SheetApp::build_prepared_cell(&preview_rc, &mut caches, cell_rect, 4, 1, None);
    assert_eq!(preview_totals.bg_fill, None);
    assert_eq!(
        preview_totals.borders[BorderSide::Top.idx()],
        Border { style: 1, color: green_hdr }
    );
    assert_eq!(
        preview_totals.borders[BorderSide::Bottom.idx()],
        Border { style: 4, color: green_hdr }
    );

    // 2) Apply green theme through real Ribbon command.
    app.ribbon_action("TableThemeGreen", &ctx);
    assert_eq!(app.wb.sheet(0).tables[0].style_name, "TableStyleMedium7");

    let applied_totals_st = app.wb.styles.get(app.wb.sheet(0).style_of(4, 1)).clone();
    assert!(
        applied_totals_st.bold,
        "applied totals row style must be bold"
    );
    assert_eq!(
        applied_totals_st.fill, None,
        "applied totals row must not overwrite clean background with stripe fill"
    );
    assert_eq!(
        applied_totals_st.border[BorderSide::Top.idx()],
        Border { style: 1, color: green_hdr },
        "applied totals row top border must match preview"
    );
    assert_eq!(
        applied_totals_st.border[BorderSide::Bottom.idx()],
        Border { style: 4, color: green_hdr },
        "applied totals row bottom border must stay double (style 4) matching preview"
    );
    assert_eq!(
        applied_totals_st.format, "#,##0.00",
        "applying table theme must preserve user number format on totals row"
    );

    // Rendered totals cell without preview must match preview visuals identically.
    let applied_rc = make_cell_render_ctx(&app, &painter, &error_marks, &locks, &cf_map, None, None);
    let mut caches2 = Rules::default();
    let applied_totals = SheetApp::build_prepared_cell(&applied_rc, &mut caches2, cell_rect, 4, 1, None);
    assert_eq!(applied_totals.bg_fill, preview_totals.bg_fill);
    assert_eq!(
        applied_totals.borders[BorderSide::Top.idx()],
        preview_totals.borders[BorderSide::Top.idx()]
    );
    assert_eq!(
        applied_totals.borders[BorderSide::Bottom.idx()],
        preview_totals.borders[BorderSide::Bottom.idx()]
    );

    // Data rows keep alternating stripes and single borders.
    let odd_st = app.wb.styles.get(app.wb.sheet(0).style_of(1, 1));
    let even_st = app.wb.styles.get(app.wb.sheet(0).style_of(2, 1));
    assert_eq!(odd_st.fill, green_odd);
    assert_eq!(even_st.fill, green_even);
    assert_eq!(
        even_st.border[BorderSide::Bottom.idx()],
        Border { style: 1, color: green_border }
    );

    // 3) XLSX save/reload round-trip preserves totals row borders, clean fill, bold, and format.
    let path = env.path("m5p3c_1150_totals_theme.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save xlsx");
    let reloaded = sheetcore::xlsx::load(&path).expect("reload xlsx");
    let disk_st = reloaded.styles.get(reloaded.sheet(0).style_of(4, 1));
    assert!(disk_st.bold);
    assert_eq!(disk_st.fill, None);
    assert_eq!(disk_st.border[BorderSide::Top.idx()].style, 1);
    assert_eq!(disk_st.border[BorderSide::Bottom.idx()].style, 4);
    assert_eq!(disk_st.format, "#,##0.00");

    // 4) Single undo restores previous theme and previous totals row cell style.
    assert!(apply_undo(&mut *app, false));
    assert_eq!(app.wb.sheet(0).tables[0].style_name, "TableStyleMedium2");
    assert_eq!(app.wb.sheet(0).style_of(4, 1), totals_fmt_sid);
}

// ============================================================================
// #1644: Frozen top row + scroll must draw spanning merged cell once (no overdraw)
// ============================================================================

#[test]
fn m5p3c_1644_frozen_top_row_scroll_draws_spanning_merge_once_without_overdraw() {
    let _env = TestEnv::new("m5p3c-1644-freeze-merge");
    let ctx = new_render_ctx();

    // 1) Direct MergeCache::collect_visible invariants across disjoint, adjacent, empty-prefix,
    //    reverse-order, and normal (unfrozen) bands.
    let body_scrolled: Vec<u32> = (13..55).collect();
    let body_adjacent: Vec<u32> = (1..20).collect();
    let cols = [0u32, 1];
    let mut vis = Vec::new();

    // Disjoint frozen=[0] + body=13..55 with spanning merge (0,0,30,1).
    let mut sh_span = sheetcore::Sheet::new("Span");
    sh_span.merge_range(0, 0, 30, 1);
    let mut cache_span = MergeCache::default();
    cache_span.ensure(&sh_span, 0, 0);
    cache_span.collect_visible(&body_scrolled, &[0], &cols, &[], &mut vis);
    assert_eq!(
        vis,
        vec![(0, 0, 30, 1)],
        "spanning merge across frozen=[0] and scrolled body must be collected exactly once"
    );
    cache_span.collect_visible(&body_adjacent, &[0], &cols, &[], &mut vis);
    assert_eq!(vis, vec![(0, 0, 30, 1)]);
    cache_span.collect_visible(&body_scrolled, &[], &cols, &[], &mut vis);
    assert_eq!(vis, vec![(0, 0, 30, 1)]);

    // Empty prefix in frozen band (merge starts at row 5, after frozen row 0).
    let mut sh_empty_prefix = sheetcore::Sheet::new("EmptyPrefix");
    sh_empty_prefix.merge_range(5, 0, 20, 1);
    let mut cache_ep = MergeCache::default();
    cache_ep.ensure(&sh_empty_prefix, 0, 0);
    cache_ep.collect_visible(&body_scrolled, &[0], &cols, &[], &mut vis);
    assert_eq!(vis, vec![(5, 0, 20, 1)]);

    // Reverse-ordered row bands (e.g. upper pane rows 100..=105, body rows 13..55):
    // must neither duplicate nor drop merges in either band.
    let mut sh_rev = sheetcore::Sheet::new("Reverse");
    sh_rev.merge_range(0, 0, 30, 1);
    sh_rev.merge_range(19, 2, 30, 3);
    sh_rev.merge_range(100, 0, 102, 1);
    let mut cache_rev = MergeCache::default();
    cache_rev.ensure(&sh_rev, 0, 0);
    cache_rev.collect_visible(
        &body_scrolled,
        &[100, 101, 102, 103, 104, 105],
        &[0, 1, 2, 3],
        &[],
        &mut vis,
    );
    assert_eq!(
        vis,
        vec![(0, 0, 30, 1), (19, 2, 30, 3), (100, 0, 102, 1)],
        "reverse-ordered bands must emit every visible merge once without drops or duplicates"
    );

    // 2) Full draw_grid_pane verification matching probes/mergevis10.
    let mut app = new_test_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("MERGED_9800"), formula: None });
        sh.merge_range(0, 0, 30, 1);
        sh.set(31, 0, Cell { value: Value::text("OTHER_340"), formula: None });
        sh.freeze = Some((1, 0));
    }
    app.doc.view.scroll.y = 126.0;
    app.interaction.scroll_target = None;

    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 940.0))),
        ..Default::default()
    };
    let mut last_out = None;
    for _ in 0..2 {
        last_out = Some(ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        }));
    }
    let out = last_out.expect("frame output");
    let mut texts = Vec::new();
    let mut lines = Vec::new();
    for cs in &out.shapes {
        collect_shapes_recursive(&cs.shape, cs.clip_rect, &mut texts, &mut lines);
    }
    let drawn_merged: Vec<Rect> = texts
        .into_iter()
        .filter(|(t, bounds, clip)| t.contains("MERGED_9800") && clip.intersects(*bounds))
        .map(|(_, bounds, _)| bounds)
        .collect();
    assert_eq!(
        drawn_merged.len(),
        1,
        "spanning merged cell text must be drawn once in body viewport, not duplicated: {drawn_merged:?}"
    );
}
