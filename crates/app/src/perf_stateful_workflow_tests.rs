#![cfg(test)]
//! Phase 1 Continuous Stateful-Workflow Composite Stress & Profiling Probe Suite.
//!
//! Exercises four end-to-end stateful user workflows where the SAME live `SheetApp`
//! instance carries state across all steps, collecting:
//! - Frame latency distributions (`p50`, `p95`, `max`, `>16ms`, `>33ms`) and discrete op durations
//! - Per-frame `egui::FullOutput` primitive counts (`ClippedShape`, flattened primitives, `Shape::Text` galleys)
//! - Internal app/sheet cache sizes and Windows process memory (`WorkingSetSize`, `PrivateUsage`) before/after each chain
//!
//! Privacy & CI isolation:
//! - Chain A loads workbooks dynamically from `CELLAN_ACCEPTANCE_DIR` (returning cleanly when unset)
//!   and emits only anonymized labels (`sample_01..sample_N`, extension, size).
//! - Drill saves target `CELLAN_DRILL_OUT_DIR` (or `TestEnv` scratch dir) and assert the target path
//!   never touches `CELLAN_ACCEPTANCE_DIR`.
//! - Optional local-only mapping file path can be passed via `CELLAN_PERF_MAP_FILE`.

#[path = "perf_interaction_tests.rs"]
mod interactions;

use super::*;
use crate::app_state::{CloseReason, RightSidebarSlot};
use crate::selection_stats::StatNumberSep;
use eframe::egui::{self, Key, Modifiers, PointerButton, Pos2, Rect, Vec2};
use sheetcore::chart_engine::build_smart_chart;
use sheetcore::charts::ChartKind;
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot_engine::PivotFilterTarget;
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::sync::MAX_ROWS;
use sheetcore::textbox::ShapeKind;
use std::collections::HashSet;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ============================================================================
// Telemetry & Process Memory Helpers
// ============================================================================

#[inline]
fn dur_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0_f64
}

#[inline]
fn round2(v: f64) -> f64 {
    (v * 100.0_f64).round() / 100.0_f64
}

#[inline]
fn round3(v: f64) -> f64 {
    (v * 1000.0_f64).round() / 1000.0_f64
}

#[derive(Clone, Copy, Debug, Default)]
struct ProcessMemMb {
    working_set_mb: f64,
    private_bytes_mb: f64,
}

#[cfg(windows)]
fn query_process_memory_mb() -> ProcessMemMb {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    #[link(name = "kernel32")]
    #[allow(clashing_extern_declarations)]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb)
    };
    if ok != 0 {
        let mib = 1024.0_f64 * 1024.0_f64;
        ProcessMemMb {
            working_set_mb: counters.WorkingSetSize as f64 / mib,
            private_bytes_mb: counters.PrivateUsage as f64 / mib,
        }
    } else {
        ProcessMemMb::default()
    }
}

#[cfg(not(windows))]
fn query_process_memory_mb() -> ProcessMemMb {
    ProcessMemMb::default()
}

#[derive(Clone, Debug)]
struct CacheMemSnapshot {
    mem: ProcessMemMb,
    grid_cells_cache: usize,
    grid_rich_fps: usize,
    grid_row_occ: usize,
    chart_shapes_cache: usize,
    cf_cache_cells: usize,
    error_marks: usize,
    undo_len: usize,
    redo_len: usize,
    styles_len: usize,
    tabs_count: usize,
    active_sheet_cells: usize,
    extra_sel_len: usize,
}

impl CacheMemSnapshot {
    fn capture(app: &SheetApp) -> Self {
        let (undo_len, redo_len) = app.undo.depth();
        Self {
            mem: query_process_memory_mb(),
            grid_cells_cache: app.caches.cf_inputs.grid.cells.len(),
            grid_rich_fps: app.caches.cf_inputs.grid.rich_fps.len(),
            grid_row_occ: app.caches.cf_inputs.grid.row_occupied_cols.len(),
            chart_shapes_cache: app.caches.cf_inputs.charts.len(),
            cf_cache_cells: app.caches.cf_cache.as_ref().map_or(0, |c| c.1.len()),
            error_marks: app.caches.error_marks.len(),
            undo_len,
            redo_len,
            styles_len: app.wb.styles.len(),
            tabs_count: app.workspace.tabs.len(),
            active_sheet_cells: app
                .wb
                .sheets
                .get(app.sheet_idx)
                .map_or(0, |s| s.len()),
            extra_sel_len: app.doc.view.extra_sel.len(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "working_set_mb": round2(self.mem.working_set_mb),
            "private_bytes_mb": round2(self.mem.private_bytes_mb),
            "grid_cells_cache": self.grid_cells_cache,
            "grid_rich_fps": self.grid_rich_fps,
            "grid_row_occ": self.grid_row_occ,
            "chart_shapes_cache": self.chart_shapes_cache,
            "cf_cache_cells": self.cf_cache_cells,
            "error_marks": self.error_marks,
            "undo_len": self.undo_len,
            "redo_len": self.redo_len,
            "styles_len": self.styles_len,
            "tabs_count": self.tabs_count,
            "active_sheet_cells": self.active_sheet_cells,
            "extra_sel_len": self.extra_sel_len,
        })
    }

    fn delta_json(before: &Self, after: &Self) -> serde_json::Value {
        serde_json::json!({
            "working_set_delta_mb": round2(after.mem.working_set_mb - before.mem.working_set_mb),
            "private_bytes_delta_mb": round2(after.mem.private_bytes_mb - before.mem.private_bytes_mb),
            "grid_cells_cache_delta": after.grid_cells_cache as isize - before.grid_cells_cache as isize,
            "chart_shapes_cache_delta": after.chart_shapes_cache as isize - before.chart_shapes_cache as isize,
            "cf_cache_cells_delta": after.cf_cache_cells as isize - before.cf_cache_cells as isize,
            "styles_len_delta": after.styles_len as isize - before.styles_len as isize,
            "undo_len_after": after.undo_len,
            "redo_len_after": after.redo_len,
            "before": before.to_json(),
            "after": after.to_json(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameMetrics {
    update_ms: f64,
    tess_ms: f64,
    clipped_shapes: usize,
    flattened_primitives: usize,
    text_galleys: usize,
    meshes: usize,
    tris: usize,
}

impl FrameMetrics {
    fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "update_ms": round3(self.update_ms),
            "tess_ms": round3(self.tess_ms),
            "clipped_shapes": self.clipped_shapes,
            "flattened_primitives": self.flattened_primitives,
            "text_galleys": self.text_galleys,
            "meshes": self.meshes,
            "tris": self.tris,
        })
    }
}

fn count_primitives_in_shapes(shapes: &[egui::epaint::ClippedShape]) -> (usize, usize, usize) {
    fn walk(shape: &egui::Shape, flat: &mut usize, galleys: &mut usize) {
        match shape {
            egui::Shape::Noop => {}
            egui::Shape::Vec(vs) => {
                for s in vs {
                    walk(s, flat, galleys);
                }
            }
            egui::Shape::Text(_) => {
                *flat += 1;
                *galleys += 1;
            }
            _ => {
                *flat += 1;
            }
        }
    }
    let clipped = shapes.len();
    let mut flat = 0usize;
    let mut galleys = 0usize;
    for cs in shapes {
        walk(&cs.shape, &mut flat, &mut galleys);
    }
    (clipped, flat, galleys)
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0_f64;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn percentile_usize(sorted: &[usize], p: f64) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn summarize_frames(frames: &[FrameMetrics]) -> serde_json::Value {
    if frames.is_empty() {
        return serde_json::json!({ "frames": 0 });
    }
    let mut upd: Vec<f64> = frames.iter().map(|f| f.update_ms).collect();
    upd.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut tess: Vec<f64> = frames.iter().map(|f| f.tess_ms).collect();
    tess.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut cs: Vec<usize> = frames.iter().map(|f| f.clipped_shapes).collect();
    cs.sort_unstable();
    let mut fp: Vec<usize> = frames.iter().map(|f| f.flattened_primitives).collect();
    fp.sort_unstable();
    let mut tg: Vec<usize> = frames.iter().map(|f| f.text_galleys).collect();
    tg.sort_unstable();

    let mean = upd.iter().sum::<f64>() / upd.len() as f64;
    let gt16 = upd.iter().filter(|&&v| v > 16.0_f64).count();
    let gt33 = upd.iter().filter(|&&v| v > 33.0_f64).count();

    serde_json::json!({
        "frames": frames.len(),
        "p50_ms": round3(percentile_f64(&upd, 0.50_f64)),
        "p95_ms": round3(percentile_f64(&upd, 0.95_f64)),
        "max_ms": round3(*upd.last().unwrap_or(&0.0_f64)),
        "mean_ms": round3(mean),
        "gt16_frames": gt16,
        "gt33_frames": gt33,
        "tess_p50_ms": round3(percentile_f64(&tess, 0.50_f64)),
        "tess_p95_ms": round3(percentile_f64(&tess, 0.95_f64)),
        "tess_max_ms": round3(*tess.last().unwrap_or(&0.0_f64)),
        "clipped_shapes_p50": percentile_usize(&cs, 0.50_f64),
        "clipped_shapes_max": *cs.last().unwrap_or(&0),
        "flattened_primitives_p50": percentile_usize(&fp, 0.50_f64),
        "flattened_primitives_max": *fp.last().unwrap_or(&0),
        "text_galleys_p50": percentile_usize(&tg, 0.50_f64),
        "text_galleys_max": *tg.last().unwrap_or(&0),
    })
}

fn summarize_durations(samples: &[f64]) -> serde_json::Value {
    if samples.is_empty() {
        return serde_json::json!({ "count": 0 });
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean = s.iter().sum::<f64>() / s.len() as f64;
    serde_json::json!({
        "count": s.len(),
        "p50_ms": round3(percentile_f64(&s, 0.50_f64)),
        "p95_ms": round3(percentile_f64(&s, 0.95_f64)),
        "max_ms": round3(*s.last().unwrap_or(&0.0_f64)),
        "mean_ms": round3(mean),
        "total_ms": round2(s.iter().sum::<f64>()),
    })
}

fn emit_chain_json(chain: &str, step: &str, payload: serde_json::Value) {
    println!(
        "PERF_STATEFUL_JSON: {}",
        serde_json::json!({
            "chain": chain,
            "step": step,
            "data": payload,
        })
    );
}

// ============================================================================
// Headless Stateful Harness
// ============================================================================

fn key_ev(key: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    }
}

fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(t) => out.push((t.galley.text().to_owned(), t.visual_bounding_rect())),
            egui::Shape::Vec(vs) => {
                for s in vs {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

fn find_text_rect(
    shapes: &[egui::epaint::ClippedShape],
    needle: &str,
    exact: bool,
) -> Option<Rect> {
    collect_text_rects(shapes).into_iter().find_map(|(t, r)| {
        let hit = if exact { t == needle } else { t.contains(needle) };
        hit.then_some(r)
    })
}

fn copied_texts(out: &egui::FullOutput) -> Vec<String> {
    out.platform_output
        .commands
        .iter()
        .filter_map(|c| match c {
            egui::OutputCommand::CopyText(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

struct StatefulHarness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    screen: Rect,
    time: f64,
    /// Must stay last so `app`/`ctx` drop before `TestEnv` releases isolation.
    _env: crate::test_env::TestEnv,
}

impl StatefulHarness {
    fn new(tag: &str) -> Self {
        let env = crate::test_env::TestEnv::new(tag);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clear_test_clipboard();

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;

        Self {
            ctx,
            app,
            frame: eframe::Frame::_new_kittest(),
            screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0_f32, 900.0_f32)),
            time: 1.0_f64,
            _env: env,
        }
    }

    fn run_frame_measured(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: Modifiers,
    ) -> (FrameMetrics, egui::FullOutput) {
        self.time += 0.016_f64;
        let raw = egui::RawInput {
            screen_rect: Some(self.screen),
            time: Some(self.time),
            modifiers,
            events,
            ..Default::default()
        };
        let app = &mut *self.app;
        let frame = &mut self.frame;
        let t0 = Instant::now();
        let out = self
            .ctx
            .run(raw, |ctx| eframe::App::update(app, ctx, frame));
        let update_ms = dur_ms(t0.elapsed());
        let (clipped_shapes, flattened_primitives, text_galleys) =
            count_primitives_in_shapes(&out.shapes);
        let t1 = Instant::now();
        let meshes = self.ctx.tessellate(out.shapes.clone(), out.pixels_per_point);
        let tess_ms = dur_ms(t1.elapsed());
        let mesh_count = meshes.len();
        let tris: usize = meshes
            .iter()
            .map(|m| match &m.primitive {
                egui::epaint::Primitive::Mesh(mesh) => mesh.indices.len() / 3,
                _ => 0,
            })
            .sum();
        black_box(tris);
        let fm = FrameMetrics {
            update_ms,
            tess_ms,
            clipped_shapes,
            flattened_primitives,
            text_galleys,
            meshes: mesh_count,
            tris,
        };
        (fm, out)
    }

    fn run_frame_only(&mut self, events: Vec<egui::Event>, modifiers: Modifiers) -> FrameMetrics {
        let (fm, _out) = self.run_frame_measured(events, modifiers);
        fm
    }

    fn settle(&mut self, frames: usize) -> (FrameMetrics, egui::FullOutput) {
        let mut last = self.run_frame_measured(vec![], Modifiers::NONE);
        for _ in 1..frames {
            last = self.run_frame_measured(vec![], Modifiers::NONE);
        }
        last
    }

    fn grid_hit_origin(&self) -> (Pos2, Vec2, Pos2) {
        let snap = self
            .app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("full frame must record last_grid_hit");
        (snap.rect.min, snap.header, snap.rect.min + snap.header)
    }

    fn grid_center(&self) -> Pos2 {
        let snap = self
            .app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("full frame must record last_grid_hit");
        snap.rect.center()
    }

    fn cell_center(&self, r: u32, c: u32) -> Pos2 {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let (cols, rows) = self.app.view_axes();
        let (fr, fc) = self
            .app
            .wb
            .sheet(self.app.sheet_idx)
            .freeze
            .unwrap_or((0, 0));
        let scroll = self.app.doc.view.scroll;
        let x = cell_origin.x + cols.pos(c) + cols.size(c) * 0.5_f32
            - if c >= fc { scroll.x } else { 0.0_f32 };
        let y = cell_origin.y + rows.pos(r) + rows.size(r) * 0.5_f32
            - if r >= fr { scroll.y } else { 0.0_f32 };
        egui::pos2(x, y)
    }

    fn col_header_center(&self, c: u32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (cols, _) = self.app.view_axes();
        let (_, fc) = self
            .app
            .wb
            .sheet(self.app.sheet_idx)
            .freeze
            .unwrap_or((0, 0));
        let scroll_x = if c >= fc { self.app.doc.view.scroll.x } else { 0.0_f32 };
        egui::pos2(
            cell_origin.x + cols.pos(c) + cols.size(c) * 0.5_f32 - scroll_x,
            rect_min.y + header.y * 0.5_f32,
        )
    }

    fn col_header_divider_pt(&self, c: u32, dx: f32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (cols, _) = self.app.view_axes();
        let (_, fc) = self
            .app
            .wb
            .sheet(self.app.sheet_idx)
            .freeze
            .unwrap_or((0, 0));
        let scroll_x = if c >= fc { self.app.doc.view.scroll.x } else { 0.0_f32 };
        egui::pos2(
            cell_origin.x + cols.pos(c) + cols.size(c) - scroll_x + dx,
            rect_min.y + header.y * 0.5_f32,
        )
    }

    fn chart_rect(&self, idx: usize) -> Rect {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let (cols, rows) = self.app.view_axes();
        let ch = &self.app.wb.sheet(self.app.sheet_idx).charts[idx];
        let (r1, c1, r2, c2) = ch.anchor;
        let scroll = self.app.doc.view.scroll;
        let zoom = self.app.doc.view.zoom;
        let (fr, fc) = self
            .app
            .wb
            .sheet(self.app.sheet_idx)
            .freeze
            .unwrap_or((0, 0));
        let x0 = cell_origin.x + cols.pos(c1) - if c1 >= fc { scroll.x } else { 0.0_f32 };
        let y0 = cell_origin.y + rows.pos(r1) - if r1 >= fr { scroll.y } else { 0.0_f32 };
        match ch.placement {
            sheetcore::charts::ChartPlacement::CellFit => {
                let x1 = cell_origin.x + cols.pos(c2) - if c2 >= fc { scroll.x } else { 0.0_f32 };
                let y1 = cell_origin.y + rows.pos(r2) - if r2 >= fr { scroll.y } else { 0.0_f32 };
                Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
            }
            sheetcore::charts::ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let scale = zoom / (sheetcore::charts::EMU_PER_PX as f32);
                let fx = x0 + (col_off as f32) * scale;
                let fy = y0 + (row_off as f32) * scale;
                let w = ((width_emu as f32) * scale).max(8.0 * zoom);
                let h = ((height_emu as f32) * scale).max(8.0 * zoom);
                Rect::from_min_size(egui::pos2(fx, fy), egui::Vec2::new(w, h))
            }
        }
    }

    fn shape_rect(&self, idx: usize) -> Rect {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let tb = &self.app.wb.sheet(self.app.sheet_idx).textboxes[idx];
        let (x, y, w, h) = self.app.tb_rect_px(tb);
        let scroll = self.app.doc.view.scroll;
        Rect::from_min_size(
            egui::pos2(cell_origin.x + x - scroll.x, cell_origin.y + y - scroll.y),
            Vec2::new(w, h),
        )
    }

    fn click_pos(
        &mut self,
        pos: Pos2,
        button: PointerButton,
        mods: Modifiers,
        acc: &mut Vec<FrameMetrics>,
    ) -> egui::FullOutput {
        self.time += 0.75_f64;
        let (m1, _) = self.run_frame_measured(vec![egui::Event::PointerMoved(pos)], mods);
        acc.push(m1);
        let (m2, _) = self.run_frame_measured(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: mods,
                },
            ],
            mods,
        );
        acc.push(m2);
        let (m3, out) = self.run_frame_measured(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: mods,
                },
            ],
            mods,
        );
        acc.push(m3);
        out
    }

    fn double_click_pos(
        &mut self,
        pos: Pos2,
        mods: Modifiers,
        acc: &mut Vec<FrameMetrics>,
    ) -> egui::FullOutput {
        self.time += 0.75_f64;
        let (m0, mut last) = self.run_frame_measured(vec![egui::Event::PointerMoved(pos)], mods);
        acc.push(m0);
        for _ in 0..2 {
            let (md, _) = self.run_frame_measured(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: mods,
                    },
                ],
                mods,
            );
            acc.push(md);
            let (mu, out) = self.run_frame_measured(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: mods,
                    },
                ],
                mods,
            );
            acc.push(mu);
            last = out;
        }
        last
    }

    fn drag_steps(
        &mut self,
        from: Pos2,
        to: Pos2,
        steps: usize,
        mods: Modifiers,
        acc: &mut Vec<FrameMetrics>,
    ) -> egui::FullOutput {
        self.time += 0.45_f64;
        let (m0, _) = self.run_frame_measured(vec![egui::Event::PointerMoved(from)], mods);
        acc.push(m0);
        let (md, _) = self.run_frame_measured(
            vec![
                egui::Event::PointerMoved(from),
                egui::Event::PointerButton {
                    pos: from,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: mods,
                },
            ],
            mods,
        );
        acc.push(md);
        let n = steps.max(1);
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let p = egui::pos2(
                from.x + (to.x - from.x) * t,
                from.y + (to.y - from.y) * t,
            );
            let (mm, _) = self.run_frame_measured(vec![egui::Event::PointerMoved(p)], mods);
            acc.push(mm);
        }
        let (mu, out) = self.run_frame_measured(
            vec![
                egui::Event::PointerMoved(to),
                egui::Event::PointerButton {
                    pos: to,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: mods,
                },
            ],
            mods,
        );
        acc.push(mu);
        out
    }

    fn press_key(
        &mut self,
        key: Key,
        mods: Modifiers,
        acc: &mut Vec<FrameMetrics>,
    ) -> egui::FullOutput {
        let (m, out) = self.run_frame_measured(
            vec![key_ev(key, true, mods), key_ev(key, false, mods)],
            mods,
        );
        acc.push(m);
        out
    }

    fn wheel_frame(
        &mut self,
        hover: Pos2,
        delta: Vec2,
        mods: Modifiers,
    ) -> FrameMetrics {
        self.run_frame_only(
            vec![
                egui::Event::PointerMoved(hover),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta,
                    modifiers: mods,
                },
            ],
            mods,
        )
    }

    fn wait_open_settled(&mut self, timeout_s: u64) -> (f64, f64, f64) {
        let t_start = Instant::now();
        let mut loaded_wall_ms = 0.0_f64;
        let mut saw_loaded = false;
        let mut max_poll_ui_ms = 0.0_f64;
        let deadline = Instant::now() + Duration::from_secs(timeout_s);
        while (self.app.tasks.open_rx.is_some() || self.app.tasks.open_aux_rx.is_some())
            && Instant::now() < deadline
        {
            let had_label = self.app.tasks.open_label.is_some();
            let tp = Instant::now();
            self.app.poll_open();
            let p_ms = dur_ms(tp.elapsed());
            if p_ms > max_poll_ui_ms {
                max_poll_ui_ms = p_ms;
            }
            if had_label && self.app.tasks.open_label.is_none() && !saw_loaded {
                saw_loaded = true;
                loaded_wall_ms = dur_ms(t_start.elapsed());
            }
            if self.app.tasks.open_rx.is_some() || self.app.tasks.open_aux_rx.is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let settle_wall_ms = dur_ms(t_start.elapsed());
        if !saw_loaded {
            loaded_wall_ms = settle_wall_ms;
        }
        (loaded_wall_ms, settle_wall_ms, max_poll_ui_ms)
    }

    fn wait_for_measured_input(
        &mut self,
        expected: &std::path::Path,
        expected_tab: usize,
        timeout_s: u64,
    ) -> Result<(f64, f64, f64), &'static str> {
        let timing = self.wait_open_settled(timeout_s);
        if timing.1 >= timeout_s as f64 * 1_000.0 {
            return Err("timeout");
        }
        if self.app.tasks.open_rx.is_some() || self.app.tasks.open_aux_rx.is_some() {
            return Err("timeout");
        }
        if self.app.workspace.active_tab != expected_tab
            || self.app.wb.path.as_deref() != Some(expected)
            || self.app.doc.load.load_diag.as_ref().is_some_and(|d| d.has_fatal())
        {
            return Err("wrong or incomplete sample");
        }
        Ok(timing)
    }
}

#[test]
fn measured_input_rejects_empty_failed_pending_and_wrong_tab_loads() {
    for branch in ["empty", "normal", "pending", "wrong-tab", "wrong-path"] {
        let mut h = StatefulHarness::new("probe-installation");
        h.app.doc.collab.auto_share = false;
        let path = h._env.path("synthetic.xlsx");
        if branch == "empty" {
            std::fs::write(&path, []).unwrap();
        } else {
            let mut wb = sheetcore::Workbook::new_blank();
            wb.sheet_mut(0).set(0, 0, cell_num(19.0));
            sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        }
        h.app.open_path(path.clone());
        if branch == "pending" {
            assert!(h.app.tasks.open_rx.is_some());
            assert_eq!(h.wait_for_measured_input(&path, 0, 0), Err("timeout"));
        }
        let want = if branch == "wrong-path" { h._env.path("other.xlsx") } else { path.clone() };
        let result = h.wait_for_measured_input(&want, usize::from(branch == "wrong-tab"), 15);
        assert_eq!(result.is_ok(), matches!(branch, "normal" | "pending"), "{branch}");
        if result.is_ok() {
            let uid = h.app.doc_uid;
            h.run_frame_measured(vec![], Modifiers::NONE);
            h.run_frame_measured(vec![], Modifiers::NONE);
            assert_eq!(h.app.doc_uid, uid);
            assert_eq!(h.app.wb.path.as_ref(), Some(&path));
            assert_eq!(h.app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(19.0));
        }
        assert!(h.app.tasks.saving.is_none() && h.app.tasks.last_save_ms.is_none());
    }
}

fn cell_num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn cell_text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

// ============================================================================
// Chain A: Real Samples Multi-Tab + Interactive Switching
// ============================================================================

struct DiscoveredSample {
    anon_id: String,
    ext: String,
    size_bytes: u64,
    is_subdir: bool,
    path: PathBuf,
    rel_path: String,
}

fn discover_acceptance_samples(root: &Path) -> Vec<DiscoveredSample> {
    let mut raw: Vec<(bool, u64, String, String, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_file() {
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "xlsx" || ext == "xls" {
                let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let rel = p
                    .strip_prefix(root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                raw.push((false, len, ext, rel, p));
            }
        } else if p.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&p) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if !sp.is_file() {
                        continue;
                    }
                    let ext = sp
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    if ext != "xlsx" {
                        continue;
                    }
                    let fname_low = sp
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if fname_low.contains("diagnostic") || fname_low.contains("reference") {
                        let len = std::fs::metadata(&sp).map(|m| m.len()).unwrap_or(0);
                        let rel = sp
                            .strip_prefix(root)
                            .unwrap_or(&sp)
                            .to_string_lossy()
                            .into_owned();
                        raw.push((true, len, ext, rel, sp));
                    }
                }
            }
        }
    }
    // Top-level files first (largest first), then depth-1 diagnostic .xlsx (largest first)
    raw.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.3.cmp(&b.3))
    });
    raw.truncate(8);
    raw.into_iter()
        .enumerate()
        .map(|(i, (is_subdir, size_bytes, ext, rel_path, path))| DiscoveredSample {
            anon_id: format!("sample_{:02}", i + 1),
            ext,
            size_bytes,
            is_subdir,
            path,
            rel_path,
        })
        .collect()
}

fn pick_densest_visible_sheet(wb: &Workbook) -> usize {
    wb.sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .max_by_key(|(_, s)| s.len() + s.merges.len() * 4 + s.charts.len() * 200)
        .map(|(i, _)| i)
        .unwrap_or(0)
}

#[test]
fn perf_stateful_chain_a_real_samples_multitab() {
    let Ok(dir_str) = std::env::var("CELLAN_ACCEPTANCE_DIR") else {
        println!("[Chain A] CELLAN_ACCEPTANCE_DIR unset; skipping real-sample probe cleanly.");
        return;
    };
    let acceptance_dir = PathBuf::from(dir_str.trim());
    if !acceptance_dir.is_dir() {
        println!("[Chain A] CELLAN_ACCEPTANCE_DIR not found; skipping cleanly.");
        return;
    }

    let samples = discover_acceptance_samples(&acceptance_dir);
    if samples.is_empty() {
        println!("[Chain A] No .xlsx/.xls samples found; skipping cleanly.");
        return;
    }

    // Write local-only anonymized mapping strictly when requested via external env var.
    if let Ok(map_path) = std::env::var("CELLAN_PERF_MAP_FILE") {
        let map_obj: Vec<serde_json::Value> = samples
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.anon_id,
                    "ext": s.ext,
                    "size_bytes": s.size_bytes,
                    "size_mb": round2(s.size_bytes as f64 / (1024.0_f64 * 1024.0_f64)),
                    "is_subdir": s.is_subdir,
                    "rel_path": s.rel_path,
                })
            })
            .collect();
        if let Some(parent) = Path::new(&map_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &map_path,
            serde_json::to_string_pretty(&map_obj).unwrap_or_default(),
        );
    }

    let mut h = StatefulHarness::new("perf-stateful-chain-a");
    let snap_before = CacheMemSnapshot::capture(&h.app);

    // ------------------------------------------------------------------
    // Step A(a): Open all samples simultaneously as tabs + first frame render
    // ------------------------------------------------------------------
    let mut tab_meta: Vec<serde_json::Value> = Vec::new();
    let mut first_frames: Vec<FrameMetrics> = Vec::new();
    let mut tab_info: Vec<(usize, String, String, usize, usize, usize, bool)> = Vec::new();
    // (tab_idx, anon_id, ext, total_cells, total_formulas, pivot_count, has_filter)

    let mut installed = Vec::with_capacity(samples.len());
    for (idx, s) in samples.iter().enumerate() {
        let t_disp = Instant::now();
        if idx == 0 {
            h.app.open_path(s.path.clone());
        } else {
            h.app.open_in_new_tab(s.path.clone());
        }
        let dispatch_ms = dur_ms(t_disp.elapsed());
        let (loaded_wall_ms, settle_wall_ms, max_poll_ui_ms) = h
            .wait_for_measured_input(&s.path, idx, 180)
            .unwrap_or_else(|reason| {
                emit_chain_json("A", "load_failed", serde_json::json!({
                    "id": s.anon_id, "expected_tab": idx, "reason": reason,
                }));
                panic!("sample {} did not load: {reason}", s.anon_id)
            });
        let uid = h.app.doc_uid;
        assert!(!installed.contains(&uid), "duplicate sample tab {}", s.anon_id);
        installed.push(uid);
        let (f1, _) = h.run_frame_measured(vec![], Modifiers::NONE);
        let (f2, _) = h.run_frame_measured(vec![], Modifiers::NONE);
        assert_eq!(h.app.doc_uid, uid, "tab changed during render");
        assert!(h.app.wb.path.as_ref() == Some(&s.path), "sample changed during render");
        first_frames.push(f1);

        let sheets_n = h.app.wb.sheets.len();
        let total_cells: usize = h.app.wb.sheets.iter().map(|sh| sh.len()).sum();
        let total_formulas: usize = h
            .app
            .wb
            .sheets
            .iter()
            .map(|sh| sh.formula_cells().count())
            .sum();
        let total_charts: usize = h.app.wb.sheets.iter().map(|sh| sh.charts.len()).sum();
        let pivots_n = h.app.wb.pivots.len();
        let has_filter = h.app.wb.sheets.iter().any(|sh| sh.filter.is_some());
        let tab_idx = h.app.workspace.active_tab;

        tab_info.push((
            tab_idx,
            s.anon_id.clone(),
            s.ext.clone(),
            total_cells,
            total_formulas,
            pivots_n,
            has_filter,
        ));
        tab_meta.push(serde_json::json!({
            "id": s.anon_id,
            "ext": s.ext,
            "size_mb": round2(s.size_bytes as f64 / (1024.0_f64 * 1024.0_f64)),
            "tab_idx": tab_idx,
            "doc_uid": uid,
            "installed": true,
            "sheets": sheets_n,
            "cells": total_cells,
            "formulas": total_formulas,
            "pivots": pivots_n,
            "charts": total_charts,
            "has_filter": has_filter,
            "open_dispatch_ms": round2(dispatch_ms),
            "loaded_wall_ms": round2(loaded_wall_ms),
            "settle_wall_ms": round2(settle_wall_ms),
            "max_poll_ui_ms": round2(max_poll_ui_ms),
            "first_frame": f1.to_json(),
            "second_frame": f2.to_json(),
        }));
    }

    assert_eq!(
        h.app.workspace.tabs.len(),
        samples.len(),
        "all discovered samples must be open simultaneously as tabs"
    );
    emit_chain_json(
        "A",
        "a_open_and_first_frame",
        serde_json::json!({
            "loaded_tabs": samples.len(),
            "first_frames_summary": summarize_frames(&first_frames),
            "samples": tab_meta,
        }),
    );

    // ------------------------------------------------------------------
    // Step A(b): Repeated multi-tab switching across all loaded tabs (32 switches)
    // ------------------------------------------------------------------
    let n_tabs = h.app.workspace.tabs.len();
    let total_switches = (n_tabs * 4).max(24);
    let mut switch_op_ms = Vec::with_capacity(total_switches);
    let mut switch_frames = Vec::with_capacity(total_switches);
    let mut per_tab_switch_max = vec![0.0_f64; n_tabs];
    let mut per_tab_frame_max = vec![0.0_f64; n_tabs];
    for i in 0..total_switches {
        let target_tab = i % n_tabs;
        let t_sw = Instant::now();
        h.app.switch_tab(target_tab);
        let sw_ms = dur_ms(t_sw.elapsed());
        switch_op_ms.push(sw_ms);
        per_tab_switch_max[target_tab] = per_tab_switch_max[target_tab].max(sw_ms);
        let fm = h.run_frame_only(vec![], Modifiers::NONE);
        per_tab_frame_max[target_tab] = per_tab_frame_max[target_tab].max(fm.update_ms);
        switch_frames.push(fm);
    }
    let per_tab_breakdown: Vec<serde_json::Value> = tab_info
        .iter()
        .map(|(ti, id, ext, cells, formulas, pivots, _)| {
            serde_json::json!({
                "tab_idx": ti,
                "sample": id,
                "ext": ext,
                "cells": cells,
                "formulas": formulas,
                "pivots": pivots,
                "switch_max_ms": round3(per_tab_switch_max[*ti]),
                "frame_max_ms": round3(per_tab_frame_max[*ti]),
            })
        })
        .collect();
    emit_chain_json(
        "A",
        "b_multitab_switching",
        serde_json::json!({
            "switches": total_switches,
            "tabs": n_tabs,
            "switch_op": summarize_durations(&switch_op_ms),
            "render_frames": summarize_frames(&switch_frames),
            "per_tab_max": per_tab_breakdown,
        }),
    );

    // ------------------------------------------------------------------
    // Step A(c): Continuous wheel scroll + zoom/pan (60 frames) on heaviest xlsx & xls tabs
    // ------------------------------------------------------------------
    let densest_xlsx_tab = tab_info
        .iter()
        .filter(|x| x.2 == "xlsx")
        .max_by_key(|x| x.3)
        .map(|x| (x.0, x.1.clone()));
    let densest_xls_tab = tab_info
        .iter()
        .filter(|x| x.2 == "xls")
        .max_by_key(|x| x.3)
        .map(|x| (x.0, x.1.clone()));

    let mut scroll_targets = Vec::new();
    if let Some(t) = densest_xlsx_tab.clone() {
        scroll_targets.push(("heaviest_xlsx", t.0, t.1));
    }
    if let Some(t) = densest_xls_tab.clone() {
        scroll_targets.push(("heaviest_xls", t.0, t.1));
    }

    let mut scroll_reports = Vec::new();
    for (role, tab_idx, anon_id) in &scroll_targets {
        h.app.switch_tab(*tab_idx);
        let dense_si = pick_densest_visible_sheet(&h.app.wb);
        h.app.switch_sheet_view(dense_si);
        h.app.doc.view.scroll = Vec2::ZERO;
        h.app.set_zoom(1.0_f32);
        let _ = h.settle(2);
        let center = h.grid_center();

        let zoom_plan = [1.0_f32, 1.15_f32, 1.25_f32, 0.9_f32, 0.75_f32, 1.0_f32];
        let mut frames = Vec::with_capacity(60);
        for i in 0..60usize {
            if i % 10 == 5 {
                let z = zoom_plan[(i / 10) % zoom_plan.len()];
                h.app.set_zoom(z);
            }
            let delta = if i % 6 == 4 {
                Vec2::new(-80.0_f32, -40.0_f32)
            } else {
                Vec2::new(0.0_f32, -120.0_f32)
            };
            frames.push(h.wheel_frame(center, delta, Modifiers::NONE));
        }
        h.app.set_zoom(1.0_f32);
        h.app.doc.view.scroll = Vec2::ZERO;
        let _ = h.settle(1);
        scroll_reports.push(serde_json::json!({
            "role": role,
            "sample": anon_id,
            "sheet_idx": dense_si,
            "sheet_cells": h.app.wb.sheet(dense_si).len(),
            "frames_60": summarize_frames(&frames),
        }));
    }
    emit_chain_json(
        "A",
        "c_scroll_zoom_pan_60f",
        serde_json::json!({ "targets": scroll_reports }),
    );

    // ------------------------------------------------------------------
    // Step A(d): AutoFilter dropdown & Pivot filter dropdown (search/invert/apply/refresh)
    // ------------------------------------------------------------------
    let mut autofilter_report = serde_json::json!({ "ran": false });
    if let Some((flt_tab, flt_id)) = tab_info
        .iter()
        .filter(|x| x.6)
        .max_by_key(|x| x.3)
        .or_else(|| tab_info.iter().max_by_key(|x| x.3))
        .map(|x| (x.0, x.1.clone()))
    {
        h.app.switch_tab(flt_tab);
        let si = h
            .app
            .wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden && s.filter.is_some())
            .max_by_key(|(_, s)| s.len())
            .map(|(i, _)| i)
            .unwrap_or_else(|| pick_densest_visible_sheet(&h.app.wb));
        h.app.switch_sheet_view(si);
        h.app.doc.view.scroll = Vec2::ZERO;
        let _ = h.settle(2);
        if h.app.wb.sheet(si).filter.is_none() {
            let bounds = h.app.wb.sheet(si).used_bounds().unwrap_or((0, 0, 100, 5));
            h.app.sel = (bounds.0, bounds.1);
            h.app.sel_end = (bounds.0, bounds.1);
            h.app.start_filter();
        }
        if let Some(fr) = h.app.wb.sheet(si).filter.as_ref().map(|f| f.range) {
            let fcol = fr.1;
            let t_open = Instant::now();
            let mut pop = FilterPopup::open_with_styles(
                h.app.wb.sheet(si),
                &h.app.wb.styles,
                h.app.wb.date_system,
                h.app.doc_gen,
                fcol,
                egui::pos2(220.0_f32, 220.0_f32),
                Some(h.ctx.clone()),
            );
            let open_ui_ms = dur_ms(t_open.elapsed());
            let mut bg_choices_ms = 0.0_f64;
            let mut items_n = 0usize;
            if let Some(p) = pop.as_mut() {
                if let Some(rx) = p.loading.take() {
                    let tb = Instant::now();
                    if let Ok(list) = rx.recv_timeout(Duration::from_secs(30)) {
                        p.list = list;
                    }
                    bg_choices_ms = dur_ms(tb.elapsed());
                }
                items_n = p.list.items.len();
            }
            h.app.dialogs.data.filter_popup = pop;
            let mut popup_frames = Vec::new();
            let (f_pop1, _) = h.run_frame_measured(vec![], Modifiers::NONE);
            popup_frames.push(f_pop1);
            if let Some(p) = h.app.dialogs.data.filter_popup.as_mut() {
                p.search = "1".into();
            }
            let (f_s1, out_s1) = h.run_frame_measured(vec![], Modifiers::NONE);
            popup_frames.push(f_s1);
            // Click Invert if rendered
            if let Some(inv_r) = find_text_rect(&out_s1.shapes, "反选", true) {
                let _ = h.click_pos(
                    inv_r.center(),
                    PointerButton::Primary,
                    Modifiers::NONE,
                    &mut popup_frames,
                );
            }
            // Apply subset filter via real filter recalc
            let sample_allow: HashSet<String> = h
                .app
                .dialogs
                .data
                .filter_popup
                .as_ref()
                .map(|p| {
                    p.list
                        .items
                        .iter()
                        .take(5)
                        .map(|(v, _)| v.clone())
                        .collect()
                })
                .unwrap_or_default();
            h.app.dialogs.data.filter_popup = None;
            let mut apply_ms = 0.0_f64;
            let mut clear_ms = 0.0_f64;
            let mut hidden_after = 0usize;
            let mut post_apply_frame = FrameMetrics::default();
            if !sample_allow.is_empty() {
                if let Some(f) = h.app.wb.sheet_mut(si).filter.as_mut() {
                    f.allows.insert(fcol, sample_allow);
                }
                let ta = Instant::now();
                h.app.recalc_filter_hidden();
                apply_ms = dur_ms(ta.elapsed());
                hidden_after = h.app.wb.sheet(si).hidden_rows.len();
                post_apply_frame = h.run_frame_only(vec![], Modifiers::NONE);
                if let Some(f) = h.app.wb.sheet_mut(si).filter.as_mut() {
                    f.allows.remove(&fcol);
                }
                let tc = Instant::now();
                h.app.recalc_filter_hidden();
                clear_ms = dur_ms(tc.elapsed());
            }
            autofilter_report = serde_json::json!({
                "ran": true,
                "sample": flt_id,
                "sheet_idx": si,
                "open_ui_ms": round3(open_ui_ms),
                "bg_choices_ms": round3(bg_choices_ms),
                "items": items_n,
                "popup_frames": summarize_frames(&popup_frames),
                "apply_hidden_ms": round3(apply_ms),
                "hidden_rows": hidden_after,
                "post_apply_frame": post_apply_frame.to_json(),
                "clear_ms": round3(clear_ms),
            });
        }
    }

    let mut pivot_filter_report = serde_json::json!({ "ran": false });
    if let Some((piv_tab, piv_id_str)) = tab_info
        .iter()
        .filter(|x| x.5 > 0)
        .max_by_key(|x| x.5)
        .map(|x| (x.0, x.1.clone()))
    {
        h.app.switch_tab(piv_tab);
        let mut piv_candidates: Vec<(u64, usize, PivotFilterTarget, u32)> = h
            .app
            .wb
            .pivots
            .iter()
            .filter_map(|p| {
                let area = p.rect.2.saturating_sub(p.rect.0) + 1;
                if !p.spec.rows.is_empty() {
                    Some((p.id, p.target_sheet, PivotFilterTarget::RowField(0), area))
                } else if !p.spec.cols.is_empty() {
                    Some((p.id, p.target_sheet, PivotFilterTarget::ColField(0), area))
                } else {
                    None
                }
            })
            .collect();
        piv_candidates.sort_by(|a, b| b.3.cmp(&a.3));

        let mut chosen = None;
        let mut popen_ms = 0.0_f64;
        for (pid, target_si, target_field, _) in piv_candidates {
            h.app.switch_sheet_view(target_si);
            h.app.doc.view.scroll = Vec2::ZERO;
            let _ = h.settle(2);
            let t_popen = Instant::now();
            h.app
                .open_pivot_grid_filter(pid, target_field, egui::pos2(240.0_f32, 220.0_f32));
            popen_ms = dur_ms(t_popen.elapsed());
            if h.app.pivot_ui.grid_filter.is_some() {
                chosen = Some((pid, target_si));
                break;
            }
        }

        if let Some((pid, target_si)) = chosen {
            let mut p_frames = Vec::new();
            let (pf1, out_pf1) = h.run_frame_measured(vec![], Modifiers::NONE);
            p_frames.push(pf1);
            // Type search character into focused search box
            let (pf_s, out_s) = h.run_frame_measured(
                vec![egui::Event::Text("1".into())],
                Modifiers::NONE,
            );
            p_frames.push(pf_s);
            let mut invert_clicked = false;
            if let Some(inv_r) = find_text_rect(&out_s.shapes, "反选", true) {
                let _ = h.click_pos(
                    inv_r.center(),
                    PointerButton::Primary,
                    Modifiers::NONE,
                    &mut p_frames,
                );
                invert_clicked = true;
            } else {
                // If search "1" filtered out all items in this workbook's pivot field, clear search and invert visible items
                let _ = h.press_key(Key::Backspace, Modifiers::NONE, &mut p_frames);
                let (pf_clr, out_clr) = h.run_frame_measured(vec![], Modifiers::NONE);
                p_frames.push(pf_clr);
                if let Some(inv_r) = find_text_rect(&out_clr.shapes, "反选", true)
                    .or_else(|| find_text_rect(&out_pf1.shapes, "反选", true))
                {
                    let _ = h.click_pos(
                        inv_r.center(),
                        PointerButton::Primary,
                        Modifiers::NONE,
                        &mut p_frames,
                    );
                    invert_clicked = true;
                }
            }
            let mut apply_ok_ms = 0.0_f64;
            let (_, out_before_ok) = h.run_frame_measured(vec![], Modifiers::NONE);
            if let Some(ok_r) = find_text_rect(&out_before_ok.shapes, "确定", true) {
                let tok = Instant::now();
                let _ = h.click_pos(
                    ok_r.center(),
                    PointerButton::Primary,
                    Modifiers::NONE,
                    &mut p_frames,
                );
                apply_ok_ms = dur_ms(tok.elapsed());
            } else {
                h.app.pivot_ui.grid_filter = None;
            }
            // Select inside pivot so refresh_pivots_modern(false) targets it directly
            let pr = h.app.wb.pivots.iter().find(|p| p.id == pid).map(|p| p.rect);
            if let Some(r) = pr {
                h.app.sel = (r.0 + 1, r.1);
                h.app.sel_end = h.app.sel;
            }
            let tref = Instant::now();
            h.app.refresh_pivots_modern(false);
            let refresh_ui_ms = dur_ms(tref.elapsed());
            let mut bg_wait_ms = 0.0_f64;
            if h.app.pivot_ui.bg_rx.is_some() {
                let tb = Instant::now();
                let pdl = Instant::now() + Duration::from_secs(30);
                while h.app.pivot_ui.bg_rx.is_some() && Instant::now() < pdl {
                    let _ = h.run_frame_only(vec![], Modifiers::NONE);
                    std::thread::sleep(Duration::from_millis(1));
                }
                bg_wait_ms = dur_ms(tb.elapsed());
            }
            let post_ref_frame = h.run_frame_only(vec![], Modifiers::NONE);
            pivot_filter_report = serde_json::json!({
                "ran": true,
                "popup_opened": true,
                "sample": piv_id_str,
                "sheet_idx": target_si,
                "open_ms": round3(popen_ms),
                "invert_clicked": invert_clicked,
                "apply_ok_ms": round3(apply_ok_ms),
                "refresh_ms": round3(refresh_ui_ms),
                "refresh_bg_wait_ms": round3(bg_wait_ms),
                "popup_frames": summarize_frames(&p_frames),
                "post_refresh_frame": post_ref_frame.to_json(),
            });
        }
    }
    emit_chain_json(
        "A",
        "d_autofilter_and_pivot_filter",
        serde_json::json!({
            "autofilter": autofilter_report,
            "pivot_filter": pivot_filter_report,
        }),
    );

    // ------------------------------------------------------------------
    // Step A(e): Edit cell triggering recalculation, then immediately scroll 30 frames
    // ------------------------------------------------------------------
    let fml_tab = tab_info
        .iter()
        .max_by_key(|x| x.4)
        .map(|x| (x.0, x.1.clone(), x.4))
        .unwrap();
    h.app.switch_tab(fml_tab.0);
    let fml_si = h
        .app
        .wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .max_by_key(|(_, s)| s.formula_cells().count())
        .map(|(i, _)| i)
        .unwrap_or(0);
    h.app.switch_sheet_view(fml_si);
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(2);
    // Find a numeric input cell that actually has formula dependents in `deps` (high fan-out preferred)
    let mut best_edit: Option<(usize, (u32, u32), usize)> = None;
    let deps_arc = h.app.doc.calc.deps.clone();
    let mut candidate_sheets: Vec<usize> = vec![fml_si];
    for (i, s) in h.app.wb.sheets.iter().enumerate() {
        if !s.hidden && i != fml_si {
            candidate_sheets.push(i);
        }
    }
    'outer: for si in candidate_sheets {
        let sh = h.app.wb.sheet(si);
        let mut checked = 0usize;
        for (cr, cell) in sh.iter() {
            if cell.formula.is_some() || !matches!(cell.value, Value::Number(_)) {
                continue;
            }
            let (r, c) = (cr.row, cr.col);
            checked += 1;
            let dep_score = match deps_arc.edit_closure_limited(&[(si, r, c)], 250) {
                None => 250usize,
                Some(set) => set.len().saturating_sub(1),
            };
            if dep_score > best_edit.map_or(0, |b| b.2) {
                best_edit = Some((si, (r, c), dep_score));
                if dep_score >= 250 {
                    break 'outer;
                }
            }
            if checked >= 200 {
                break;
            }
        }
    }
    let (edit_si, edit_cell, edit_dep_est) = best_edit.unwrap_or_else(|| {
        let bounds = h.app.wb.sheet(fml_si).used_bounds().unwrap_or((0, 0, 50, 10));
        (fml_si, (bounds.2.saturating_add(1).min(900_000), bounds.1), 0)
    });
    if edit_si != h.app.sheet_idx {
        h.app.switch_sheet_view(edit_si);
        h.app.doc.view.scroll = Vec2::ZERO;
        let _ = h.settle(1);
    }

    h.app.sel = edit_cell;
    h.app.sel_end = edit_cell;
    let t_edit = Instant::now();
    h.app.begin_edit(Some("12345.67".into()));
    let committed = h.app.commit_edit(None);
    let edit_commit_ms = dur_ms(t_edit.elapsed());
    let recalc_pending_after_edit = h.app.tasks.recalc_pending();

    let center = h.grid_center();
    let mut post_edit_scroll = Vec::with_capacity(30);
    for _ in 0..30 {
        post_edit_scroll.push(h.wheel_frame(center, Vec2::new(0.0_f32, -90.0_f32), Modifiers::NONE));
    }
    let t_recalc_wait = Instant::now();
    let rdl = Instant::now() + Duration::from_secs(20);
    while h.app.tasks.recalc_pending() && Instant::now() < rdl {
        let _ = h.run_frame_only(vec![], Modifiers::NONE);
        std::thread::sleep(Duration::from_millis(1));
    }
    let recalc_tail_ms = dur_ms(t_recalc_wait.elapsed());

    emit_chain_json(
        "A",
        "e_edit_recalc_and_scroll",
        serde_json::json!({
            "sample": fml_tab.1,
            "sheet_idx": edit_si,
            "workbook_formulas": fml_tab.2,
            "edit_dependents_est": edit_dep_est,
            "committed": committed,
            "edit_commit_ms": round3(edit_commit_ms),
            "recalc_pending_immediately": recalc_pending_after_edit,
            "recalc_tail_wait_ms": round2(recalc_tail_ms),
            "scroll_30f_after_edit": summarize_frames(&post_edit_scroll),
        }),
    );

    // ------------------------------------------------------------------
    // Step A(f): Save drill copies to CELLAN_DRILL_OUT_DIR (NEVER touching acceptance dir!)
    // ------------------------------------------------------------------
    let drill_dir = std::env::var("CELLAN_DRILL_OUT_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| h._env.path("drill-copies"));
    std::fs::create_dir_all(&drill_dir).expect("create drill-copies dir");
    let canon_acc = std::fs::canonicalize(&acceptance_dir).unwrap_or_else(|_| acceptance_dir.clone());
    let canon_drill = std::fs::canonicalize(&drill_dir).unwrap_or_else(|_| drill_dir.clone());
    assert!(
        !canon_drill.starts_with(&canon_acc),
        "SAFETY RED LINE: drill copy dir must NEVER be inside CELLAN_ACCEPTANCE_DIR"
    );

    let mut save_targets = Vec::new();
    if let Some((ti, id)) = densest_xlsx_tab {
        save_targets.push((ti, id, "xlsx"));
    }
    if let Some((ti, id)) = densest_xls_tab {
        save_targets.push((ti, id, "xls"));
    }

    let mut save_reports = Vec::new();
    for (tab_idx, anon_id, ext) in save_targets {
        h.app.switch_tab(tab_idx);
        assert_eq!(h.app.workspace.active_tab, tab_idx);
        assert_eq!(h.app.doc_uid, installed[tab_idx]);
        assert!(h.app.wb.path.as_ref() == Some(&samples[tab_idx].path),
                "sample changed before save: {anon_id}");
        let drill_dst = drill_dir.join(format!("drill_{anon_id}.{ext}"));
        let _ = std::fs::remove_file(&drill_dst);
        assert!(
            !drill_dst.starts_with(&acceptance_dir),
            "SAFETY RED LINE: save target inside acceptance dir"
        );
        // For native BIFF8 .xls workbooks, copy original to drill_dir first and point wb.path
        // at the drill copy so we safely benchmark the real BIFF8 in-place delta patcher without
        // ever writing into the read-only CELLAN_ACCEPTANCE_DIR!
        let mut save_mode = if ext == "xls" { "biff8_save_as" } else { "ooxml_save_as" };
        if ext == "xls" && h.app.wb.biff8_source.is_some() {
            if let Some(orig_src) = h.app.wb.path.clone() {
                std::fs::copy(&orig_src, &drill_dst)
                    .expect("copy read-only .xls source to drill-copies dir");
                h.app.wb.path = Some(drill_dst.clone());
                save_mode = "biff8_inplace_patch_copy";
            }
        }
        h.app.wb.dirty = true;
        let my_name = h.app.app.my_name.clone();
        let mut kpc = h.app.app.audit_keypair.clone();
        let t_prep = Instant::now();
        SheetApp::prepare_audit_save_ctx_for(
            &h.app.wb,
            &h.app.doc.audit.audit_state,
            &mut h.app.tasks,
            h.app.net.as_ref(),
            &my_name,
            &mut kpc,
            h.app.doc.audit.rev.len(),
        );
        h.app.app.audit_keypair = kpc;
        let ui_prep_ms = dur_ms(t_prep.elapsed());

        h.app.tasks.last_save_ms = None;
        let t_start = Instant::now();
        h.app.tasks.start_save(&mut h.app.wb, drill_dst.clone());
        let ui_start_ms = dur_ms(t_start.elapsed());
        let dl = Instant::now() + Duration::from_secs(120);
        while h.app.tasks.saving.is_some() && Instant::now() < dl {
            h.app.poll_save();
            if h.app.tasks.saving.is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let bg_total_ms = dur_ms(t_start.elapsed());
        let out_bytes = std::fs::metadata(&drill_dst).map(|m| m.len()).unwrap_or(0);
        assert!(
            out_bytes > 0 && h.app.tasks.last_save_ms.is_some() && h.app.tasks.saving.is_none(),
            "drill copy save failed for {anon_id} ({save_mode}): status={}",
            h.app.status
        );
        // Reopen outside the timed window. A stale or wrongly encoded drill file
        // must not turn a failed save into a timing result.
        use std::io::Read as _;
        let mut prefix = [0u8; 8];
        std::fs::File::open(&drill_dst).unwrap().read_exact(&mut prefix).unwrap();
        if ext == "xls" {
            assert_eq!(prefix, [0xd0,0xcf,0x11,0xe0,0xa1,0xb1,0x1a,0xe1], "expected BIFF8");
        } else {
            assert_eq!(&prefix[..4], b"PK\x03\x04", "expected OOXML");
        }
        let (saved, diag) = sheetcore::xlsx::load_diag(&drill_dst).expect("reopen drill copy");
        assert!(!diag.has_fatal(), "invalid saved sample {anon_id}");
        assert!(saved.sheets.iter().map(|s| &s.name).eq(h.app.wb.sheets.iter().map(|s| &s.name)),
                "different sheets in saved sample {anon_id}");
        save_reports.push(serde_json::json!({
            "reopened": true,
            "doc_uid": installed[tab_idx],
            "sample": anon_id,
            "ext": ext,
            "save_mode": save_mode,
            "ui_prep_ms": round3(ui_prep_ms),
            "ui_start_ms": round3(ui_start_ms),
            "ui_stall_total_ms": round3(ui_prep_ms + ui_start_ms),
            "bg_total_ms": round2(bg_total_ms),
            "core_reported_ms": h.app.tasks.last_save_ms.unwrap_or(0),
            "output_mb": round2(out_bytes as f64 / (1024.0_f64 * 1024.0_f64)),
        }));
    }
    emit_chain_json(
        "A",
        "f_save_drill_copy",
        serde_json::json!({ "saves": save_reports }),
    );

    let _ = h.run_frame_only(vec![], Modifiers::NONE);
    let snap_after = CacheMemSnapshot::capture(&h.app);
    emit_chain_json(
        "A",
        "mem_cache_delta",
        CacheMemSnapshot::delta_json(&snap_before, &snap_after),
    );
}

// ============================================================================
// Chain B: Dirty-Table Cleanup Combo (10,500 rows, merges, freeze, filter, 125% zoom)
// ============================================================================

#[test]
fn perf_stateful_chain_b_dirty_table_cleanup_combo() {
    let mut h = StatefulHarness::new("perf-stateful-chain-b");
    let snap_before = CacheMemSnapshot::capture(&h.app);

    let total_rows = 10_500u32;
    let title_sid = h.app.wb.styles.intern(CellStyle {
        bold: true,
        size: 13.0_f32,
        fill: Some([220, 235, 250]),
        ..CellStyle::default()
    });
    let hdr_sid = h.app.wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([238, 242, 248]),
        ..CellStyle::default()
    });
    let general_14_sid = h.app.wb.styles.intern(CellStyle {
        size: 14.0_f32,
        bold: true,
        ..CellStyle::default()
    });
    let explicit_wide_sid = h.app.wb.styles.intern(CellStyle {
        size: 12.0_f32,
        format: "#,##0.000000".into(),
        ..CellStyle::default()
    });
    let wan_sid = h.app.wb.styles.intern(CellStyle {
        format: "0!.0,\"万元\"".into(),
        ..CellStyle::default()
    });

    let t_setup = Instant::now();
    {
        let sh = h.app.wb.sheet_mut(0);
        sh.name = "脏表清理万行压测".into();
        // Row 0: cross-column merged title A1:J1
        sh.set(0, 0, cell_text("2026年度全公司业务经营脏表清理台账"));
        for c in 0..=9u32 {
            sh.set_style(0, c, title_sid);
        }
        sh.merge_range(0, 0, 0, 9);
        sh.freeze = Some((2, 1));

        // Row 1: AutoFilter headers A2:J2
        let headers = [
            "大区合并",
            "业务部门",
            "核对状态",
            "常规小数",
            "高精度大额",
            "万元口径",
            "含税测算",
            "明细说明备注",
            "区域代码",
            "批次标签",
        ];
        for (c, hdr) in headers.iter().enumerate() {
            sh.set(1, c as u32, cell_text(hdr));
            sh.set_style(1, c as u32, hdr_sid);
        }

        let depts = [
            "零售一部",
            "零售二部",
            "政企大客",
            "电商渠道",
            "跨境海外",
            "供应链部",
            "华东运营",
            "华南运营",
            "金融服务",
            "总部研发",
        ];
        let statuses = ["待核对", "已复核", "异常待查"];
        let regions = ["华东", "华北", "华南", "西南", "西北", "东北"];

        for r in 2..total_rows {
            if (r - 2) % 5 == 0 {
                let end_r = (r + 4).min(total_rows - 1);
                sh.set(
                    r,
                    0,
                    cell_text(&format!(
                        "{}-组{:04}",
                        regions[((r - 2) / 5) as usize % regions.len()],
                        (r - 2) / 5
                    )),
                );
                if end_r > r {
                    sh.merge_range(r, 0, end_r, 0);
                }
            }
            let dept = depts[((r - 2) / 5) as usize % depts.len()];
            sh.set(r, 1, cell_text(dept));
            sh.set(r, 2, cell_text(statuses[(r as usize) % statuses.len()]));
            let gen_val = match r % 5 {
                0 => 10.0_f64 / 3.0_f64 + (r as f64) * 0.01_f64,
                1 => 100.0_f64 / 7.0_f64 + (r as f64),
                2 => 0.1_f64 + 0.2_f64 + (r as f64) * 0.125_f64,
                3 => -123_456_789.0_f64 - (r as f64) * 0.375_f64,
                _ => 1.0_f64 / 6.0_f64 + (r as f64) * 3.1415926_f64,
            };
            sh.set(r, 3, cell_num(gen_val));
            sh.set_style(r, 3, general_14_sid);
            sh.set(
                r,
                4,
                cell_num(1_234_567.890123_f64 + (r as f64) * 17.123456_f64),
            );
            sh.set_style(r, 4, explicit_wide_sid);
            sh.set(r, 5, cell_num(123_456.0_f64 + (r as f64) * 850.0_f64));
            sh.set_style(r, 5, wan_sid);
            sh.set(
                r,
                6,
                Cell {
                    value: Value::Number(gen_val * 1.13_f64),
                    formula: Some(format!("=D{}*1.13", r + 1).into()),
                },
            );
            sh.set(
                r,
                7,
                cell_text(&format!(
                    "第{r}行财务对账核验明细说明文本-超长列宽自适应测试样本"
                )),
            );
            sh.set(r, 8, cell_text(regions[(r as usize) % regions.len()]));
            let tag = if r % 3 == 0 {
                "BATCH-OLD-2026Q1"
            } else {
                "BATCH-KEEP-2026Q1"
            };
            sh.set(r, 9, cell_text(tag));
        }

        // Deliberate narrow widths on D, E, H for narrow General formatting & multi-col autofit
        sh.cols.set(0, 88.0_f32);
        sh.cols.set(3, 62.0_f32);
        sh.cols.set(4, 48.0_f32);
        sh.cols.set(7, 48.0_f32);
        sh.layout_dirty = true;

        // AutoFilter active on A2:J10500 (arrows rendered in steps a-d; hiding filter applied in step e)
        sh.filter = Some(Filter::new(1, 0, total_rows - 1, 9));
    }
    h.app.set_zoom(1.25_f32);
    h.app.undo.clear();
    let setup_ms = dur_ms(t_setup.elapsed());
    let _ = h.settle(2);
    emit_chain_json(
        "B",
        "setup",
        serde_json::json!({
            "rows": total_rows,
            "merges": h.app.wb.sheet(0).merges.len(),
            "filter_active": h.app.wb.sheet(0).filter.is_some(),
            "zoom": h.app.doc.view.zoom,
            "setup_ms": round2(setup_ms),
        }),
    );

    // ------------------------------------------------------------------
    // Step B(a): Drag-select across merged cells (100 continuous frames)
    // ------------------------------------------------------------------
    let mut drag_frames = Vec::with_capacity(104);
    let start_pt = h.cell_center(2, 0);
    let snap_rect = h.app.interaction.last_grid_hit.as_ref().unwrap().rect;
    let end_pt = egui::pos2(
        (start_pt.x + 260.0_f32).min(snap_rect.right() - 24.0_f32),
        (snap_rect.bottom() - 24.0_f32).max(start_pt.y + 200.0_f32),
    );
    let _ = h.drag_steps(start_pt, end_pt, 100, Modifiers::NONE, &mut drag_frames);
    let drag_sel = h.app.sel_rect();
    assert!(drag_sel.2 > drag_sel.0, "drag selection across merges must span multiple rows");
    emit_chain_json(
        "B",
        "a_drag_select_merges_100f",
        serde_json::json!({
            "sel_rect": drag_sel,
            "frames": summarize_frames(&drag_frames),
        }),
    );

    // ------------------------------------------------------------------
    // Step B(b): Full-column copy & paste (Col A with straddling A1:J1 + 2,100 vertical merges)
    // ------------------------------------------------------------------
    let mut col_click_frames = Vec::new();
    let col_a_hdr = h.col_header_center(0);
    let _ = h.click_pos(col_a_hdr, PointerButton::Primary, Modifiers::NONE, &mut col_click_frames);
    assert_eq!(h.app.sel_rect(), (0, 0, MAX_ROWS - 1, 0));

    let t_cp = Instant::now();
    h.app.clip_copy(false, &h.ctx);
    let copy_ms = dur_ms(t_cp.elapsed());
    let clip_merges = h.app.clipboard.clip.as_ref().map_or(0, |c| c.merges.len());

    h.app.sel = (0, 11);
    h.app.sel_end = (MAX_ROWS - 1, 11);
    let t_pa = Instant::now();
    h.app.clip_paste(false, None);
    let paste_ms = dur_ms(t_pa.elapsed());
    let post_paste_frame = h.run_frame_only(vec![], Modifiers::NONE);
    assert!(
        h.app.wb.sheet(0).merge_at(2, 11).is_some(),
        "full-column paste must preserve vertical merges into Col L"
    );
    emit_chain_json(
        "B",
        "b_full_col_copy_paste",
        serde_json::json!({
            "clip_merges": clip_merges,
            "copy_ms": round3(copy_ms),
            "paste_ms": round3(paste_ms),
            "post_paste_frame": post_paste_frame.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step B(c): Non-contiguous multi-column double-click auto-fit width (Cols D=3, E=4 -> pick non-contiguous D=3, F=5, H=7; actually E=4 & H=7 & B=1 at 125% zoom)
    // ------------------------------------------------------------------
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(1);
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let mut af_click_frames = Vec::new();
    let _ = h.click_pos(h.col_header_center(4), PointerButton::Primary, Modifiers::NONE, &mut af_click_frames);
    let _ = h.click_pos(h.col_header_center(7), PointerButton::Primary, ctrl, &mut af_click_frames);
    let _ = h.click_pos(h.col_header_center(3), PointerButton::Primary, ctrl, &mut af_click_frames);

    let w_d_before = h.app.wb.sheet(0).cols.size(3);
    let w_e_before = h.app.wb.sheet(0).cols.size(4);
    let w_h_before = h.app.wb.sheet(0).cols.size(7);

    let div_e = h.col_header_divider_pt(4, 3.5_f32);
    let t_af = Instant::now();
    let mut af_dbl_frames = Vec::new();
    let _ = h.double_click_pos(div_e, Modifiers::NONE, &mut af_dbl_frames);
    let autofit_ms = dur_ms(t_af.elapsed());
    let post_af_frame = h.run_frame_only(vec![], Modifiers::NONE);
    let w_d_after = h.app.wb.sheet(0).cols.size(3);
    let w_e_after = h.app.wb.sheet(0).cols.size(4);
    let w_h_after = h.app.wb.sheet(0).cols.size(7);
    assert!(
        w_e_after > w_e_before + 30.0_f32 && w_h_after > w_h_before + 30.0_f32,
        "non-contiguous multi-col dblclick autofit must widen D/E/H: sel={:?} status={:?} before=({w_d_before},{w_e_before},{w_h_before}) after=({w_d_after},{w_e_after},{w_h_after})",
        h.app.sel_rects(),
        h.app.status,
    );
    emit_chain_json(
        "B",
        "c_noncontig_multicol_autofit",
        serde_json::json!({
            "autofit_total_ms": round3(autofit_ms),
            "widths_before": [round2(w_d_before as f64), round2(w_e_before as f64), round2(w_h_before as f64)],
            "widths_after": [
                round2(h.app.wb.sheet(0).cols.size(3) as f64),
                round2(h.app.wb.sheet(0).cols.size(4) as f64),
                round2(h.app.wb.sheet(0).cols.size(7) as f64),
            ],
            "dblclick_frames": summarize_frames(&af_dbl_frames),
            "post_autofit_frame": post_af_frame.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step B(d): Narrow-column General number formatting & rendering frames (40 scroll frames @ 125%)
    // ------------------------------------------------------------------
    h.app.apply_col_widths_undoable(vec![(3, 62.0_f32), (4, 48.0_f32)], "重置窄列宽".into());
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(2);
    let center = h.grid_center();
    let mut narrow_frames = Vec::with_capacity(40);
    for _ in 0..40 {
        narrow_frames.push(h.wheel_frame(center, Vec2::new(0.0_f32, -140.0_f32), Modifiers::NONE));
    }
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(1);
    emit_chain_json(
        "B",
        "d_narrow_general_scroll_40f",
        summarize_frames(&narrow_frames),
    );

    // ------------------------------------------------------------------
    // Step B(e): With filter hiding rows (~40% hidden): whole-sheet Find & Replace (Ctrl+H) + Row Insert/Delete
    // ------------------------------------------------------------------
    let t_flt_apply = Instant::now();
    {
        let allow_depts: HashSet<String> = [
            "零售一部", "零售二部", "政企大客", "电商渠道", "跨境海外", "供应链部",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        if let Some(f) = h.app.wb.sheet_mut(0).filter.as_mut() {
            f.allows.insert(1, allow_depts);
        }
    }
    h.app.recalc_filter_hidden();
    let filter_hide_ms = dur_ms(t_flt_apply.elapsed());
    let hidden_count = h.app.wb.sheet(0).hidden_rows.len();
    assert!(
        hidden_count > 3_500,
        "AutoFilter should hide ~40% of 10,500 rows, got {hidden_count}"
    );

    h.app.sel = (2, 1);
    h.app.sel_end = (2, 1);
    h.app.doc.view.extra_sel.clear();
    h.app.doc.view.bump_extra_sel_rev();
    h.app.find = FindState {
        open: true,
        tab: 1,
        find: "BATCH-OLD".into(),
        replace: "BATCH-NEW".into(),
        scope: 0,
        skip_hidden: true,
        skip_hidden_user_override: true,
        ..Default::default()
    };
    let t_rep = Instant::now();
    h.app.replace_all();
    let rep_dispatch_ms = dur_ms(t_rep.elapsed());
    let mut rep_frames = Vec::new();
    let rdl = Instant::now() + Duration::from_secs(30);
    while h.app.find_jobs.find_scan.is_some() && Instant::now() < rdl {
        rep_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
        std::thread::sleep(Duration::from_millis(1));
    }
    rep_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
    let rep_total_ms = dur_ms(t_rep.elapsed());
    let replace_status = h.app.status.clone();
    h.app.find.open = false;

    // Row insert & row delete while filter hides ~40% of rows
    let t_ins = Instant::now();
    h.app.structural(sheetcore::structural::Structural::InsertRows { at: 100, n: 5 });
    let ins_ms = dur_ms(t_ins.elapsed());
    let post_ins_frame = h.run_frame_only(vec![], Modifiers::NONE);

    let t_del = Instant::now();
    h.app.delete_rows_range(120, 129);
    let del_ms = dur_ms(t_del.elapsed());
    let post_del_frame = h.run_frame_only(vec![], Modifiers::NONE);

    emit_chain_json(
        "B",
        "e_filtered_replace_and_row_ops",
        serde_json::json!({
            "filter_hide_ms": round3(filter_hide_ms),
            "hidden_rows": hidden_count,
            "replace_dispatch_ms": round3(rep_dispatch_ms),
            "replace_total_ms": round2(rep_total_ms),
            "replace_status": replace_status,
            "replace_frames": summarize_frames(&rep_frames),
            "insert_5_rows_ms": round3(ins_ms),
            "post_insert_frame": post_ins_frame.to_json(),
            "delete_10_rows_ms": round3(del_ms),
            "post_delete_frame": post_del_frame.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step B(f): Continuous Ctrl+Z / Ctrl+Y Undo/Redo cycles (6 undo + 6 redo)
    // ------------------------------------------------------------------
    let steps_available = h.app.undo.depth().0.min(6);
    let mut undo_op_ms = Vec::new();
    let mut undo_frames = Vec::new();
    for _ in 0..steps_available {
        let tu = Instant::now();
        let ok = h.app.apply_undo(false);
        undo_op_ms.push(dur_ms(tu.elapsed()));
        assert!(ok, "Chain B undo step must succeed");
        undo_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
    }
    let mut redo_op_ms = Vec::new();
    let mut redo_frames = Vec::new();
    for _ in 0..steps_available {
        let tr = Instant::now();
        let ok = h.app.apply_undo(true);
        redo_op_ms.push(dur_ms(tr.elapsed()));
        assert!(ok, "Chain B redo step must succeed");
        redo_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
    }
    emit_chain_json(
        "B",
        "f_undo_redo_cycles",
        serde_json::json!({
            "cycles": steps_available,
            "undo_ops": summarize_durations(&undo_op_ms),
            "undo_per_step_ms": undo_op_ms.iter().map(|&v| round3(v)).collect::<Vec<_>>(),
            "undo_frames": summarize_frames(&undo_frames),
            "redo_ops": summarize_durations(&redo_op_ms),
            "redo_per_step_ms": redo_op_ms.iter().map(|&v| round3(v)).collect::<Vec<_>>(),
            "redo_frames": summarize_frames(&redo_frames),
        }),
    );

    let _ = h.run_frame_only(vec![], Modifiers::NONE);
    let snap_after = CacheMemSnapshot::capture(&h.app);
    emit_chain_json(
        "B",
        "mem_cache_delta",
        CacheMemSnapshot::delta_json(&snap_before, &snap_after),
    );
}

// ============================================================================
// Chain C: 10,000+-Row High-Fragmentation Sparse Selection Combo (5,869 extra_sel)
// ============================================================================

#[test]
fn perf_stateful_chain_c_sparse_selection_combo() {
    let mut h = StatefulHarness::new("perf-stateful-chain-c");
    let snap_before = CacheMemSnapshot::capture(&h.app);

    let total_rows = 11_738u32;
    let expected_blanks = (total_rows / 2) as usize;
    let row_amount = 20_000.25_f64;

    {
        let sh = h.app.wb.sheet_mut(0);
        sh.name = "高碎片选区压测".into();
        for r in (0..total_rows).step_by(2) {
            sh.set(r, 0, cell_num(row_amount));
            sh.set(r, 1, cell_text("已核销"));
            sh.set(r, 2, cell_num((r as f64) * 1.5_f64));
        }
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 3, total_rows - 1, 3)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        sh.hyperlinks.insert(
            (10, 3),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.invalid".into(),
                external: true,
                ..Default::default()
            },
        );
        sh.merges.merge_range(10, 3, 11, 3);
    }

    // Scaling probe: compare 500 extra_sel vs 5,868 extra_sel primitive counts
    h.app.sel = (1, 0);
    h.app.sel_end = (1, 0);
    h.app.doc.view.extra_sel = (1..500u32).map(|k| (k * 2 + 1, 0, k * 2 + 1, 0)).collect();
    h.app.doc.view.bump_extra_sel_rev();
    let _ = h.settle(2);
    let (scale_500_fm, _) = h.run_frame_measured(vec![], Modifiers::NONE);

    // Real Go To Special Blanks producing 5,869 discrete selections
    h.app.sel = (0, 0);
    h.app.sel_end = (total_rows - 1, 0);
    h.app.doc.view.extra_sel.clear();
    h.app.doc.view.bump_extra_sel_rev();
    let t_goto = Instant::now();
    h.app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    let goto_blanks_ms = dur_ms(t_goto.elapsed());
    assert_eq!(h.app.doc.view.extra_sel.len(), expected_blanks - 1);
    let _ = h.settle(2);
    let (scale_5869_fm, _) = h.run_frame_measured(vec![], Modifiers::NONE);

    emit_chain_json(
        "C",
        "setup_and_scaling",
        serde_json::json!({
            "total_rows": total_rows,
            "extra_sel_count": h.app.doc.view.extra_sel.len(),
            "goto_blanks_ms": round3(goto_blanks_ms),
            "scale_500_extra_sel": scale_500_fm.to_json(),
            "scale_5868_extra_sel": scale_5869_fm.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step C(a): Keep 5,869 sparse selections while scrolling & zooming for 60 frames
    // ------------------------------------------------------------------
    let center = h.grid_center();
    let zoom_plan = [1.0_f32, 1.25_f32, 0.8_f32, 1.15_f32, 0.9_f32, 1.0_f32];
    let mut scroll_frames = Vec::with_capacity(60);
    for i in 0..60usize {
        if i % 10 == 5 {
            h.app.set_zoom(zoom_plan[(i / 10) % zoom_plan.len()]);
        }
        scroll_frames.push(h.wheel_frame(center, Vec2::new(0.0_f32, -110.0_f32), Modifiers::NONE));
    }
    h.app.set_zoom(1.0_f32);
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(2);
    assert_eq!(h.app.doc.view.extra_sel.len(), expected_blanks - 1);
    emit_chain_json(
        "C",
        "a_scroll_zoom_5869_extra_sel_60f",
        summarize_frames(&scroll_frames),
    );

    // ------------------------------------------------------------------
    // Step C(b)-pre: Status bar live stats on 5,869 blanks (pre-fill)
    // ------------------------------------------------------------------
    h.app.app.prefs.stat_mask = 0b11_1111;
    h.app.app.prefs.stat_num_sep = StatNumberSep::ChineseUnit as u8;
    let t_st_pre = Instant::now();
    let mut st_pre_frames = Vec::new();
    let dl_pre = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl_pre {
        st_pre_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
        if h.app.caches.stats_job.is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let stats_pre_ms = dur_ms(t_st_pre.elapsed());

    // ------------------------------------------------------------------
    // Step C(c): Context menu preflight/open preserving all 5,869 rects
    // ------------------------------------------------------------------
    let mut menu_frames = Vec::new();
    let target_pt = h.cell_center(1, 0);
    let t_menu = Instant::now();
    let _ = h.click_pos(target_pt, PointerButton::Secondary, Modifiers::NONE, &mut menu_frames);
    let (mf_open, _) = h.run_frame_measured(vec![], Modifiers::NONE);
    menu_frames.push(mf_open);
    let menu_open_ms = dur_ms(t_menu.elapsed());
    assert!(
        h.app.interaction.ctx_menu.as_ref().is_some_and(|m| m.kind == CtxKind::Cell),
        "right click on sparse selection must open Cell context menu"
    );
    assert_eq!(h.app.doc.view.extra_sel.len(), expected_blanks - 1);
    let _ = h.press_key(Key::Escape, Modifiers::NONE, &mut menu_frames);
    assert!(h.app.interaction.ctx_menu.is_none());
    emit_chain_json(
        "C",
        "c_context_menu_preflight_open",
        serde_json::json!({
            "open_total_ms": round3(menu_open_ms),
            "frames": summarize_frames(&menu_frames),
        }),
    );

    // ------------------------------------------------------------------
    // Step C(d): Ctrl+1 Format Cells open & apply across all 5,869 sparse selections
    // ------------------------------------------------------------------
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let mut fmt_frames = Vec::new();
    let t_fmt_open = Instant::now();
    let _ = h.press_key(Key::Num1, ctrl, &mut fmt_frames);
    let fmt_open_ms = dur_ms(t_fmt_open.elapsed());
    assert!(h.app.dialogs.format.fmt_dlg, "Ctrl+1 must open Format Cells dialog");
    fmt_frames.push(h.run_frame_only(vec![], Modifiers::NONE));

    // Mutate bold + fill + number format and apply across all 5,869 rects
    h.app.dialogs.format.fmt_state.bold = true;
    h.app.dialogs.format.fmt_touched.bold = true;
    h.app.dialogs.format.fmt_state.fill = Some([255, 248, 220]);
    h.app.dialogs.format.fmt_touched.fill = true;
    h.app.dialogs.format.fmt_state.format = "#,##0.00".into();
    h.app.dialogs.format.fmt_touched.format = true;
    let t_fmt_apply = Instant::now();
    h.app.apply_format_dialog();
    let fmt_apply_ms = dur_ms(t_fmt_apply.elapsed());
    let post_fmt_frame = h.run_frame_only(vec![], Modifiers::NONE);
    assert!(!h.app.dialogs.format.fmt_dlg);
    assert!(h.app.wb.styles.get(h.app.wb.sheet(0).style_of(1, 0)).bold);
    assert!(h.app.wb.styles.get(h.app.wb.sheet(0).style_of(11_737, 0)).bold);
    emit_chain_json(
        "C",
        "d_ctrl1_format_cells_5869",
        serde_json::json!({
            "open_ms": round3(fmt_open_ms),
            "apply_ms": round3(fmt_apply_ms),
            "dialog_frames": summarize_frames(&fmt_frames),
            "post_apply_frame": post_fmt_frame.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step C(e): Ctrl+Enter batch fill (`=A1`) across all 5,869 sparse selections
    // ------------------------------------------------------------------
    h.app.begin_edit(Some("=A1".into()));
    let _ = h.run_frame_only(vec![], Modifiers::NONE);
    let mut fill_frames = Vec::new();
    let t_fill = Instant::now();
    let _ = h.press_key(Key::Enter, ctrl, &mut fill_frames);
    let fill_commit_ms = dur_ms(t_fill.elapsed());
    assert!(h.app.editing.is_none());
    assert_eq!(h.app.doc.view.extra_sel.len(), expected_blanks - 1);

    let t_recalc = Instant::now();
    let rdl = Instant::now() + Duration::from_secs(15);
    while h.app.wb.sheet(0).value(total_rows - 1, 0) != Value::Number(row_amount)
        && Instant::now() < rdl
    {
        fill_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
        std::thread::sleep(Duration::from_millis(2));
    }
    let fill_recalc_ms = dur_ms(t_recalc.elapsed());
    assert_eq!(h.app.wb.sheet(0).value(total_rows - 1, 0), Value::Number(row_amount));
    emit_chain_json(
        "C",
        "e_ctrl_enter_batch_fill_5869",
        serde_json::json!({
            "commit_ms": round3(fill_commit_ms),
            "recalc_settle_ms": round3(fill_recalc_ms),
            "frames": summarize_frames(&fill_frames),
        }),
    );

    // ------------------------------------------------------------------
    // Step C(b): Status bar live stats calculation & click-to-copy (Chinese 万/亿 grouping)
    // ------------------------------------------------------------------
    let expected_sum_pill = "求和: 1亿1738万1467.25";
    let t_stats = Instant::now();
    let mut stats_frames = Vec::new();
    let mut sum_rect = None;
    let dl = Instant::now() + Duration::from_secs(15);
    while Instant::now() < dl {
        let (fm, out) = h.run_frame_measured(vec![], Modifiers::NONE);
        stats_frames.push(fm);
        if let Some(r) = find_text_rect(&out.shapes, expected_sum_pill, true) {
            sum_rect = Some(r);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let stats_settle_ms = dur_ms(t_stats.elapsed());
    let sum_rect = sum_rect.expect("status bar must render Chinese 万/亿 Sum pill");

    let mut copy_frames = Vec::new();
    let t_scopy = Instant::now();
    let out_copy = h.click_pos(
        sum_rect.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut copy_frames,
    );
    let stats_copy_ms = dur_ms(t_scopy.elapsed());
    assert_eq!(copied_texts(&out_copy), vec!["117381467.25".to_string()]);
    emit_chain_json(
        "C",
        "b_status_bar_stats_chinese_unit_copy",
        serde_json::json!({
            "pre_fill_settle_ms": round3(stats_pre_ms),
            "post_fill_settle_ms": round3(stats_settle_ms),
            "click_to_copy_ms": round3(stats_copy_ms),
            "settle_frames": summarize_frames(&stats_frames),
            "copy_frames": summarize_frames(&copy_frames),
        }),
    );

    // ------------------------------------------------------------------
    // Step C(f): Immediate continuous Undo/Redo cycles (4 rounds x [Undo fill, Undo format, Redo format, Redo fill])
    // ------------------------------------------------------------------
    let mut undo_fill_ms = Vec::new();
    let mut undo_fmt_ms = Vec::new();
    let mut redo_fmt_ms = Vec::new();
    let mut redo_fill_ms = Vec::new();
    let mut ur_frames = Vec::new();
    for _ in 0..4 {
        let t1 = Instant::now();
        assert!(h.app.apply_undo(false));
        undo_fill_ms.push(dur_ms(t1.elapsed()));
        ur_frames.push(h.run_frame_only(vec![], Modifiers::NONE));

        let t2 = Instant::now();
        assert!(h.app.apply_undo(false));
        undo_fmt_ms.push(dur_ms(t2.elapsed()));
        ur_frames.push(h.run_frame_only(vec![], Modifiers::NONE));

        let t3 = Instant::now();
        assert!(h.app.apply_undo(true));
        redo_fmt_ms.push(dur_ms(t3.elapsed()));
        ur_frames.push(h.run_frame_only(vec![], Modifiers::NONE));

        let t4 = Instant::now();
        assert!(h.app.apply_undo(true));
        redo_fill_ms.push(dur_ms(t4.elapsed()));
        ur_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
    }
    emit_chain_json(
        "C",
        "f_undo_redo_cycles_5869",
        serde_json::json!({
            "rounds": 4,
            "undo_fill": summarize_durations(&undo_fill_ms),
            "undo_format": summarize_durations(&undo_fmt_ms),
            "redo_format": summarize_durations(&redo_fmt_ms),
            "redo_fill": summarize_durations(&redo_fill_ms),
            "post_op_frames": summarize_frames(&ur_frames),
        }),
    );

    let _ = h.run_frame_only(vec![], Modifiers::NONE);
    let snap_after = CacheMemSnapshot::capture(&h.app);
    emit_chain_json(
        "C",
        "mem_cache_delta",
        CacheMemSnapshot::delta_json(&snap_before, &snap_after),
    );
}

// ============================================================================
// Chain D: Pivot + Multi-Chart + Dense Shapes Rapid Switching & Typing/IME
// ============================================================================

#[test]
fn perf_stateful_chain_d_pivot_charts_shapes_ime_combo() {
    let mut h = StatefulHarness::new("perf-stateful-chain-d");
    let snap_before = CacheMemSnapshot::capture(&h.app);

    let date_sid = h.app.wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    let num_sid = h.app.wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..CellStyle::default()
    });

    let t_setup = Instant::now();
    h.app.wb.sheets[0].name = "综合看板".into();

    // Sheet 1: 10,000-row Pivot source with 365 dates, 250 stores, 8 regions, 12 categories
    let mut src_sheet = Sheet::new("万行源数据");
    for (c, hdr) in ["日期", "大区", "门店编码", "品类", "销售额", "毛利额"]
        .iter()
        .enumerate()
    {
        src_sheet.set(0, c as u32, cell_text(hdr));
    }
    let regions = ["华东", "华北", "华南", "西南", "西北", "东北", "华中", "港澳"];
    let cats = [
        "数码", "家电", "生鲜", "日百", "服饰", "美妆", "母婴", "医药", "文具", "家居", "粮油",
        "酒水",
    ];
    let n_src_rows = 10_000u32;
    for r in 1..=n_src_rows {
        let day_serial = 45_658.0_f64 + ((r - 1) % 365) as f64; // 2025-01-01 .. 2025-12-31
        src_sheet.set(r, 0, cell_num(day_serial));
        src_sheet.set_style(r, 0, date_sid);
        src_sheet.set(r, 1, cell_text(regions[(r as usize) % regions.len()]));
        src_sheet.set(r, 2, cell_text(&format!("ST-{:03}", (r % 250) + 1)));
        src_sheet.set(r, 3, cell_text(cats[(r as usize) % cats.len()]));
        let sales = 5_000.0_f64 + ((r * 97) % 45_000) as f64 + 0.5_f64;
        let profit = sales * (0.18_f64 + ((r % 15) as f64) * 0.01_f64);
        src_sheet.set(r, 4, cell_num(sales));
        src_sheet.set_style(r, 4, num_sid);
        src_sheet.set(r, 5, cell_num(profit));
        src_sheet.set_style(r, 5, num_sid);
    }
    h.app.wb.sheets.push(src_sheet);

    // Sheet 2: Heavy formula workload (8,000 SUM/SUMIFS/dependent formulas referencing $A$1 & Sheet 1)
    // so editing $A$1 in Step D(c) genuinely exceeds interactive sync recalc budget and runs bg recalc.
    let mut calc_sheet = Sheet::new("重算负载表");
    calc_sheet.set(0, 0, cell_num(1.0_f64));
    for r in 1..=2_000u32 {
        calc_sheet.set(
            r,
            0,
            cell_formula(&format!(
                "=SUMIFS(万行源数据!$E$2:$E$10001,万行源数据!$B$2:$B$10001,\"华东\")+SUM(万行源数据!E{}:E{})+$A$1",
                r + 1,
                (r + 120).min(n_src_rows + 1)
            )),
        );
        calc_sheet.set(
            r,
            1,
            cell_formula(&format!(
                "=AVERAGE(万行源数据!F{}:F{})+A{}",
                r + 1,
                (r + 120).min(n_src_rows + 1),
                r + 1
            )),
        );
        calc_sheet.set(
            r,
            2,
            cell_formula(&format!(
                "=IF(A{}>B{},A{}*0.13,B{}*0.06)",
                r + 1,
                r + 1,
                r + 1,
                r + 1
            )),
        );
        calc_sheet.set(
            r,
            3,
            cell_formula(&format!("=A{}+B{}+C{}", r + 1, r + 1, r + 1)),
        );
    }
    h.app.wb.sheets.push(calc_sheet);

    // Populate a small chart-source block on Sheet 0 at A1:E9 so 4 charts bind cleanly
    {
        let sh0 = h.app.wb.sheet_mut(0);
        for (c, hdr) in ["大区", "一季度", "二季度", "三季度", "四季度"].iter().enumerate() {
            sh0.set(0, c as u32, cell_text(hdr));
        }
        for (i, reg) in regions.iter().enumerate() {
            let r = (i + 1) as u32;
            sh0.set(r, 0, cell_text(reg));
            for q in 1..=4u32 {
                sh0.set(r, q, cell_num(100_000.0_f64 + ((i as u32 * 7 + q * 13) as f64) * 9_500.0_f64));
            }
        }
    }

    sheetcore::formula::recalc_all(&mut h.app.wb);
    h.app.set_deps(sheetcore::formula::deps::Deps::build(&h.app.wb).into());
    h.app.doc.calc.deps_built = true;

    // Create native PivotTable on Sheet 0 at A12 backed by Sheet 1 A1:F10001
    // Row fields: 日期 (col 0, 365 dates) + 门店编码 (col 2, 250 stores); Values: Sum(销售额), Sum(毛利额)
    assert!(h.app.switch_sheet_view(1));
    h.app.sel = (0, 0);
    h.app.sel_end = (n_src_rows, 5);
    h.app.open_pivot_create_wizard(None);
    let mut wiz = h
        .app
        .pivot_ui
        .create_wizard
        .take()
        .expect("pivot create wizard should open");
    wiz.dest_new_sheet = false;
    wiz.dest_sheet_idx = 0;
    wiz.dest_cell_text = "A12".into();
    wiz.selected_preset = Some(0);
    h.app.create_pivot_from_wizard(wiz);
    assert_eq!(h.app.sheet_idx, 0);
    assert_eq!(h.app.wb.pivots.len(), 1);
    let pid = h.app.wb.pivots[0].id;
    // Configure 2 row fields: Date (col 0) + Store (col 2) and 2 values: Sales (col 4) + Profit (col 5)
    {
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_multi::{AxisField, ShowAs, ValueField};
        let model = &mut h.app.wb.pivots[0];
        model.spec.rows = vec![AxisField::plain(0), AxisField::plain(2)];
        model.spec.cols.clear();
        model.spec.values = vec![
            ValueField {
                col: 4,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            },
            ValueField {
                col: 5,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            },
        ];
        model.ensure_ext_synced();
    }
    h.app.refresh_pivots_modern(true);
    {
        let dl_p = Instant::now() + Duration::from_secs(30);
        while h.app.pivot_ui.bg_rx.is_some() && Instant::now() < dl_p {
            let _ = h.run_frame_only(vec![], Modifiers::NONE);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let pivot_rect = h.app.wb.pivots[0].rect;
    assert!(
        pivot_rect.2 - pivot_rect.0 > 100,
        "pivot with 365 dates x 250 stores should materialize hundreds/thousands of rows, got {pivot_rect:?}"
    );

    // Add 4 live Charts (Column, Line, Bar, Pie) placed cleanly in cols 5..11 (never covered by right sidebar)
    let chart_specs = [
        ("区域季度柱图", ChartKind::Column, (1u32, 5u32, 9u32, 8u32)),
        ("趋势折线图", ChartKind::Line, (1u32, 9u32, 9u32, 12u32)),
        ("横向条形图", ChartKind::Bar, (11u32, 5u32, 19u32, 8u32)),
        ("占比饼图", ChartKind::Pie, (11u32, 9u32, 19u32, 12u32)),
    ];
    for (title, kind, anchor) in chart_specs {
        let mut ch = build_smart_chart(
            h.app.wb.sheet(0),
            "综合看板",
            (0, 0, 8, 4),
            title,
            kind,
            false,
            Some(&h.app.wb.styles),
            h.app.wb.date_system,
        );
        ch.anchor = anchor;
        ch.placement = sheetcore::charts::ChartPlacement::CellFit;
        ch.legend = true;
        assert!(h.app.insert_chart_in_memory(ch).is_some());
    }
    assert_eq!(h.app.wb.sheet(0).charts.len(), 4);

    // Add 24 diverse WPS Shapes laid out in a visible 6x4 grid below charts (x stays left of right sidebar)
    let shape_kinds = [
        ShapeKind::RoundedRect,
        ShapeKind::Diamond,
        ShapeKind::Ellipse,
        ShapeKind::Rect,
        ShapeKind::Triangle,
        ShapeKind::Hexagon,
        ShapeKind::ArrowLine,
        ShapeKind::Pentagon,
    ];
    let (cols_ax, rows_ax) = h.app.view_axes();
    let base_sx = cols_ax.pos(5) + 4.0_f32;
    let base_sy = rows_ax.pos(21) + 4.0_f32;
    for i in 0..24usize {
        let col_slot = (i % 6) as f32;
        let row_slot = (i / 6) as f32;
        let sx = base_sx + col_slot * 84.0_f32;
        let sy = base_sy + row_slot * 48.0_f32;
        let kind = shape_kinds[i % shape_kinds.len()];
        h.app.tb_create_kind(sx, sy, 74.0_f32, 38.0_f32, kind);
        let idx = h.app.wb.sheet(0).textboxes.len() - 1;
        let tb = &mut h.app.wb.sheets[0].textboxes[idx];
        tb.text = format!("节点-{:02}", i + 1);
        tb.fill = Some([222, 235, 247]);
        tb.line = Some([47, 85, 151]);
        tb.shadow = i % 3 == 0;
    }
    assert_eq!(h.app.wb.sheet(0).textboxes.len(), 24);

    h.app.clear_canvas_focus();
    if let Some(slot) = h.app.active_non_ai_sidebar() {
        h.app.close_non_ai_sidebar(slot, CloseReason::Preempted);
    }
    h.app.sel = (10, 0);
    h.app.sel_end = (10, 0);
    h.app.doc.view.scroll = Vec2::ZERO;
    let setup_ms = dur_ms(t_setup.elapsed());
    let (base_fm, _) = h.settle(2);
    emit_chain_json(
        "D",
        "setup",
        serde_json::json!({
            "src_rows": n_src_rows,
            "calc_formulas": 8_000,
            "pivot_rect": pivot_rect,
            "charts": h.app.wb.sheet(0).charts.len(),
            "shapes": h.app.wb.sheet(0).textboxes.len(),
            "setup_ms": round2(setup_ms),
            "baseline_frame": base_fm.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step D(a): Pivot filter dropdown (open / wildcard search / invert / value & date rules / manual sort dialog) + refresh
    // ------------------------------------------------------------------
    let drain_pivot_bg = |h: &mut StatefulHarness| -> f64 {
        if h.app.pivot_ui.bg_rx.is_none() {
            return 0.0_f64;
        }
        let tb = Instant::now();
        let dl_p = Instant::now() + Duration::from_secs(30);
        while h.app.pivot_ui.bg_rx.is_some() && Instant::now() < dl_p {
            let _ = h.run_frame_only(vec![], Modifiers::NONE);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            h.app.pivot_ui.bg_rx.is_none(),
            "pivot background refresh must drain cleanly"
        );
        dur_ms(tb.elapsed())
    };

    // 1) Store field (250 items): open -> wait ready -> wildcard search "*01*" -> uncheck ST-001 -> invert -> OK
    let t_pf_open = Instant::now();
    h.app.open_pivot_grid_filter(
        pid,
        PivotFilterTarget::RowField(1),
        egui::pos2(220.0_f32, 200.0_f32),
    );
    let pf_store_open_ms = dur_ms(t_pf_open.elapsed());
    let mut pf_store_frames = Vec::new();
    let mut store_ready = false;
    {
        let dl_scope = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl_scope {
            let (fm, out) = h.run_frame_measured(vec![], Modifiers::NONE);
            pf_store_frames.push(fm);
            if find_text_rect(&out.shapes, "反选", true).is_some()
                && find_text_rect(&out.shapes, "ST-001", true).is_some()
            {
                store_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(store_ready, "store filter popup must finish loading checklist items");
    // Wildcard search "*01*" across 5 frames
    let mut out_wild = h
        .run_frame_measured(vec![egui::Event::Text("*01*".into())], Modifiers::NONE)
        .1;
    for _ in 0..4 {
        let (fm, out) = h.run_frame_measured(vec![], Modifiers::NONE);
        pf_store_frames.push(fm);
        out_wild = out;
    }
    assert!(
        find_text_rect(&out_wild.shapes, "仅选结果", true).is_some()
            && find_text_rect(&out_wild.shapes, "ST-002", true).is_none(),
        "wildcard query *01* must actively filter store checklist (hiding ST-002 and showing 仅选结果)"
    );
    // Uncheck ST-001 first so inverting the 13 matched items leaves ST-001 checked (1 > 0 -> OK enabled)
    let st001_r = find_text_rect(&out_wild.shapes, "ST-001", true)
        .expect("ST-001 must be visible under wildcard *01* search");
    let out_after_uncheck = h.click_pos(
        st001_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut pf_store_frames,
    );
    let inv_r = find_text_rect(&out_after_uncheck.shapes, "反选", true)
        .or_else(|| find_text_rect(&out_wild.shapes, "反选", true))
        .expect("store filter 反选 button must be found and clickable");
    let _ = h.click_pos(
        inv_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut pf_store_frames,
    );
    let (_, out_store_ok) = h.run_frame_measured(vec![], Modifiers::NONE);
    let t_store_apply = Instant::now();
    let ok_r = find_text_rect(&out_store_ok.shapes, "确定", true)
        .expect("store filter 确定 button must be found and clickable");
    let _ = h.click_pos(
        ok_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut pf_store_frames,
    );
    let pf_store_apply_ms = dur_ms(t_store_apply.elapsed());
    assert!(
        h.app.pivot_ui.grid_filter.is_none(),
        "clicking store filter 确定 must commit and close popup without manual fallback"
    );
    let _ = drain_pivot_bg(&mut h);
    assert_eq!(
        h.app.wb.pivots[0].options.row_ext[1].hidden_items.len(),
        249,
        "wildcard *01* + uncheck ST-001 + 反选 + 确定 must hide 249/250 stores"
    );
    assert!(
        !h.app.wb.pivots[0].options.row_ext[1]
            .hidden_items
            .iter()
            .any(|s| s == "ST-001"),
        "ST-001 must remain the single kept store after invert"
    );

    // 2) Value rule (Top 10 direct dialog via mode=1 -> OK)
    let t_val_open = Instant::now();
    h.app.open_pivot_grid_filter_mode(
        pid,
        PivotFilterTarget::RowField(1),
        egui::pos2(220.0_f32, 200.0_f32),
        1,
    );
    let val_open_ms = dur_ms(t_val_open.elapsed());
    let mut val_frames = Vec::new();
    let (vf1, out_vf1) = h.run_frame_measured(vec![], Modifiers::NONE);
    val_frames.push(vf1);
    let (vf2, out_vf2) = h.run_frame_measured(vec![], Modifiers::NONE);
    val_frames.push(vf2);
    let t_val_apply = Instant::now();
    let val_ok_r = find_text_rect(&out_vf2.shapes, "确定", true)
        .or_else(|| find_text_rect(&out_vf1.shapes, "确定", true))
        .expect("Top 10 value rule dialog 确定 button must be found and clickable");
    let _ = h.click_pos(
        val_ok_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut val_frames,
    );
    let val_apply_ms = dur_ms(t_val_apply.elapsed());
    assert!(
        h.app.pivot_ui.grid_filter.is_none(),
        "clicking Top 10 确定 must immediately commit and close pivot filter popup"
    );
    let _ = drain_pivot_bg(&mut h);
    assert!(
        h.app.wb.pivots[0].options.row_ext[1].top_n.is_some(),
        "Top 10 value rule must be persisted on store row field"
    );

    // 3) Date field (365 dates!): open date-tree popup + render 8 frames + open Date Filters submenu -> apply relative date rule
    let t_date_open = Instant::now();
    h.app.open_pivot_grid_filter(
        pid,
        PivotFilterTarget::RowField(0),
        egui::pos2(220.0_f32, 200.0_f32),
    );
    let date_open_ms = dur_ms(t_date_open.elapsed());
    let mut date_frames = Vec::new();
    let mut last_date_out = None;
    {
        let dl_date = Instant::now() + Duration::from_secs(5);
        for i in 0..40 {
            let (fm, out) = h.run_frame_measured(vec![], Modifiers::NONE);
            date_frames.push(fm);
            let ready = find_text_rect(&out.shapes, "日期筛选", false).is_some()
                && find_text_rect(&out.shapes, "反选", true).is_some();
            last_date_out = Some(out);
            if i >= 7 && (ready || Instant::now() >= dl_date) {
                break;
            }
            if !ready {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    let out_d = last_date_out.expect("date filter popup must render");
    let df_r = find_text_rect(&out_d.shapes, "日期筛选", false)
        .expect("date filter 日期筛选 submenu row must be found");
    let td = Instant::now();
    let (fm_h1, _) = h.run_frame_measured(
        vec![egui::Event::PointerMoved(df_r.center())],
        Modifiers::NONE,
    );
    date_frames.push(fm_h1);
    let (fm_h2, out_sub) = h.run_frame_measured(
        vec![egui::Event::PointerMoved(df_r.center())],
        Modifiers::NONE,
    );
    date_frames.push(fm_h2);
    let yr_r = find_text_rect(&out_sub.shapes, "今年", false)
        .or_else(|| find_text_rect(&out_sub.shapes, "本月", false))
        .expect("date filter relative rule (今年/本月) must be visible in submenu");
    let _ = h.click_pos(
        yr_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut date_frames,
    );
    let date_rule_ms = dur_ms(td.elapsed());
    assert!(
        h.app.pivot_ui.grid_filter.is_none(),
        "clicking relative date rule must immediately commit and close pivot filter popup"
    );
    let _ = drain_pivot_bg(&mut h);
    assert!(
        h.app.wb.pivots[0].options.row_ext[0].date_filter.is_some(),
        "relative date filter must be persisted on date row field"
    );

    // 4) Manual Sort Dialog (PivotMoreSortDialog) with 250 store items
    let t_msort_open = Instant::now();
    h.app.pivot_open_more_sort_dialog_for_target(pid, true, 1);
    let msort_open_ms = dur_ms(t_msort_open.elapsed());
    let mut msort_frames = Vec::new();
    let (expected_first, expected_second) = {
        let dlg = h
            .app
            .pivot_ui
            .more_sort
            .as_mut()
            .expect("manual sort dialog must open");
        dlg.direction = 0; // Manual
        assert!(
            dlg.manual_items.len() >= 10,
            "manual sort dialog must list store items, got {}",
            dlg.manual_items.len()
        );
        dlg.manual_items.swap(0, 9);
        dlg.manual_items.swap(1, 5);
        (dlg.manual_items[0].0.clone(), dlg.manual_items[1].0.clone())
    };
    let mut last_msort_out = None;
    for _ in 0..10 {
        let (fm, out) = h.run_frame_measured(vec![], Modifiers::NONE);
        msort_frames.push(fm);
        last_msort_out = Some(out);
    }
    let t_msort_apply = Instant::now();
    let out_ms = last_msort_out.expect("manual sort dialog must render");
    let msort_ok_r = find_text_rect(&out_ms.shapes, "确定", true)
        .expect("manual sort dialog 确定 button must be found and clickable");
    let _ = h.click_pos(
        msort_ok_r.center(),
        PointerButton::Primary,
        Modifiers::NONE,
        &mut msort_frames,
    );
    let msort_apply_ms = dur_ms(t_msort_apply.elapsed());
    assert!(
        h.app.pivot_ui.more_sort.is_none(),
        "clicking manual sort 确定 must commit and close dialog without manual fallback"
    );
    let _ = drain_pivot_bg(&mut h);
    assert_eq!(
        h.app.wb.pivots[0].options.row_ext[1].sort,
        sheetcore::pivot_engine::FieldSortMode::Manual,
        "store field sort mode must switch to Manual"
    );
    assert_eq!(
        h.app.wb.pivots[0].options.row_ext[1]
            .manual_order
            .first()
            .map(String::as_str),
        Some(expected_first.as_str()),
        "manual sort first item must reflect swapped order"
    );
    assert_eq!(
        h.app.wb.pivots[0].options.row_ext[1]
            .manual_order
            .get(1)
            .map(String::as_str),
        Some(expected_second.as_str()),
        "manual sort second item must reflect swapped order"
    );

    // 5) Mutate source sheet & full Pivot refresh (selecting inside pivot!)
    for r in 1..=200u32 {
        h.app.wb.sheet_mut(1).set(r, 4, cell_num(88_888.0_f64 + r as f64));
    }
    let pr_now = h.app.wb.pivots[0].rect;
    h.app.sel = ((pr_now.0 + 1).min(pr_now.2), pr_now.1);
    h.app.sel_end = h.app.sel;
    let t_ref = Instant::now();
    h.app.refresh_pivots_modern(false);
    let refresh_ui_ms = dur_ms(t_ref.elapsed());
    let refresh_bg_ms = drain_pivot_bg(&mut h);
    let post_ref_fm = h.run_frame_only(vec![], Modifiers::NONE);

    emit_chain_json(
        "D",
        "a_pivot_filter_rules_sort_refresh",
        serde_json::json!({
            "store_open_ms": round3(pf_store_open_ms),
            "store_apply_ms": round3(pf_store_apply_ms),
            "store_popup_frames": summarize_frames(&pf_store_frames),
            "value_rule_open_ms": round3(val_open_ms),
            "value_rule_apply_ms": round3(val_apply_ms),
            "value_rule_frames": summarize_frames(&val_frames),
            "date_open_ms": round3(date_open_ms),
            "date_rule_apply_ms": round3(date_rule_ms),
            "date_tree_frames": summarize_frames(&date_frames),
            "manual_sort_open_ms": round3(msort_open_ms),
            "manual_sort_apply_ms": round3(msort_apply_ms),
            "manual_sort_frames": summarize_frames(&msort_frames),
            "pivot_refresh_ms": round3(refresh_ui_ms),
            "pivot_refresh_bg_ms": round3(refresh_bg_ms),
            "post_refresh_frame": post_ref_fm.to_json(),
        }),
    );

    // ------------------------------------------------------------------
    // Step D(b): Rapidly alternate clicking across Pivot, 4 Charts, and 24 WPS Shapes for 30 rounds
    //            (including drag, resize, rotate, multi-select align, and right sidebar switching)
    // ------------------------------------------------------------------
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(2);
    let piv_rect_now = h.app.wb.pivots[0].rect;
    let piv_pt = h.cell_center((piv_rect_now.0 + 1).min(piv_rect_now.2), piv_rect_now.1);
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };

    let mut switch_frames = Vec::new();
    let mut drag_shape_ms = Vec::new();
    let mut resize_shape_ms = Vec::new();
    let mut rotate_shape_ms = Vec::new();
    let mut align_shape_ms = Vec::new();
    let mut sidebar_switches = 0usize;

    for round in 0..30usize {
        // 1. Click PivotTable -> opens PivotFields sidebar
        let _ = h.click_pos(piv_pt, PointerButton::Primary, Modifiers::NONE, &mut switch_frames);
        if h.app.active_non_ai_sidebar() == Some(RightSidebarSlot::PivotFields) {
            sidebar_switches += 1;
        }

        // 2. Double-click Chart (round % 4) -> opens ChartStudio sidebar
        let ci = round % 4;
        let ch_pt = h.chart_rect(ci).center();
        let _ = h.double_click_pos(ch_pt, Modifiers::NONE, &mut switch_frames);
        if h.app.active_non_ai_sidebar() == Some(RightSidebarSlot::ChartStudio) {
            sidebar_switches += 1;
        }

        // 3. Click Shape (round % 24) + open ShapeStudio sidebar
        let si = round % 24;
        let sh_rect = h.shape_rect(si);
        let _ = h.click_pos(sh_rect.center(), PointerButton::Primary, Modifiers::NONE, &mut switch_frames);
        if h.app.interaction.selected_shape().is_some() {
            h.app.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
            switch_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
            sidebar_switches += 1;
        }

        // 4. Every 3rd round: drag move + resize + rotate + multi-select align 6 shapes
        if round % 3 == 0 {
            let sr = h.shape_rect(si);
            let td = Instant::now();
            let _ = h.drag_steps(
                sr.center(),
                sr.center() + Vec2::new(14.0_f32, 8.0_f32),
                4,
                Modifiers::NONE,
                &mut switch_frames,
            );
            drag_shape_ms.push(dur_ms(td.elapsed()));

            // Resize bottom-right handle
            let sr2 = h.shape_rect(si);
            let tr = Instant::now();
            let _ = h.drag_steps(
                sr2.right_bottom(),
                sr2.right_bottom() + Vec2::new(12.0_f32, 6.0_f32),
                4,
                Modifiers::NONE,
                &mut switch_frames,
            );
            resize_shape_ms.push(dur_ms(tr.elapsed()));

            // Rotate handle (skip open ArrowLine which doesn't support rotation)
            let kind_now = h.app.wb.sheet(0).textboxes[si].kind;
            if kind_now.capabilities().supports_rotation {
                let sr3 = h.shape_rect(si);
                let rot_deg = h.app.wb.sheet(0).textboxes[si].rot_deg;
                let rot_pt = crate::shape_geometry::rotate_handle_pos(sr3, rot_deg);
                let trot = Instant::now();
                let _ = h.drag_steps(
                    rot_pt,
                    rot_pt + Vec2::new(26.0_f32, 12.0_f32),
                    4,
                    Modifiers::NONE,
                    &mut switch_frames,
                );
                rotate_shape_ms.push(dur_ms(trot.elapsed()));
            }

            // Multi-select 6 shapes + align
            let base = (round / 3) % 4 * 6;
            let _ = h.click_pos(
                h.shape_rect(base).center(),
                PointerButton::Primary,
                Modifiers::NONE,
                &mut switch_frames,
            );
            for k in 1..6usize {
                let idx = (base + k) % 24;
                let _ = h.click_pos(
                    h.shape_rect(idx).center(),
                    PointerButton::Primary,
                    ctrl,
                    &mut switch_frames,
                );
            }
            let ta = Instant::now();
            h.app.tb_align_selected(if round % 6 == 0 { "Top" } else { "DistH" });
            align_shape_ms.push(dur_ms(ta.elapsed()));
            switch_frames.push(h.run_frame_only(vec![], Modifiers::NONE));
        }
    }

    emit_chain_json(
        "D",
        "b_rapid_pivot_chart_shape_switch_30r",
        serde_json::json!({
            "rounds": 30,
            "sidebar_switches": sidebar_switches,
            "all_frames": summarize_frames(&switch_frames),
            "shape_drag": summarize_durations(&drag_shape_ms),
            "shape_resize": summarize_durations(&resize_shape_ms),
            "shape_rotate": summarize_durations(&rotate_shape_ms),
            "shape_multiselect_align": summarize_durations(&align_shape_ms),
        }),
    );

    // ------------------------------------------------------------------
    // Step D(c): Rapid continuous typing & Chinese IME formula editing overlaid with
    //            cursor moves & wheel scroll during active background recalculation
    // ------------------------------------------------------------------
    h.app.clear_canvas_focus();
    if let Some(slot) = h.app.active_non_ai_sidebar() {
        h.app.close_non_ai_sidebar(slot, CloseReason::Preempted);
    }
    assert!(h.app.switch_sheet_view(2)); // Heavy 8,000-formula calc sheet
    h.app.doc.view.scroll = Vec2::ZERO;
    let _ = h.settle(2);

    let recalc_in_flight = |app: &SheetApp| {
        app.tasks.recalc_pending()
            || app.doc.calc.bg_recalc_rx.is_some()
            || app.doc.calc.deps_pending
            || app.tasks.open_rx.is_some()
    };
    let Value::Number(a2_before) = h.app.wb.sheet(2).value(1, 0) else {
        panic!("Sheet 2 A2 must have an initial evaluated number");
    };

    // Trigger genuine interactive background recalculation by editing A1 (depended on by 8,000 formulas)
    h.app.sel = (0, 0);
    h.app.sel_end = (0, 0);
    let t_trig = Instant::now();
    h.app.begin_edit(Some("42.5".into()));
    assert!(
        h.app.commit_edit(None),
        "editing A1 on calc sheet must succeed"
    );
    let trigger_edit_ms = dur_ms(t_trig.elapsed());
    let bg_active_at_start = recalc_in_flight(&h.app);
    let mut final_a1 = 42.5_f64;
    let mut frames_during_bg_recalc = 0usize;

    let center = h.grid_center();
    let mut typing_frames = Vec::with_capacity(64);
    let mut ime_cycles = 0usize;

    // 64 continuous interactive frames during active background recalc
    for step in 0..8u32 {
        // Re-trigger interactive bg recalc if previous finished so bg recalc overlaps typing
        if step > 0 && step % 3 == 0 && !recalc_in_flight(&h.app) {
            h.app.sel = (0, 0);
            h.app.sel_end = (0, 0);
            h.app.ensure_visible();
            let next_a1 = 42.5_f64 + step as f64;
            h.app.begin_edit(Some(format!("{next_a1}")));
            assert!(
                h.app.commit_edit(None),
                "re-triggering A1 edit at step {step} must succeed"
            );
            final_a1 = next_a1;
        }
        let target_r = 2 + step;
        h.app.sel = (target_r, 5);
        h.app.sel_end = (target_r, 5);
        h.app.ensure_visible();

        // 1) Direct Chinese IME composition & commit into F3:F10
        for evs in [
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("cai".into())),
            ],
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into()))],
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
                egui::Event::Ime(egui::ImeEvent::Commit("财务复核".into())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
            vec![
                key_ev(Key::Enter, true, Modifiers::NONE),
                key_ev(Key::Enter, false, Modifiers::NONE),
            ],
        ] {
            if recalc_in_flight(&h.app) {
                frames_during_bg_recalc += 1;
            }
            typing_frames.push(h.run_frame_only(evs, Modifiers::NONE));
        }
        assert!(
            h.app.editing.is_none(),
            "IME Enter at F{} must finish editing",
            target_r + 1
        );
        if h.app.wb.sheet(2).value(target_r, 5) == Value::text("财务复核") {
            ime_cycles += 1;
        }

        // 2) Rapid formula typing into adjacent col G (G3:G10) + Enter commit
        h.app.sel = (target_r, 6);
        h.app.sel_end = (target_r, 6);
        h.app.ensure_visible();
        let fml_chars = format!("=SUM(A{}:D{})", target_r + 1, target_r + 1);
        h.app.begin_edit(Some("=".into()));
        if recalc_in_flight(&h.app) {
            frames_during_bg_recalc += 1;
        }
        typing_frames.push(h.run_frame_only(
            vec![egui::Event::Text(fml_chars[1..].to_owned())],
            Modifiers::NONE,
        ));
        assert_eq!(
            h.app.editing.as_ref().map(|e| e.buf.as_str()),
            Some(fml_chars.as_str()),
            "formula typing at G{} must populate the inline editor buffer",
            target_r + 1
        );
        if recalc_in_flight(&h.app) {
            frames_during_bg_recalc += 1;
        }
        typing_frames.push(h.run_frame_only(
            vec![
                key_ev(Key::Enter, true, Modifiers::NONE),
                key_ev(Key::Enter, false, Modifiers::NONE),
            ],
            Modifiers::NONE,
        ));
        assert!(
            h.app.editing.is_none(),
            "formula Enter at G{} must commit and close editor",
            target_r + 1
        );

        // 3) Overlaid cursor arrow moves + wheel scroll frames
        if recalc_in_flight(&h.app) {
            frames_during_bg_recalc += 1;
        }
        typing_frames.push(h.run_frame_only(
            vec![
                key_ev(Key::ArrowDown, true, Modifiers::NONE),
                key_ev(Key::ArrowDown, false, Modifiers::NONE),
            ],
            Modifiers::NONE,
        ));
        if recalc_in_flight(&h.app) {
            frames_during_bg_recalc += 1;
        }
        typing_frames.push(h.wheel_frame(center, Vec2::new(0.0_f32, -80.0_f32), Modifiers::NONE));
    }

    // Drain any remaining background recalc cleanly and assert 0 pending tasks remain
    let dl_end = Instant::now() + Duration::from_secs(30);
    while recalc_in_flight(&h.app) && Instant::now() < dl_end {
        let _ = h.run_frame_only(vec![], Modifiers::NONE);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !recalc_in_flight(&h.app) && !h.app.tasks.busy,
        "background recalc must drain completely with 0 pending tasks (recalc_pending={}, bg_rx={}, deps_pending={}, busy={})",
        h.app.tasks.recalc_pending(),
        h.app.doc.calc.bg_recalc_rx.is_some(),
        h.app.doc.calc.deps_pending,
        h.app.tasks.busy,
    );
    assert_eq!(
        ime_cycles, 8,
        "all 8 IME composition cycles must actually commit into F3:F10"
    );
    assert!(
        bg_active_at_start || frames_during_bg_recalc > 0,
        "editing A1 on 8,000-formula heavy sheet must exercise real background recalc activity (bg_active_at_start={bg_active_at_start}, frames_during_bg_recalc={frames_during_bg_recalc})"
    );

    // Verify Sheet 2 A2 actually recalculated against updated A1 & mutated 万行源数据, and verify every F3:F10 & G3:G10 cell
    {
        let sh1 = h.app.wb.sheet(1);
        let sh2 = h.app.wb.sheet(2);
        let mut expected_sumifs = 0.0_f64;
        let mut expected_window = 0.0_f64;
        for r in 1..=n_src_rows {
            if let Value::Number(v) = sh1.value(r, 4) {
                if sh1.value(r, 1) == Value::text("华东") {
                    expected_sumifs += v;
                }
                if r <= 120 {
                    expected_window += v;
                }
            }
        }
        let expected_a2 = expected_sumifs + expected_window + final_a1;
        let Value::Number(a2_after) = sh2.value(1, 0) else {
            panic!("Sheet 2 A2 must evaluate to a number after recalc, got {:?}", sh2.value(1, 0));
        };
        assert!(
            (a2_after - a2_before).abs() > 1.0 && (a2_after - expected_a2).abs() < 1e-2,
            "Sheet 2 A2 must recalculate accurately: before={a2_before}, after={a2_after}, expected={expected_a2}"
        );
        for r in 2..10u32 {
            assert_eq!(
                sh2.value(r, 5),
                Value::text("财务复核"),
                "F{} must hold committed Chinese IME text",
                r + 1
            );
            let expected_fml = format!("=SUM(A{}:D{})", r + 1, r + 1);
            assert_eq!(
                sh2.formula_of(r, 6),
                Some(expected_fml.as_str()),
                "G{} must hold committed SUM formula",
                r + 1
            );
            let mut row_sum = 0.0_f64;
            for c in 0..4u32 {
                match sh2.value(r, c) {
                    Value::Number(v) if v.is_finite() => row_sum += v,
                    other => panic!("Sheet 2 ({r}, {c}) must be a finite number, got {other:?}"),
                }
            }
            match sh2.value(r, 6) {
                Value::Number(g_val) if g_val.is_finite() => {
                    assert!(
                        (g_val - row_sum).abs() < 1e-2,
                        "G{} formula result mismatch: got={g_val}, expected={row_sum}",
                        r + 1
                    );
                }
                other => panic!("G{} must evaluate to finite number, got {other:?}", r + 1),
            }
        }
    }

    emit_chain_json(
        "D",
        "c_typing_ime_formula_scroll_bg_recalc",
        serde_json::json!({
            "trigger_edit_ms": round3(trigger_edit_ms),
            "bg_recalc_active_at_start": bg_active_at_start,
            "frames_during_bg_recalc": frames_during_bg_recalc,
            "ime_cycles": ime_cycles,
            "frames": summarize_frames(&typing_frames),
        }),
    );

    let _ = h.run_frame_only(vec![], Modifiers::NONE);
    let snap_after = CacheMemSnapshot::capture(&h.app);
    emit_chain_json(
        "D",
        "mem_cache_delta",
        CacheMemSnapshot::delta_json(&snap_before, &snap_after),
    );
}
