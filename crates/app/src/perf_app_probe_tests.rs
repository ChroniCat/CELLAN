//! Phase 1 App-layer end-to-end performance profiling probe.
//!
//! Run in release mode (offline, isolated D-drive target/temp/localappdata):
//!   cargo test --release --offline -p app --no-default-features --features glow --bin app perf_app_probe -- --ignored --nocapture --test-threads=1

use super::*;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn stats(samples: &[f64]) -> (f64, f64, f64, f64, usize) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0, 0.0, 0);
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean = s.iter().sum::<f64>() / s.len() as f64;
    let p50 = s[s.len() / 2];
    let p95 = s[((s.len() as f64 * 0.95).ceil() as usize).saturating_sub(1).min(s.len() - 1)];
    let max = *s.last().unwrap();
    let gt16 = s.iter().filter(|&&v| v > 16.67).count();
    (mean, p50, p95, max, gt16)
}

fn run_full_frame(app: &mut SheetApp, ctx: &egui::Context) -> (f64, f64, usize, usize, usize) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let t0 = Instant::now();
    let out = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
    let upd_ms = ms(t0.elapsed());
    let shapes_len = out.shapes.len();
    let t1 = Instant::now();
    let meshes = ctx.tessellate(out.shapes, out.pixels_per_point);
    let tess_ms = ms(t1.elapsed());
    let mesh_count = meshes.len();
    let tris: usize = meshes
        .iter()
        .map(|m| match &m.primitive {
            egui::epaint::Primitive::Mesh(mesh) => mesh.indices.len() / 3,
            _ => 0,
        })
        .sum();
    black_box(tris);
    (upd_ms, tess_ms, shapes_len, mesh_count, tris)
}

fn run_grid_only_frame(app: &mut SheetApp, ctx: &egui::Context) -> (f64, f64, usize) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let t0 = Instant::now();
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
    let upd_ms = ms(t0.elapsed());
    let shapes_len = out.shapes.len();
    let t1 = Instant::now();
    let meshes = ctx.tessellate(out.shapes, out.pixels_per_point);
    let tess_ms = ms(t1.elapsed());
    black_box(meshes.len());
    (upd_ms, tess_ms, shapes_len)
}

fn settle_diagnostics(app: &mut SheetApp, ctx: &egui::Context, timeout_s: u64) -> (f64, f64, usize, usize) {
    let t_start = Instant::now();
    // Bypass 1200ms recent_edit debounce so we measure actual diagnostic cost.
    app.tasks.last_edit = None;
    let t_ui0 = Instant::now();
    app.refresh_diagnostics(ctx);
    let ui_spawn_ms = ms(t_ui0.elapsed());
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    while Instant::now() < deadline {
        app.refresh_diagnostics(ctx);
        if !app.caches.diagnostics.is_busy() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    (ui_spawn_ms, ms(t_start.elapsed()), app.caches.error_marks.len(), app.caches.cycles.len())
}

fn build_scaled_xls_fixtures(tmp_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("core")
        .join("tests")
        .join("fixtures");
    let real_xls = fixtures_root.join("real_excel.xls");
    if real_xls.exists() {
        out.push(("fixture_real_excel.xls".into(), real_xls));
    }
    let feat_xls = fixtures_root.join("qa01").join("formats").join("features.xls");
    if feat_xls.exists() {
        out.push(("fixture_features.xls".into(), feat_xls));
    }

    out.push(("generated_scaled_15k.xls".into(), build_15k_xls(tmp_dir).expect("new 15k sample")));
    let source = Path::new(r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx");
    match convert_probe_xlsx(source, tmp_dir) {
        Ok(path) => out.push(("converted_jixiao.xls".into(), path)),
        Err(error) => eprintln!("[JIXIAO-TO-XLS] unavailable, no measurement: {error:#}"),
    }
    out
}

fn convert_probe_xlsx(source: &Path, tmp_dir: &Path) -> anyhow::Result<PathBuf> {
    let (wb, diag) = sheetcore::xlsx::load_diag(source)?;
    anyhow::ensure!(!diag.has_fatal(), "incomplete input");
    let path = tmp_dir.join("app_probe_jixiao.xls");
    sheetcore::xls_write::write(&path, &wb)?;
    Ok(path)
}

fn build_15k_xls(tmp_dir: &Path) -> anyhow::Result<PathBuf> {
    // Generate a realistic 15,000-row x 12-col .xls with strings, numbers, styles, and formulas.
    let scaled_xls = tmp_dir.join("app_probe_scaled_15k.xls");
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Ledger15k".into();
        let mut hdr_st = wb.styles.get(0).clone();
        hdr_st.bold = true;
        hdr_st.fill = Some([33, 115, 70]);
        hdr_st.color = [255, 255, 255];
        let hdr_sid = wb.styles.intern(hdr_st);
        let mut num_st = wb.styles.get(0).clone();
        num_st.format = "#,##0.00".into();
        let num_sid = wb.styles.intern(num_st);
        let headers = [
            "ID", "Dept", "Region", "Owner", "Category", "Qty", "Price", "Discount", "Subtotal",
            "Tax", "Total", "Note",
        ];
        let depts = ["Finance", "Sales", "Ops", "HR", "R&D", "Legal", "Supply", "IT"];
        let regions = ["华东", "华北", "华南", "西南", "西北", "东北"];
        for (c, h) in headers.iter().enumerate() {
            wb.sheets[0].set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            wb.sheets[0].set_style(0, c as u32, hdr_sid);
        }
        for r in 1..=15_000u32 {
            let sh = &mut wb.sheets[0];
            sh.set(r, 0, Cell { value: Value::Text(format!("ORD-{r:06}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(depts[(r as usize) % depts.len()].into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(regions[(r as usize) % regions.len()].into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Text(format!("员工-{:03}", r % 400).into()), formula: None });
            sh.set(r, 4, Cell { value: Value::Text(format!("科目-{:02}", r % 35).into()), formula: None });
            let qty = ((r % 50) + 1) as f64;
            let price = ((r * 37) % 1000) as f64 + 12.5;
            let disc = ((r % 15) as f64) * 0.01;
            let sub = qty * price * (1.0 - disc);
            let tax = sub * 0.13;
            let tot = sub + tax;
            sh.set(r, 5, Cell { value: Value::Number(qty), formula: None });
            sh.set(r, 6, Cell { value: Value::Number(price), formula: None });
            sh.set(r, 7, Cell { value: Value::Number(disc), formula: None });
            sh.set(r, 8, Cell { value: Value::Number(sub), formula: Some(format!("=F{}*G{}*(1-H{})", r + 1, r + 1, r + 1).into()) });
            sh.set(r, 9, Cell { value: Value::Number(tax), formula: Some(format!("=I{}*0.13", r + 1).into()) });
            sh.set(r, 10, Cell { value: Value::Number(tot), formula: Some(format!("=I{}+J{}", r + 1, r + 1).into()) });
            sh.set(r, 11, Cell { value: Value::Text(format!("备注明细行 {r} 校验文本").into()), formula: None });
            for c in 6..=10u32 {
                sh.set_style(r, c, num_sid);
            }
        }
        wb.sheets[0].freeze = Some((1, 2));
        sheetcore::xls_write::write(&scaled_xls, &wb)?;
    }
    Ok(scaled_xls)
}

fn build_drilldown_xls(tmp_dir: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let xls_15k = build_15k_xls(tmp_dir)?;
    let xls_50k = tmp_dir.join("app_probe_scaled_50k.xls");
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Ledger50k".into();
        for r in 0..50_000u32 {
            let sh = &mut wb.sheets[0];
            sh.set(r, 0, Cell { value: Value::Text(format!("ORD-{r:06}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(format!("Dept-{}", r % 12).into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Number((r % 500) as f64), formula: None });
            sh.set(r, 3, Cell { value: Value::Number((r * 13 % 1000) as f64 + 0.5), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(((r % 500) * (r * 13 % 1000)) as f64), formula: None });
            sh.set(r, 5, Cell { value: Value::Text(format!("明细行 {r}").into()), formula: None });
        }
        sheetcore::xls_write::write(&xls_50k, &wb)?;
    }
    Ok((xls_15k, xls_50k))
}

fn profile_workbook(label: &str, path: &Path, tmp_dir: &Path, deep: bool) {
    println!("\n================================================================================");
    println!("WORKBOOK: {label} ({})", path.display());
    let file_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!("  File size: {:.2} MB ({file_bytes} bytes)", file_bytes as f64 / (1024.0 * 1024.0));
    if !path.exists() {
        println!("  [SKIP] file not found");
        return;
    }

    // ------------------------------------------------------------------
    // 1) Raw core load + Workbook stats + Clone/Hash micro-benchmarks
    // ------------------------------------------------------------------
    let t_core = Instant::now();
    let (raw_wb, raw_diag) = match sheetcore::xlsx::load_diag(path) {
        Ok(x) => x,
        Err(e) => {
            println!("  [ERROR] core load_diag failed: {e:#}");
            return;
        }
    };
    let core_load_ms = ms(t_core.elapsed());

    let total_cells: usize = raw_wb.sheets.iter().map(|s| s.len()).sum();
    let total_formulas: usize = raw_wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
    let total_merges: usize = raw_wb.sheets.iter().map(|s| s.merges.len()).sum();
    let total_cf_blocks: usize = raw_wb.sheets.iter().map(|s| s.cf.blocks.len()).sum();
    let total_cf_rules: usize = raw_wb
        .sheets
        .iter()
        .map(|s| s.cf.blocks.iter().map(|b| b.rules.len()).sum::<usize>())
        .sum();
    let total_tables: usize = raw_wb.sheets.iter().map(|s| s.tables.len()).sum();
    let total_charts: usize = raw_wb.sheets.iter().map(|s| s.charts.len()).sum();
    let total_pics: usize = raw_wb.sheets.iter().map(|s| s.pictures.len()).sum();
    let total_sparks: usize = raw_wb.sheets.iter().map(|s| s.sparklines.len()).sum();
    let total_tbs: usize = raw_wb.sheets.iter().map(|s| s.textboxes.len()).sum();
    let total_notes: usize = raw_wb.sheets.iter().map(|s| s.notes.len()).sum();
    let active0 = raw_wb.sheets.iter().position(|s| !s.hidden).unwrap_or(0);

    println!(
        "  [STATS] sheets={} active0={}({:?}) cells={} formulas={} styles={} merges={} cf_blocks={} cf_rules={} tables={} pivots={} ext_pivots={} charts={} pics={} sparks={} tbs={} notes={} names={} links={}",
        raw_wb.sheets.len(),
        active0,
        raw_wb.sheets[active0].name,
        total_cells,
        total_formulas,
        raw_wb.styles.len(),
        total_merges,
        total_cf_blocks,
        total_cf_rules,
        total_tables,
        raw_wb.pivots.len(),
        raw_wb.external_pivots.len(),
        total_charts,
        total_pics,
        total_sparks,
        total_tbs,
        total_notes,
        raw_wb.names.len(),
        raw_wb.links.len(),
    );
    println!(
        "  [OPEN-CACHE-META] declared_current={} dirty_formulas={} diag_problems={} fatal={} load_incomplete={} calc_manual={}",
        raw_diag.open_formula_cache.declared_current,
        raw_diag.open_formula_cache.dirty_formulas.len(),
        raw_diag.problems.len(),
        raw_diag.has_fatal(),
        raw_wb.load_incomplete,
        raw_wb.calc_manual,
    );

    let t_wb_clone = Instant::now();
    let wb_cloned = raw_wb.clone();
    let wb_clone_ms = ms(t_wb_clone.elapsed());
    black_box(&wb_cloned);

    let t_sh_clone = Instant::now();
    let sh_cloned = raw_wb.sheets[active0].clone();
    let sh_clone_ms = ms(t_sh_clone.elapsed());
    black_box(&sh_cloned);

    let t_sh_snap = Instant::now();
    let sh_snap = raw_wb.sheets[active0].search_snapshot();
    let sh_snap_ms = ms(t_sh_snap.elapsed());
    black_box(&sh_snap);

    let t_fp = Instant::now();
    let fp = document_tasks::OpenBaselineFingerprint::capture(&raw_wb);
    let fp_ms = ms(t_fp.elapsed());
    black_box(&fp);

    let t_state_hash = Instant::now();
    let shash = sheetcore::audit::workbook_state_hash(&raw_wb);
    let state_hash_ms = ms(t_state_hash.elapsed());
    black_box(&shash);

    let t_verify = Instant::now();
    let ver = crate::audit_store::verify_workbook_full(Some(path), &raw_wb, None);
    let verify_ms = ms(t_verify.elapsed());
    black_box(&ver);

    let t_drop = Instant::now();
    drop(wb_cloned);
    let wb_drop_ms = ms(t_drop.elapsed());

    println!(
        "  [MICRO] core_load={core_load_ms:.2}ms | wb.clone={wb_clone_ms:.2}ms wb.drop={wb_drop_ms:.2}ms | sheet0.clone={sh_clone_ms:.2}ms sheet0.search_snap={sh_snap_ms:.2}ms | open_fp={fp_ms:.2}ms | audit_state_hash={state_hash_ms:.2}ms | verify_full={verify_ms:.2}ms"
    );
    drop(sh_cloned);
    drop(sh_snap);
    drop(raw_wb);

    // ------------------------------------------------------------------
    // 2) Real App-layer Open -> Hydration -> First Frame -> Idle Frame
    // ------------------------------------------------------------------
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.autosave = false; // prevent stray autosave during read-only probes

    let t_open_start = Instant::now();
    app.open_path(path.to_path_buf());
    let open_dispatch_ms = ms(t_open_start.elapsed());

    let mut loaded_wall_ms = 0.0;
    let mut loaded_ui_ms = 0.0;
    let mut aux_wall_ms = 0.0;
    let mut aux_ui_ms = 0.0;
    let mut final_wall_ms = 0.0;
    let mut final_ui_ms = 0.0;
    let mut saw_loaded = false;
    let mut saw_aux = false;
    let mut final_kind = "none";

    let open_deadline = Instant::now() + Duration::from_secs(120);
    while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some()) && Instant::now() < open_deadline {
        let had_label = app.tasks.open_label.is_some();
        let had_aux = app.tasks.open_aux_rx.is_some();
        let had_rx = app.tasks.open_rx.is_some();
        let prev_epoch = app.workspace.wb_epoch;
        let t_p = Instant::now();
        app.poll_open();
        let p_ms = ms(t_p.elapsed());
        if had_label && app.tasks.open_label.is_none() && !saw_loaded {
            saw_loaded = true;
            loaded_wall_ms = ms(t_open_start.elapsed());
            loaded_ui_ms = p_ms;
        }
        if had_aux && app.tasks.open_aux_rx.is_none() && !saw_aux {
            saw_aux = true;
            aux_wall_ms = ms(t_open_start.elapsed());
            aux_ui_ms = p_ms;
        }
        if had_rx && app.tasks.open_rx.is_none() {
            final_wall_ms = ms(t_open_start.elapsed());
            final_ui_ms = p_ms;
            final_kind = if app.workspace.wb_epoch > prev_epoch { "Recalced" } else { "DepsReady" };
        }
        if app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    println!(
        "  [APP-OPEN] dispatch={open_dispatch_ms:.2}ms | Loaded@{loaded_wall_ms:.2}ms (ui_poll={loaded_ui_ms:.2}ms) | Aux@{aux_wall_ms:.2}ms (ui_poll={aux_ui_ms:.2}ms) | {final_kind}@{final_wall_ms:.2}ms (ui_poll={final_ui_ms:.2}ms) | status={:?}",
        app.status
    );

    // Measure first cold full frame (with fonts/ribbon/grid/CF/merges/diagnostics spawn)
    let (f0_upd, f0_tess, f0_shapes, f0_meshes, f0_tris) = run_full_frame(&mut app, &ctx);
    let (diag_ui_ms, diag_total_ms, diag_marks, diag_cycles) = settle_diagnostics(&mut app, &ctx, 30);
    // Warmup 2 frames after diagnostics settle, then measure 10 idle frames
    let _ = run_full_frame(&mut app, &ctx);
    let _ = run_full_frame(&mut app, &ctx);
    let mut idle_upd = Vec::new();
    let mut idle_tess = Vec::new();
    for _ in 0..10 {
        let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
        idle_upd.push(u);
        idle_tess.push(t);
    }
    let (_, idle_p50, _, idle_max, _) = stats(&idle_upd);
    let (_, itess_p50, _, _, _) = stats(&idle_tess);
    // Pure grid-only idle frame to compare Grid vs Chrome/Ribbon/Status overhead
    let mut grid_idle = Vec::new();
    for _ in 0..5 {
        let (u, _, _) = run_grid_only_frame(&mut app, &ctx);
        grid_idle.push(u);
    }
    let (_, grid_idle_p50, _, _, _) = stats(&grid_idle);

    println!(
        "  [FIRST-FRAME] update={f0_upd:.2}ms tess={f0_tess:.2}ms shapes={f0_shapes} meshes={f0_meshes} tris={f0_tris} | diag_ui={diag_ui_ms:.2}ms diag_settle={diag_total_ms:.2}ms (marks={diag_marks}, cycles={diag_cycles})"
    );
    println!(
        "  [IDLE-1440x900] full_update p50={idle_p50:.2}ms max={idle_max:.2}ms tess_p50={itess_p50:.2}ms | grid_only p50={grid_idle_p50:.2}ms (chrome/overhead={:.2}ms)",
        (idle_p50 - grid_idle_p50).max(0.0)
    );

    // ------------------------------------------------------------------
    // 3) Per-sheet inventory & Sheet Switching + Cold/Idle frame cost
    // ------------------------------------------------------------------
    println!("  [SHEETS]");
    let n_sheets = app.wb.sheets.len();
    let mut densest_sheet = app.sheet_idx;
    let mut densest_score = 0usize;
    let mut cf_heavy_sheet = None::<usize>;
    let mut max_cf = 0usize;
    let mut pivot_sheet = None::<usize>;
    let mut chart_sheet = None::<usize>;

    for si in 0..n_sheets {
        if app.wb.sheets[si].hidden {
            continue;
        }
        let sh_name = app.wb.sheets[si].name.clone();
        let sh_len = app.wb.sheets[si].len();
        let sh_merges = app.wb.sheets[si].merges.len();
        let sh_cf = app.wb.sheets[si].cf.blocks.len();
        let sh_charts = app.wb.sheets[si].charts.len();
        let sh_pics = app.wb.sheets[si].pictures.len();
        let sh_pivots = app.wb.pivots.iter().filter(|p| p.target_sheet == si).count();
        let sh_bounds = app.wb.sheets[si].used_bounds();
        let sh_freeze = app.wb.sheets[si].freeze;
        let sh_has_filter = app.wb.sheets[si].filter.is_some();

        let score = sh_len + sh_merges * 5 + sh_cf * 50 + sh_charts * 500 + sh_pivots * 500;
        if score > densest_score {
            densest_score = score;
            densest_sheet = si;
        }
        if sh_cf > max_cf {
            max_cf = sh_cf;
            cf_heavy_sheet = Some(si);
        }
        if sh_pivots > 0 && pivot_sheet.is_none() {
            pivot_sheet = Some(si);
        }
        if sh_charts > 0 && chart_sheet.is_none() {
            chart_sheet = Some(si);
        }

        let t_sw = Instant::now();
        app.switch_sheet_view(si);
        let sw_ms = ms(t_sw.elapsed());
        let (u1, t1, s1, m1, tr1) = run_full_frame(&mut app, &ctx);
        let (u2, t2, _, _, _) = run_full_frame(&mut app, &ctx);
        println!(
            "    sheet[{si:2}] {:<24} cells={:<7} merges={:<5} cf={:<3} charts={:<2} pics={:<2} piv={:<2} freeze={:?} flt={} bounds={:?} | switch={sw_ms:.2}ms f1={u1:.2}ms(tess={t1:.2}ms,sh={s1},m={m1},tri={tr1}) f2={u2:.2}ms(tess={t2:.2}ms)",
            sh_name, sh_len, sh_merges, sh_cf, sh_charts, sh_pics, sh_pivots, sh_freeze, sh_has_filter, sh_bounds
        );
    }
    // Switch back to initial sheet to test cache preservation across sheet switches
    let t_sw_back = Instant::now();
    app.switch_sheet_view(active0);
    let sw_back_ms = ms(t_sw_back.elapsed());
    let (u_back, t_back, _, _, _) = run_full_frame(&mut app, &ctx);
    println!("    [SWITCH-BACK sheet[{active0}]] switch={sw_back_ms:.2}ms f1={u_back:.2}ms tess={t_back:.2}ms");

    // ------------------------------------------------------------------
    // 4) Viewport Scroll, Zoom, Page View Stress on Representative Sheets
    // ------------------------------------------------------------------
    let mut stress_sheets = vec![densest_sheet];
    if let Some(s) = cf_heavy_sheet && !stress_sheets.contains(&s) {
        stress_sheets.push(s);
    }
    if let Some(s) = pivot_sheet && !stress_sheets.contains(&s) {
        stress_sheets.push(s);
    }
    if let Some(s) = chart_sheet && !stress_sheets.contains(&s) {
        stress_sheets.push(s);
    }
    if !deep && stress_sheets.len() > 2 {
        stress_sheets.truncate(2);
    }

    for &si in &stress_sheets {
        app.switch_sheet_view(si);
        app.doc.view.scroll = Vec2::ZERO;
        app.doc.view.zoom = 1.0;
        app.doc.view.view_mode = 0;
        let sh_name = app.wb.sheets[si].name.clone();
        let bounds = app.wb.sheets[si].used_bounds().unwrap_or((0, 0, 100, 10));
        let (cols_ax, rows_ax) = app.view_axes();
        let max_used_y = (rows_ax.pos(bounds.2) - 400.0).max(0.0);
        let max_used_x = (cols_ax.pos(bounds.3) - 600.0).max(0.0);

        // Warm top frame
        let _ = run_full_frame(&mut app, &ctx);

        // Scroll positions: top, 25%, 50%, 75%, bottom, right
        let mut pos_reports = Vec::new();
        for (pname, sx, sy) in [
            ("top", 0.0, 0.0),
            ("25%", 0.0, max_used_y * 0.25),
            ("50%", 0.0, max_used_y * 0.50),
            ("75%", 0.0, max_used_y * 0.75),
            ("bot", 0.0, max_used_y),
            ("right", max_used_x * 0.5, max_used_y * 0.25),
        ] {
            app.doc.view.scroll = Vec2::new(sx, sy);
            let (u, t, shc, mc, _) = run_full_frame(&mut app, &ctx);
            pos_reports.push(format!("{pname}={u:.2}ms(t={t:.2},s={shc},m={mc})"));
        }
        println!("  [SCROLL-POS sheet[{si}] {sh_name}] {}", pos_reports.join(" | "));

        // Rapid vertical scroll: 40 steps x +60px (full update vs grid-only)
        app.doc.view.scroll = Vec2::ZERO;
        let _ = run_full_frame(&mut app, &ctx);
        let mut vscroll_u = Vec::new();
        let mut vscroll_t = Vec::new();
        for _ in 0..40 {
            app.doc.view.scroll.y += 60.0;
            let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
            vscroll_u.push(u);
            vscroll_t.push(t);
        }
        let (vm, vp50, vp95, vmax, vgt16) = stats(&vscroll_u);
        let (_, vtp50, _, vtmax, _) = stats(&vscroll_t);

        // Grid-only rapid scroll (40 steps from mid)
        app.doc.view.scroll = Vec2::new(0.0, (max_used_y * 0.3).min(5000.0));
        let _ = run_grid_only_frame(&mut app, &ctx);
        let mut gscroll_u = Vec::new();
        for _ in 0..40 {
            app.doc.view.scroll.y += 60.0;
            let (u, _, _) = run_grid_only_frame(&mut app, &ctx);
            gscroll_u.push(u);
        }
        let (_, gp50, gp95, gmax, ggt16) = stats(&gscroll_u);

        // Rapid horizontal scroll: 20 steps x +80px
        app.doc.view.scroll = Vec2::ZERO;
        let _ = run_full_frame(&mut app, &ctx);
        let mut hscroll_u = Vec::new();
        for _ in 0..20 {
            app.doc.view.scroll.x += 80.0;
            let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
            hscroll_u.push(u);
        }
        let (_, hp50, hp95, hmax, hgt16) = stats(&hscroll_u);

        // Zoom sweep
        app.doc.view.scroll = Vec2::ZERO;
        let mut zoom_steps = Vec::new();
        for z in [0.8f32, 0.6, 1.25, 1.5, 1.0] {
            let tz = Instant::now();
            app.set_zoom(z);
            let setz_ms = ms(tz.elapsed());
            let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
            zoom_steps.push(format!("{:.0}%={:.2}ms(set={:.2},t={:.2})", z * 100.0, u, setz_ms, t));
        }

        // Page Layout (view_mode=1) & Page Break Preview (view_mode=2)
        app.doc.view.scroll = Vec2::ZERO;
        app.doc.view.view_mode = 1;
        let (pl_f1, pl_t1, _, _, _) = run_full_frame(&mut app, &ctx);
        let mut pl_scroll = Vec::new();
        for _ in 0..10 {
            app.doc.view.scroll.y += 120.0;
            let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
            pl_scroll.push(u);
        }
        let (_, pl_p50, _, pl_max, _) = stats(&pl_scroll);

        app.doc.view.scroll = Vec2::ZERO;
        app.doc.view.view_mode = 2;
        let (pb_f1, pb_t1, _, _, _) = run_full_frame(&mut app, &ctx);
        let mut pb_scroll = Vec::new();
        for _ in 0..10 {
            app.doc.view.scroll.y += 120.0;
            let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
            pb_scroll.push(u);
        }
        let (_, pb_p50, _, pb_max, _) = stats(&pb_scroll);
        app.doc.view.view_mode = 0;
        app.doc.view.scroll = Vec2::ZERO;

        println!(
            "  [SCROLL-40V sheet[{si}]] full: mean={vm:.2} p50={vp50:.2} p95={vp95:.2} max={vmax:.2} >16ms={vgt16}/40 (tess p50={vtp50:.2} max={vtmax:.2}) | grid_only: p50={gp50:.2} p95={gp95:.2} max={gmax:.2} >16ms={ggt16}/40"
        );
        println!(
            "  [SCROLL-20H sheet[{si}]] p50={hp50:.2} p95={hp95:.2} max={hmax:.2} >16ms={hgt16}/20"
        );
        println!("  [ZOOM sheet[{si}]] {}", zoom_steps.join(" | "));
        println!(
            "  [PAGE-VIEW sheet[{si}]] layout: f1={pl_f1:.2}ms(t={pl_t1:.2}) scroll_p50={pl_p50:.2}ms max={pl_max:.2}ms | break_preview: f1={pb_f1:.2}ms(t={pb_t1:.2}) scroll_p50={pb_p50:.2}ms max={pb_max:.2}ms"
        );
    }

    // ------------------------------------------------------------------
    // 5) Interactive Operations on Densest Sheet
    // ------------------------------------------------------------------
    app.switch_sheet_view(densest_sheet);
    app.doc.view.scroll = Vec2::ZERO;
    app.doc.view.zoom = 1.0;
    app.doc.view.view_mode = 0;
    let _ = run_full_frame(&mut app, &ctx);
    let bounds = app.wb.sheets[densest_sheet].used_bounds().unwrap_or((0, 0, 50, 10));
    let (ur1, uc1, ur2, uc2) = bounds;

    // 5a. AutoFit columns & rows
    let t_afc0 = Instant::now();
    app.autofit_col(&ctx, uc1);
    let af_col0_ms = ms(t_afc0.elapsed());

    let c_end = uc2.min(uc1 + 25);
    app.sel = (ur1, uc1);
    app.sel_end = (ur1, c_end);
    let t_afcs = Instant::now();
    app.autofit_sel_cols(&ctx);
    let af_cols_ms = ms(t_afcs.elapsed());

    let t_afr0 = Instant::now();
    app.autofit_row(&ctx, ur1);
    let af_row0_ms = ms(t_afr0.elapsed());

    let r_end_200 = ur2.min(ur1 + 199);
    app.sel = (ur1, uc1);
    app.sel_end = (r_end_200, uc1);
    let t_afrs200 = Instant::now();
    app.autofit_sel_rows(&ctx);
    let af_rows200_ms = ms(t_afrs200.elapsed());

    let r_end_2000 = ur2.min(ur1 + 1999);
    app.sel = (ur1, uc1);
    app.sel_end = (r_end_2000, uc1);
    let t_afrs2000 = Instant::now();
    app.autofit_sel_rows(&ctx);
    let af_rows2000_ms = ms(t_afrs2000.elapsed());

    println!(
        "  [AUTOFIT sheet[{densest_sheet}]] col0={af_col0_ms:.2}ms | cols({}..={})={af_cols_ms:.2}ms | row0={af_row0_ms:.2}ms | rows({}..={})={af_rows200_ms:.2}ms | rows({}..={})={af_rows2000_ms:.2}ms",
        uc1, c_end, ur1, r_end_200, ur1, r_end_2000
    );

    // 5b. Filter dropdown distinct choices + search + apply
    app.sel = (ur1, uc1);
    app.sel_end = (ur1, uc1);
    let t_fstart = Instant::now();
    if app.wb.sheet(densest_sheet).filter.is_none() {
        app.start_filter();
    }
    let fstart_ms = ms(t_fstart.elapsed());
    if let Some(fr) = app.wb.sheet(densest_sheet).filter.as_ref().map(|f| f.range) {
        let fcol = fr.1;
        let t_fopen = Instant::now();
        let mut popup_opt = FilterPopup::open_with_styles(
            app.wb.sheet(densest_sheet),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            fcol,
            egui::pos2(200.0, 200.0),
            Some(ctx.clone()),
        );
        let fopen_ui_ms = ms(t_fopen.elapsed());
        let mut fbg_ms = 0.0;
        if let Some(popup) = popup_opt.as_mut() {
            if let Some(rx) = popup.loading.take() {
                let t_bg = Instant::now();
                if let Ok(list) = rx.recv_timeout(Duration::from_secs(30)) {
                    popup.list = list;
                }
                fbg_ms = ms(t_bg.elapsed());
            }
            let n_choices = popup.list.items.len();
            let t_s = Instant::now();
            // Exercise Choices search via draw or public fields? search() is private to filter_choices,
            // so exercise popup via FilterPopup::draw or measure recalc_filter_hidden.
            let sample_allow: std::collections::HashSet<String> = popup
                .list
                .items
                .iter()
                .take(5)
                .map(|(v, _)| v.clone())
                .collect();
            let fsearch_ms = ms(t_s.elapsed());
            if !sample_allow.is_empty() {
                if let Some(f) = app.wb.sheet_mut(densest_sheet).filter.as_mut() {
                    f.allows.insert(fcol, sample_allow);
                }
                let t_apply = Instant::now();
                app.recalc_filter_hidden();
                let apply_ms = ms(t_apply.elapsed());
                let hidden_n = app.wb.sheet(densest_sheet).hidden_rows.len();
                let (post_flt_u, _, _, _, _) = run_full_frame(&mut app, &ctx);
                // Clear filter back
                if let Some(f) = app.wb.sheet_mut(densest_sheet).filter.as_mut() {
                    f.allows.remove(&fcol);
                }
                let t_clear_flt = Instant::now();
                app.recalc_filter_hidden();
                let clear_flt_ms = ms(t_clear_flt.elapsed());
                println!(
                    "  [FILTER sheet[{densest_sheet}]] range={fr:?} start={fstart_ms:.2}ms | open_ui={fopen_ui_ms:.2}ms (cascading={}) bg_choices={fbg_ms:.2}ms items={n_choices} | apply_hidden={apply_ms:.2}ms(hidden={hidden_n}) post_frame={post_flt_u:.2}ms clear={clear_flt_ms:.2}ms (prep={fsearch_ms:.2}ms)",
                    popup.use_cascading
                );
            } else {
                println!(
                    "  [FILTER sheet[{densest_sheet}]] range={fr:?} start={fstart_ms:.2}ms | open_ui={fopen_ui_ms:.2}ms bg_choices={fbg_ms:.2}ms items=0"
                );
            }
        }
        drop(popup_opt);
    } else {
        println!("  [FILTER sheet[{densest_sheet}]] no filter range available (start={fstart_ms:.2}ms)");
    }

    // 5c. Find / Replace Navigation (current sheet AND whole workbook)
    let sample_needle = (ur1..=ur2.min(ur1 + 50))
        .flat_map(|r| (uc1..=uc2.min(uc1 + 10)).map(move |c| (r, c)))
        .find_map(|(r, c)| {
            app.wb.sheet(densest_sheet).get(r, c).and_then(|cell| {
                let s = cell.value.display();
                (s.chars().count() >= 2).then(|| s.chars().take(2).collect::<String>())
            })
        })
        .unwrap_or_else(|| "1".into());
    for (scope_label, scope_val) in [("sheet", 0u8), ("workbook", 1u8)] {
        app.find = FindState {
            find: sample_needle.clone(),
            scope: scope_val,
            ..Default::default()
        };
        app.find_jobs.find_navigation = None;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let t_f1 = Instant::now();
        app.find_next(false);
        let f1_ui_ms = ms(t_f1.elapsed());
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.current_find_count().is_none() && Instant::now() < deadline {
            app.poll_navigation(&ctx);
            std::thread::sleep(Duration::from_millis(1));
        }
        let f1_total_ms = ms(t_f1.elapsed());
        let hits = app.find.hits;
        let t_next5 = Instant::now();
        for _ in 0..5 {
            app.find_next(false);
        }
        let next5_avg = ms(t_next5.elapsed()) / 5.0;
        let t_fall = Instant::now();
        app.find_summary(true);
        let fall_ms = ms(t_fall.elapsed());
        println!(
            "  [FIND {scope_label}] needle={sample_needle:?} hits={hits} | first_ui={f1_ui_ms:.2}ms total_index={f1_total_ms:.2}ms | cached_next_avg={next5_avg:.3}ms | find_all={fall_ms:.2}ms"
        );
    }
    app.find_jobs.find_navigation = None;
    app.find.find_all_open = false;

    // 5d. Selection Stats (whole column & Ctrl+A region)
    app.sel = (0, uc1);
    app.sel_end = (1_048_575, uc1);
    let (sel_col_f1, _, _, _, _) = run_full_frame(&mut app, &ctx);
    let t_stat_wait = Instant::now();
    let stat_deadline = Instant::now() + Duration::from_secs(15);
    while app.caches.stats_job.is_some() && Instant::now() < stat_deadline {
        let _ = run_full_frame(&mut app, &ctx);
        std::thread::sleep(Duration::from_millis(1));
    }
    let stat_col_ms = ms(t_stat_wait.elapsed());
    println!("  [SEL-STATS whole-col] frame={sel_col_f1:.2}ms bg_settle={stat_col_ms:.2}ms");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let _ = run_full_frame(&mut app, &ctx);

    // 5e. Single-cell edit commit + immediate UI frame refresh (10 consecutive edits)
    let edit_r = ur2.saturating_add(2).min(1_000_000);
    let edit_c = uc1;
    let mut commit_ms_list = Vec::new();
    let mut edit_frame_ms_list = Vec::new();
    for i in 0..10u32 {
        app.sel = (edit_r, edit_c);
        app.sel_end = (edit_r, edit_c);
        let t_c = Instant::now();
        app.begin_edit(Some(format!("{}", 1000 + i)));
        let _ = app.commit_edit(Some((1, 0)));
        commit_ms_list.push(ms(t_c.elapsed()));
        let (fu, _, _, _, _) = run_full_frame(&mut app, &ctx);
        edit_frame_ms_list.push(fu);
    }
    let (_, cp50, _, cmax, _) = stats(&commit_ms_list);
    let (_, efp50, _, efmax, efgt16) = stats(&edit_frame_ms_list);

    // Also edit an existing in-bounds cell (r = ur1+1, c = uc1) if unlocked & non-pivot
    let in_r = (ur1 + 1).min(ur2);
    app.sel = (in_r, uc1);
    app.sel_end = (in_r, uc1);
    let t_ic = Instant::now();
    app.begin_edit(Some("99999".into()));
    let wrote_in = app.commit_edit(None);
    let in_commit_ms = ms(t_ic.elapsed());
    let (in_frame_ms, _, _, _, _) = run_full_frame(&mut app, &ctx);
    println!(
        "  [SINGLE-EDIT x10] commit p50={cp50:.2}ms max={cmax:.2}ms | post_frame p50={efp50:.2}ms max={efmax:.2}ms >16ms={efgt16}/10 | in_bounds(wrote={wrote_in}): commit={in_commit_ms:.2}ms post_frame={in_frame_ms:.2}ms"
    );

    // 5f. Copy / Paste / Clear
    for (tag, rr, cc) in [("100x10", 99u32, 9u32), ("1000x10", 999u32, 9u32)] {
        let r2_blk = ur1.saturating_add(rr).min(ur2.max(ur1 + rr));
        let c2_blk = uc1.saturating_add(cc);
        app.sel = (ur1, uc1);
        app.sel_end = (r2_blk, c2_blk);
        let t_cp = Instant::now();
        app.clip_copy(false, &ctx);
        let cp_ms = ms(t_cp.elapsed());

        let dst_r = ur2.saturating_add(10).min(900_000);
        app.sel = (dst_r, uc1);
        app.sel_end = (dst_r, uc1);
        let t_pa = Instant::now();
        app.clip_paste(false, None);
        let pa_ms = ms(t_pa.elapsed());
        let (pa_fr, _, _, _, _) = run_full_frame(&mut app, &ctx);

        app.sel = (dst_r, uc1);
        app.sel_end = (dst_r + (r2_blk - ur1), uc1 + (c2_blk - uc1));
        let t_cl = Instant::now();
        app.clear_selection();
        let cl_ms = ms(t_cl.elapsed());
        let (cl_fr, _, _, _, _) = run_full_frame(&mut app, &ctx);

        println!(
            "  [CLIPBOARD {tag}] copy={cp_ms:.2}ms | paste={pa_ms:.2}ms(post_frame={pa_fr:.2}ms) | clear={cl_ms:.2}ms(post_frame={cl_fr:.2}ms)"
        );
    }
    // Full-column copy
    app.sel = (0, uc1);
    app.sel_end = (1_048_575, uc1);
    let t_fcp = Instant::now();
    app.clip_copy(false, &ctx);
    let fcp_ms = ms(t_fcp.elapsed());
    println!("  [CLIPBOARD full-col] copy={fcp_ms:.2}ms");

    // 5g. Save Trigger Overhead vs Core Save (written ONLY to D:\cellan-perf-work\temp\app_probe\)
    let is_xls = path
        .extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("xls"));
    let ext = if is_xls { "xls" } else { "xlsx" };
    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let app_save_path = tmp_dir.join(format!("save_app_{safe_label}.{ext}"));
    let core_save_path = tmp_dir.join(format!("save_core_{safe_label}.{ext}"));

    // Mark dirty and measure UI-thread audit prep + start_save + background completion
    app.wb.dirty = true;
    let t_audit_prep = Instant::now();
    let my_name = app.app.my_name.clone();
    let mut kp_cache = app.app.audit_keypair.clone();
    SheetApp::prepare_audit_save_ctx_for(
        &app.wb,
        &app.doc.audit.audit_state,
        &mut app.tasks,
        app.net.as_ref(),
        &my_name,
        &mut kp_cache,
        app.doc.audit.rev.len(),
    );
    app.app.audit_keypair = kp_cache;
    let audit_prep_ui_ms = ms(t_audit_prep.elapsed());

    let t_start_save = Instant::now();
    app.tasks.start_save(&mut app.wb, app_save_path.clone());
    let start_save_ui_ms = ms(t_start_save.elapsed());

    let mut save_poll_ui_ms = 0.0;
    let save_deadline = Instant::now() + Duration::from_secs(120);
    while app.tasks.saving.is_some() && Instant::now() < save_deadline {
        let tp = Instant::now();
        app.poll_save();
        let d = ms(tp.elapsed());
        if app.tasks.saving.is_none() {
            save_poll_ui_ms = d;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let app_save_total_ms = ms(t_start_save.elapsed());
    assert!(app.tasks.saving.is_none() && app_save_path.is_file(), "no save for {label}: {}", app.status);
    let reported_save_ms = app.tasks.last_save_ms.expect("save receipt");

    // Direct core save comparison
    let t_core_save = Instant::now();
    let core_res = if is_xls {
        sheetcore::xls_write::write(&core_save_path, &app.wb)
    } else {
        sheetcore::xlsx::save_atomic(&core_save_path, &app.wb)
    };
    let core_save_ms = ms(t_core_save.elapsed());
    match &core_res {
        Ok(()) => println!(
            "  [SAVE] ui_audit_prep={audit_prep_ui_ms:.2}ms + ui_start_save(wb.clone)={start_save_ui_ms:.2}ms (total_ui_stall={:.2}ms) | bg_total={app_save_total_ms:.2}ms (core_reported={reported_save_ms}ms, ui_poll={save_poll_ui_ms:.2}ms) | direct_core_save={core_save_ms:.2}ms (ok=true)",
            audit_prep_ui_ms + start_save_ui_ms,
        ),
        Err(err) => println!(
            "  [SAVE] ui_audit_prep={audit_prep_ui_ms:.2}ms + ui_start_save(wb.clone)={start_save_ui_ms:.2}ms (total_ui_stall={:.2}ms) | bg_total={app_save_total_ms:.2}ms (core_reported={reported_save_ms}ms, ui_poll={save_poll_ui_ms:.2}ms) | direct_core_save={core_save_ms:.2}ms (ok=false, err={err})",
            audit_prep_ui_ms + start_save_ui_ms,
        ),
    }
}

#[test]
#[ignore = "Phase 1 app-layer performance profiling probe"]
fn perf_app_probe() {
    let env = crate::test_env::TestEnv::new("perf-app-probe");
    crate::clear_test_clipboard();
    let tmp_dir = env.root().to_owned();

    // Cold SheetApp::new_with_context measurement
    let t_init = Instant::now();
    let ctx0 = egui::Context::default();
    let app0 = SheetApp::new_with_context(&ctx0, None);
    let cold_init_ms = ms(t_init.elapsed());
    drop(app0);
    println!("COLD_APP_INIT_MS: {cold_init_ms:.2}");

    let xlsx_targets: [(&str, &str, bool); 5] = [
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx", true),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx", true),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx", true),
        ("绩效大表-5月(1).xlsx", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx", true),
        (
            "Excel_reference.xlsx",
            r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx",
            true,
        ),
    ];

    for (label, p, deep) in xlsx_targets {
        profile_workbook(label, Path::new(p), &tmp_dir, deep);
    }

    let xls_targets = build_scaled_xls_fixtures(&tmp_dir);
    for (label, p) in xls_targets {
        profile_workbook(&label, &p, &tmp_dir, false);
    }
}

fn open_and_settle(path: &Path) -> (egui::Context, Box<SheetApp>) {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.open_path(path.to_path_buf());
    let deadline = Instant::now() + Duration::from_secs(120);
    while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
        && Instant::now() < deadline
    {
        app.poll_open();
        if app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    (ctx, app)
}

#[test]
#[ignore = "Phase 1 targeted drilldown of app-layer bottlenecks"]
fn perf_app_probe_drilldown() {
    let env = crate::test_env::TestEnv::new("perf-app-drilldown");
    crate::clear_test_clipboard();
    let tmp_dir = env.root().to_owned();

    // =========================================================================
    // DRILLDOWN 1: FIRST-FRAME (43-68ms), install_fonts rebuild, & ZOOM breakdown
    // =========================================================================
    println!("\n=== DRILLDOWN 1: FIRST-FRAME, FONT REBUILD & ZOOM ===");
    {
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        // 1a. Bare egui::Context (default fonts only) first empty frame
        let ctx_bare = egui::Context::default();
        let t0 = Instant::now();
        let _ = ctx_bare.run(raw(), |_| {});
        let bare_f0 = ms(t0.elapsed());
        let t1 = Instant::now();
        let _ = ctx_bare.run(raw(), |_| {});
        let bare_f1 = ms(t1.elapsed());

        // 1b. install_fonts(&ctx) + first empty ctx.run() (pure epaint::Fonts parse/atlas init)
        let ctx_fonts = egui::Context::default();
        let t_inst = Instant::now();
        install_fonts(&ctx_fonts);
        let inst_ms = ms(t_inst.elapsed());
        let t_f0 = Instant::now();
        let _ = ctx_fonts.run(raw(), |_| {});
        let fonts_empty_f0 = ms(t_f0.elapsed());
        let t_f1 = Instant::now();
        let _ = ctx_fonts.run(raw(), |_| {});
        let fonts_empty_f1 = ms(t_f1.elapsed());

        // 1c. Mid-session install_fonts(&ctx) (simulating system_fonts::take_ready() on UI thread!)
        let t_reinst = Instant::now();
        install_fonts(&ctx_fonts);
        let reinst_ms = ms(t_reinst.elapsed());
        let t_rf0 = Instant::now();
        let _ = ctx_fonts.run(raw(), |_| {});
        let fonts_reinit_f0 = ms(t_rf0.elapsed());

        println!(
            "  [FONT-INIT] bare_egui_f0={bare_f0:.2}ms bare_f1={bare_f1:.2}ms | install_fonts={inst_ms:.2}ms -> empty_f0(epaint_fonts_build)={fonts_empty_f0:.2}ms empty_f1={fonts_empty_f1:.2}ms | mid_session_reinstall={reinst_ms:.2}ms -> next_empty_frame={fonts_reinit_f0:.2}ms"
        );

        // 1d. Full SheetApp first frame AFTER fonts already initialized vs brand-new ctx
        let ctx_pre = egui::Context::default();
        let mut app_pre = SheetApp::new_with_context(&ctx_pre, None);
        app_pre.workspace.show_start = false;
        let _ = ctx_pre.run(raw(), |_| {}); // warm epaint::Fonts BEFORE SheetApp::update
        let (pre_u0, pre_t0, _, _, _) = run_full_frame(&mut app_pre, &ctx_pre);
        let (pre_u1, pre_t1, _, _, _) = run_full_frame(&mut app_pre, &ctx_pre);
        // Simulate mid-session font arrival while SheetApp is active
        let t_mid = Instant::now();
        install_fonts(&ctx_pre);
        let (mid_u, mid_t, _, _, _) = run_full_frame(&mut app_pre, &ctx_pre);
        let mid_total = ms(t_mid.elapsed());
        println!(
            "  [APP-FIRST-FRAME] after_prewarmed_fonts: update0={pre_u0:.2}ms(tess={pre_t0:.2}) update1={pre_u1:.2}ms(tess={pre_t1:.2}) | mid_session_install_fonts+frame={mid_total:.2}ms(upd={mid_u:.2},tess={mid_t:.2})"
        );
    }

    // 1e. Zoom repeat check (cold new font-size vs cached font-size in epaint) on 03_data_pivots sh16
    {
        let (ctx, mut app) = open_and_settle(Path::new(r"D:\CELLAN-acceptance\03_data_pivots.xlsx"));
        app.switch_sheet_view(16);
        let _ = run_full_frame(&mut app, &ctx);
        let mut sweep1 = Vec::new();
        for z in [0.8f32, 0.6, 1.25, 1.5, 1.0] {
            app.set_zoom(z);
            let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
            sweep1.push(format!("{:.0}%={u:.2}ms(t={t:.2})", z * 100.0));
        }
        let mut sweep2 = Vec::new();
        for z in [0.8f32, 0.6, 1.25, 1.5, 1.0] {
            app.set_zoom(z);
            let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
            sweep2.push(format!("{:.0}%={u:.2}ms(t={t:.2})", z * 100.0));
        }
        println!("  [ZOOM-REPEAT 03_data_pivots sh16] pass1(cold_glyphs): {}", sweep1.join(" | "));
        println!("  [ZOOM-REPEAT 03_data_pivots sh16] pass2(warm_glyphs): {}", sweep2.join(" | "));
    }

    // =========================================================================
    // DRILLDOWN 2: .xls UI-thread dispatch stall (`needs_password`) & jixiao .xls err
    // =========================================================================
    println!("\n=== DRILLDOWN 2: .XLS OPEN DISPATCH (UI-THREAD needs_password) ===");
    {
        let (xls_15k, xls_50k) = build_drilldown_xls(&tmp_dir).expect("new drilldown samples");
        for (tag, p) in [
            ("15k.xls", xls_15k.as_path()),
            ("50k.xls", xls_50k.as_path()),
            ("03_data_pivots.xlsx", Path::new(r"D:\CELLAN-acceptance\03_data_pivots.xlsx")),
        ] {
            if !p.exists() { continue; }
            let sz = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            let t_np = Instant::now();
            let np = sheetcore::crypto::needs_password(p);
            let np_ms = ms(t_np.elapsed());
            let t_hm = Instant::now();
            let hm = sheetcore::crypto::has_magic(p, &[0xD0, 0xCF, 0x11, 0xE0]);
            let hm_ms = ms(t_hm.elapsed());
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let t_op = Instant::now();
            app.open_path(p.to_path_buf());
            let op_ms = ms(t_op.elapsed());
            // Cancel/drop cleanly
            println!(
                "  [OPEN-DISPATCH {tag}] size={:.2}MB | has_magic={hm}({hm_ms:.2}ms) | needs_password={np}({np_ms:.2}ms) | full_open_path_ui={op_ms:.2}ms",
                sz as f64 / (1024.0 * 1024.0)
            );
        }
        // Check why jixiao -> xls failed
        let jixiao_xlsx = Path::new(r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx");
        let result = convert_probe_xlsx(jixiao_xlsx, &tmp_dir);
        println!("  [JIXIAO-TO-XLS] write_result={:?}", result.err().map(|e| format!("{e:#}")));
    }

    // =========================================================================
    // DRILLDOWN 3: OpenMsg::Recalced UI poll (6-7ms) breakdown
    // =========================================================================
    println!("\n=== DRILLDOWN 3: OpenMsg::Recalced UI-POLL BREAKDOWN ===");
    for (label, p) in [
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx"),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx"),
        ("Excel_reference.xlsx", r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx"),
    ] {
        let Ok((mut wb_live, _)) = sheetcore::xlsx::load_diag(Path::new(p)) else { continue };
        let mut wb_calc = wb_live.clone();
        let t_x = Instant::now();
        let _ = sheetcore::xlinks::refresh_auto_safe(&mut wb_calc);
        let x_ms = ms(t_x.elapsed());
        let t_rec = Instant::now();
        sheetcore::formula::recalc_all(&mut wb_calc);
        let rec_ms = ms(t_rec.elapsed());

        let t_apply = Instant::now();
        SheetApp::apply_recalculated_workbook(&mut wb_live, wb_calc);
        let apply_ms = ms(t_apply.elapsed());

        let t_clone_base = Instant::now();
        let base_clone = Box::new(wb_live.clone());
        let clone_base_ms = ms(t_clone_base.elapsed());

        let t_untrusted = Instant::now();
        let has_untrusted = sheetcore::xlinks::has_untrusted_auto_links(&wb_live);
        let untrusted_ms = ms(t_untrusted.elapsed());

        drop(base_clone);
        println!(
            "  [RECALC-UI {label}] xlink_refresh={x_ms:.2}ms recalc_all={rec_ms:.2}ms | apply_recalculated_wb(UI)={apply_ms:.2}ms | clone_audit_baseline(UI)={clone_base_ms:.2}ms | has_untrusted_xlinks={has_untrusted}({untrusted_ms:.2}ms)"
        );
    }

    // =========================================================================
    // DRILLDOWN 4: SAVE OVERHEAD (+242ms to +591ms!) exact sub-stage breakdown
    // =========================================================================
    println!("\n=== DRILLDOWN 4: SAVE PIPELINE EXACT BREAKDOWN (Save #1 & Save #2) ===");
    for (label, p) in [
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx"),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx"),
        ("绩效大表-5月(1).xlsx", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx"),
        ("Excel_reference.xlsx", r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx"),
    ] {
        let (_ctx, mut app) = open_and_settle(Path::new(p));
        // Clean single-cell edit at an empty far cell so no cascading recalc dirties everything
        let sh0_r = app.wb.sheet(0).used_bounds().map(|b| b.2 + 5).unwrap_or(50);
        app.sel = (sh0_r, 0);
        app.sel_end = (sh0_r, 0);
        app.begin_edit(Some("12345".into()));
        let _ = app.commit_edit(None);
        // Settle any silent recalc before save so we separate pure save vs pending recalc
        let recalc_pending_before = app.tasks.recalc_pending();
        let needs_full_before = app.tasks.needs_full;
        let dirty_seeds_before = app.tasks.dirty_recalc_seeds.len();

        let safe_label: String = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let p_no_audit = tmp_dir.join(format!("dd_noaudit_{safe_label}.xlsx"));
        let p_with_audit = tmp_dir.join(format!("dd_withaudit_{safe_label}.xlsx"));
        let p_app1 = tmp_dir.join(format!("dd_app1_{safe_label}.xlsx"));
        let p_app2 = tmp_dir.join(format!("dd_app2_{safe_label}.xlsx"));

        // Micro-time each worker step directly!
        let mut snap = app.wb.clone();
        let base_opt = app.doc.audit.audit_state.baseline.as_deref().cloned();
        let kp = crate::audit_store::load_or_create_device_keypair().unwrap();
        let author = crate::audit_store::current_author("tester", &kp);

        let t_core_no_audit = Instant::now();
        let core_res = sheetcore::xlsx::save_atomic(&p_no_audit, &snap);
        let core_no_audit_ms = ms(t_core_no_audit.elapsed());
        let core_err = core_res.err().map(|e| format!("{e:#}"));

        let now_ms = sheetcore::revision::now_ms();
        let t_enable = Instant::now();
        let mut log = sheetcore::audit::AuditLog::enable(
            base_opt.as_ref().unwrap_or(&snap),
            author.clone(),
            &kp,
            now_ms,
        ).unwrap();
        log.bind_workbook_sheets(&mut snap);
        let enable_ms = ms(t_enable.elapsed());

        let t_h2 = Instant::now();
        let cur_hash = sheetcore::audit::workbook_state_hash(&snap);
        let h2_ms = ms(t_h2.elapsed());

        let t_diff = Instant::now();
        let state_changed = log.head_state_hash() != Some(cur_hash.as_str());
        let _ = log.append_commit_from_diff_with_state_hash(
            base_opt.as_ref().unwrap_or(&snap),
            &snap,
            cur_hash,
            author,
            &kp,
            "保存",
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &[],
            &[],
            &[],
            None,
            now_ms + 1,
            state_changed,
        );
        log.bind_workbook_sheets(&mut snap);
        snap.audit.log = Some(std::sync::Arc::new(log));
        let diff_commit_ms = ms(t_diff.elapsed());

        let t_snap_clone = Instant::now();
        let snap2 = snap.clone();
        let snap_clone_ms = ms(t_snap_clone.elapsed());
        drop(snap2);

        let t_save_audit = Instant::now();
        sheetcore::xlsx::save_atomic(&p_with_audit, &snap).expect("write current audit sample");
        let save_with_audit_ms = ms(t_save_audit.elapsed());

        let t_ver = Instant::now();
        let _ = crate::audit_store::verify_workbook_full(
            Some(&p_with_audit),
            &snap,
            Some(kp.pubkey_hex.as_str()),
        );
        let ver_ms = ms(t_ver.elapsed());

        // Now run real App Save #1 (auto-enable audit) and Save #2 (steady-state incremental audit)
        let run_app_save = |app: &mut SheetApp, dst: &Path| -> (f64, f64, f64, u64) {
            app.wb.dirty = true;
            let my_name = app.app.my_name.clone();
            let mut kpc = app.app.audit_keypair.clone();
            let t_ap = Instant::now();
            SheetApp::prepare_audit_save_ctx_for(
                &app.wb,
                &app.doc.audit.audit_state,
                &mut app.tasks,
                app.net.as_ref(),
                &my_name,
                &mut kpc,
                app.doc.audit.rev.len(),
            );
            app.app.audit_keypair = kpc;
            let ap_ms = ms(t_ap.elapsed());
            let t_ss = Instant::now();
            app.tasks.start_save(&mut app.wb, dst.to_path_buf());
            let ss_ms = ms(t_ss.elapsed());
            let dl = Instant::now() + Duration::from_secs(120);
            while app.tasks.saving.is_some() && Instant::now() < dl {
                app.poll_save();
                if app.tasks.saving.is_some() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let bg_ms = ms(t_ss.elapsed());
            assert!(app.tasks.saving.is_none() && dst.is_file(), "no save for {label}: {}", app.status);
            let rep = app.tasks.last_save_ms.expect("save receipt");
            (ap_ms, ss_ms, bg_ms, rep)
        };

        let (ap1, ss1, bg1, rep1) = run_app_save(&mut app, &p_app1);
        // Edit 1 cell again for Save #2 (steady state: audit log already enabled!)
        app.sel = (sh0_r + 1, 0);
        app.sel_end = (sh0_r + 1, 0);
        app.begin_edit(Some("67890".into()));
        let _ = app.commit_edit(None);
        let (ap2, ss2, bg2, rep2) = run_app_save(&mut app, &p_app2);

        println!("  [SAVE-DD {label}] recalc_pending={recalc_pending_before} needs_full={needs_full_before} dirty_seeds={dirty_seeds_before} core_err={core_err:?}");
        println!(
            "    micro: core_no_audit={core_no_audit_ms:.2}ms | AuditEnable(hash1+sign)={enable_ms:.2}ms | hash2={h2_ms:.2}ms | diff+commit={diff_commit_ms:.2}ms | snap.clone={snap_clone_ms:.2}ms | save_with_audit={save_with_audit_ms:.2}ms | post_verify(hash3)={ver_ms:.2}ms"
        );
        println!(
            "    app_save1(first/enable): ui_prep={ap1:.2}ms ui_start={ss1:.2}ms bg_total={bg1:.2}ms(rep={rep1}ms) | app_save2(steady): ui_prep={ap2:.2}ms ui_start={ss2:.2}ms bg_total={bg2:.2}ms(rep={rep2}ms)"
        );
    }

    // =========================================================================
    // DRILLDOWN 5: AUTOFIT breakdown (`snapshot_structure` + `commit_structure_tx` vs `MetaEdit`)
    // =========================================================================
    println!("\n=== DRILLDOWN 5: AUTOFIT BREAKDOWN (row0 & cols) ===");
    for (label, p, si) in [
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx", 4usize),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx", 20usize),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx", 16usize),
        ("绩效大表-5月(1).xlsx", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx", 2usize),
    ] {
        let (ctx, mut app) = open_and_settle(Path::new(p));
        app.switch_sheet_view(si);
        let _ = run_full_frame(&mut app, &ctx);
        let bounds = app.wb.sheet(si).used_bounds().unwrap_or((0, 0, 10, 10));

        // Split autofit_row(bounds.0) vs snapshot_structure + commit_structure_tx vs MetaEdit
        let t_afr = Instant::now();
        app.autofit_row(&ctx, bounds.0);
        let afr_total_ms = ms(t_afr.elapsed());
        // Calling autofit_row a second time hits `!changed` early return (pure compute_autofit_rows time!)
        let t_afr_nochg = Instant::now();
        app.autofit_row(&ctx, bounds.0);
        let comp_r_ms = ms(t_afr_nochg.elapsed());

        let noop = sheetcore::structural::Structural::InsertRows { at: 1_048_576, n: 0 };
        let t_sb = Instant::now();
        let before = sheetcore::undo::snapshot_structure(&app.wb, si, &noop);
        let snap_before_ms = ms(t_sb.elapsed());

        let t_set = Instant::now();
        let cur_h = app.wb.sheet(si).rows.size(bounds.0);
        app.wb.sheet_mut(si).rows.set_many([(bounds.0, cur_h + 1.0)]);
        let set_ms = ms(t_set.elapsed());

        let t_sa = Instant::now();
        let after = before.capture_after(&app.wb);
        let snap_after_ms = ms(t_sa.elapsed());

        let t_cmt = Instant::now();
        let effects = sheetcore::tx::TxEffects { touched_sheets: vec![si], ..Default::default() };
        app.commit_structure_tx("probe", (si, 0, 0), before, after, effects);
        let cmt_ms = ms(t_cmt.elapsed());

        // Compare with MetaEdit commit!
        let t_meta = Instant::now();
        let old_h = app.wb.sheet(si).rows.size(bounds.0);
        app.wb.sheet_mut(si).rows.set(bounds.0, old_h + 1.0);
        let edit = sheetcore::undo::MetaEdit {
            sheet: si,
            row_heights: vec![(bounds.0, Some(old_h), Some(old_h + 1.0))],
            ..Default::default()
        };
        app.commit_meta_tx("probe_meta", (si, 0, 0), edit, sheetcore::tx::RecalcScope::None, false, Vec::new());
        let meta_ms = ms(t_meta.elapsed());

        // Split autofit_sel_cols(bounds.1..=bounds.3): 1st call (mutates) vs 2nd call (no-change = pure compute!)
        app.sel = (bounds.0, bounds.1);
        app.sel_end = (bounds.0, bounds.3);
        let t_c1 = Instant::now();
        app.autofit_sel_cols(&ctx);
        let cols_total_ms = ms(t_c1.elapsed());
        let t_c2 = Instant::now();
        app.autofit_sel_cols(&ctx);
        let comp_c_ms = ms(t_c2.elapsed());

        println!(
            "  [AUTOFIT-DD {label} sh{si}] row0: total={afr_total_ms:.2}ms pure_compute={comp_r_ms:.2}ms | snapshot_before={snap_before_ms:.2}ms | set_many={set_ms:.2}ms | capture_after={snap_after_ms:.2}ms | commit_structure_tx={cmt_ms:.2}ms (vs MetaEdit={meta_ms:.2}ms) || cols({}..={}): total={cols_total_ms:.2}ms pure_compute={comp_c_ms:.2}ms",
            bounds.1, bounds.3
        );
    }

    // =========================================================================
    // DRILLDOWN 6: Stress Scenarios (CF, Diagnostics, Charts/Sparklines, PageView,
    //              Filter Cascading/UI, Sheet-Switch Thrashing, Arrow Nav, 20k Clipboard)
    // =========================================================================
    println!("\n=== DRILLDOWN 6A: CF-HEAVY SHEETS (Excel_reference sh78 & 绩效大表 sh2 UNFILTERED) ===");
    {
        // Excel_reference CF inventory & sh78
        let (ctx, mut app) = open_and_settle(Path::new(r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx"));
        let mut cf_sheets: Vec<(usize, String, usize, usize)> = app.wb.sheets.iter().enumerate()
            .filter(|(_, s)| !s.cf.blocks.is_empty())
            .map(|(i, s)| (i, s.name.clone(), s.cf.blocks.len(), s.cf.blocks.iter().map(|b| b.rules.len()).sum()))
            .collect();
        cf_sheets.sort_by(|a, b| b.3.cmp(&a.3));
        println!("  [EXCEL-REF CF TOP-5] {:?}", &cf_sheets[..cf_sheets.len().min(5)]);
        for si in [78usize, cf_sheets.first().map(|x| x.0).unwrap_or(10)] {
            if si >= app.wb.sheets.len() { continue; }
            app.switch_sheet_view(si);
            app.doc.view.scroll = Vec2::ZERO;
            let (f1, t1, _, _, _) = run_full_frame(&mut app, &ctx);
            let (f2, t2, _, _, _) = run_full_frame(&mut app, &ctx);
            let (f3, _, _, _, _) = run_full_frame(&mut app, &ctx);
            let mut scr = Vec::new();
            for _ in 0..20 {
                app.doc.view.scroll.y += 60.0;
                let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
                scr.push(u);
            }
            let (_, sp50, sp95, smax, sgt16) = stats(&scr);
            let (du, dt, dm, dc) = settle_diagnostics(&mut app, &ctx, 30);
            println!(
                "  [CF-STRESS Excel_ref sh{si} {:?}] f1={f1:.2}ms(t={t1:.2}) f2={f2:.2}ms(t={t2:.2}) f3={f3:.2}ms | scroll20: p50={sp50:.2} p95={sp95:.2} max={smax:.2} >16ms={sgt16}/20 | diag: ui={du:.2}ms settle={dt:.2}ms(marks={dm},cyc={dc})",
                app.wb.sheets[si].name
            );
        }
    }
    {
        // 绩效大表 sh2 UNFILTERED (all 21,270 rows visible with 20 CF blocks!)
        let (ctx, mut app) = open_and_settle(Path::new(r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx"));
        app.switch_sheet_view(2);
        let init_hidden = app.wb.sheet(2).hidden_rows.len();
        let init_hidden_user = app.wb.sheet(2).hidden_rows_user.len();
        let init_allows = app.wb.sheet(2).filter.as_ref().map(|f| f.allows.len()).unwrap_or(0);
        // Clear any active filter so all 21,270 rows are visible!
        if let Some(f) = app.wb.sheet_mut(2).filter.as_mut() {
            f.allows.clear();
            f.criteria.clear();
        }
        app.wb.sheet_mut(2).hidden_rows.clear();
        app.wb.sheet_mut(2).hidden_rows_user.clear();
        app.doc_gen += 1;
        app.caches.cf_stats_gen = u64::MAX;
        app.doc.view.scroll = Vec2::ZERO;
        let (f1, t1, s1, _, _) = run_full_frame(&mut app, &ctx);
        let (f2, _, _, _, _) = run_full_frame(&mut app, &ctx);
        let mut scr = Vec::new();
        for _ in 0..40 {
            app.doc.view.scroll.y += 60.0;
            let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
            scr.push(u);
        }
        let (_, sp50, sp95, smax, sgt16) = stats(&scr);
        // Single-cell edit on CF-heavy unfiltered sheet!
        app.doc.view.scroll = Vec2::ZERO;
        let _ = run_full_frame(&mut app, &ctx);
        app.sel = (5, 2);
        app.sel_end = (5, 2);
        let te = Instant::now();
        app.begin_edit(Some("测试".into()));
        let _ = app.commit_edit(None);
        let edit_ms = ms(te.elapsed());
        let (ef1, _, _, _, _) = run_full_frame(&mut app, &ctx);
        let (ef2, _, _, _, _) = run_full_frame(&mut app, &ctx);
        // Diagnostics on 181k-cell sheet!
        let (du, dt, dm, dc) = settle_diagnostics(&mut app, &ctx, 30);
        // Filter dropdown on unfiltered 21,270 rows
        let t_fo = Instant::now();
        let mut pop = FilterPopup::open_with_styles(
            app.wb.sheet(2), &app.wb.styles, app.wb.date_system, app.doc_gen, 0,
            egui::pos2(200.0, 200.0), Some(ctx.clone()),
        );
        let fo_ui = ms(t_fo.elapsed());
        let mut fo_bg = 0.0;
        let mut fo_items = 0usize;
        if let Some(p) = pop.as_mut() {
            if let Some(rx) = p.loading.take() {
                let tb = Instant::now();
                if let Ok(l) = rx.recv_timeout(Duration::from_secs(30)) { p.list = l; }
                fo_bg = ms(tb.elapsed());
            }
            fo_items = p.list.items.len();
        }
        println!(
            "  [JIXIAO sh2 UNFILTERED] init_hidden={init_hidden} user_hidden={init_hidden_user} allows={init_allows} | f1={f1:.2}ms(t={t1:.2},sh={s1}) f2={f2:.2}ms | scroll40V: p50={sp50:.2} p95={sp95:.2} max={smax:.2} >16ms={sgt16}/40 | edit={edit_ms:.2}ms post_f1={ef1:.2}ms post_f2={ef2:.2}ms | diag: ui={du:.2}ms settle={dt:.2}ms(marks={dm},cyc={dc}) | filter_open: ui={fo_ui:.2}ms bg={fo_bg:.2}ms items={fo_items}"
        );
        // Sheet-switch thrashing sh1 <-> sh2 (unfiltered, 4 round-trips)
        app.wb.sheet_mut(1).hidden_rows.clear();
        let mut sw_times = Vec::new();
        for _ in 0..4 {
            app.switch_sheet_view(1);
            let (u1, _, _, _, _) = run_full_frame(&mut app, &ctx);
            app.switch_sheet_view(2);
            let (u2, _, _, _, _) = run_full_frame(&mut app, &ctx);
            sw_times.push((u1, u2));
        }
        println!("  [SHEET-SWITCH-THRASH Jixiao sh1<->sh2] {:?}", sw_times);
    }

    println!("\n=== DRILLDOWN 6B: DIAGNOSTICS ON HEAVY FORMULA SHEETS ===");
    for (label, p, sheets) in [
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx", vec![4usize, 7, 8]),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx", vec![20usize]),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx", vec![12usize, 16]),
        ("Excel_reference.xlsx", r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx", vec![17usize]),
    ] {
        let (ctx, mut app) = open_and_settle(Path::new(p));
        for si in sheets {
            app.switch_sheet_view(si);
            let (du, dt, dm, dc) = settle_diagnostics(&mut app, &ctx, 30);
            println!(
                "  [DIAG {label} sh{si} {:?}] cells={} fml={} | ui_spawn={du:.2}ms settle_total={dt:.2}ms marks={dm} cycles={dc}",
                app.wb.sheets[si].name,
                app.wb.sheets[si].len(),
                app.wb.sheets[si].formula_cells().count()
            );
        }
    }

    println!("\n=== DRILLDOWN 6C: CHARTS / SPARKLINES / PICTURES / TESS (02_rendering_layout.xlsx) ===");
    {
        let (ctx, mut app) = open_and_settle(Path::new(r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"));
        let _ = run_full_frame(&mut app, &ctx);
        for si in [2usize, 4, 10, 13, 15, 16, 18] {
            app.switch_sheet_view(si);
            app.doc.view.scroll = Vec2::ZERO;
            let (f1, t1, s1, m1, tr1) = run_full_frame(&mut app, &ctx);
            let (f2, t2, _, _, _) = run_full_frame(&mut app, &ctx);
            let mut scr = Vec::new();
            let mut scr_t = Vec::new();
            for _ in 0..20 {
                app.doc.view.scroll.y += 40.0;
                let (u, t, _, _, _) = run_full_frame(&mut app, &ctx);
                scr.push(u);
                scr_t.push(t);
            }
            let (_, sp50, sp95, smax, sgt16) = stats(&scr);
            let (_, tp50, _, tmax, _) = stats(&scr_t);
            println!(
                "  [02-RENDER sh{si} {:?}] f1={f1:.2}ms(t={t1:.2},sh={s1},m={m1},tri={tr1}) f2={f2:.2}ms(t={t2:.2}) | scroll20: p50={sp50:.2} p95={sp95:.2} max={smax:.2} >16ms={sgt16}/20 (tess p50={tp50:.2} max={tmax:.2})",
                app.wb.sheets[si].name
            );
        }
        // Test chart live sync when editing chart source sheet (sh22 图表数据)
        app.switch_sheet_view(22);
        let _ = run_full_frame(&mut app, &ctx);
        app.sel = (6, 2);
        app.sel_end = (6, 2);
        let te = Instant::now();
        app.begin_edit(Some("999".into()));
        let _ = app.commit_edit(None);
        let edit_src_ms = ms(te.elapsed());
        let (ef_src, _, _, _, _) = run_full_frame(&mut app, &ctx);
        app.switch_sheet_view(2);
        let (ef_chart_after, ef_chart_t, _, _, _) = run_full_frame(&mut app, &ctx);
        println!(
            "  [CHART-LIVE-SYNC] edit_source(sh22)={edit_src_ms:.2}ms frame={ef_src:.2}ms | switch_to_12charts(sh2)={ef_chart_after:.2}ms(t={ef_chart_t:.2})"
        );
    }

    println!("\n=== DRILLDOWN 6D: PAGE-VIEW (65k rows), FILTER UI (65k), ARROW-NAV, 20K CLIPBOARD (03_data_pivots sh16) ===");
    {
        let (ctx, mut app) = open_and_settle(Path::new(r"D:\CELLAN-acceptance\03_data_pivots.xlsx"));
        app.switch_sheet_view(16);
        let _ = run_full_frame(&mut app, &ctx);

        // Page Layout & Page Break Preview with exact PageGeo page counts and shape explosion check
        for (vm, vname) in [(1u8, "PageLayout"), (2u8, "PageBreakPreview")] {
            app.doc.view.view_mode = vm;
            app.doc.view.scroll = Vec2::ZERO;
            let (f1, t1, s1, m1, tr1) = run_full_frame(&mut app, &ctx);
            let (px, py) = app.caches.page_geometry.as_ref().map(|(_, _, g)| (g.pages_x, g.pages_y)).unwrap_or((0, 0));
            let max_y = app.caches.page_geometry.as_ref().map(|(_, _, g)| g.total_h).unwrap_or(0.0);
            app.doc.view.scroll.y = max_y * 0.5;
            let (fm, tm, sm, _, _) = run_full_frame(&mut app, &ctx);
            app.doc.view.scroll.y = (max_y - 900.0).max(0.0);
            let (fb, tb, sb, _, _) = run_full_frame(&mut app, &ctx);
            println!(
                "  [PAGE-DD {vname} sh16] pages={px}x{py}={} | top={f1:.2}ms(t={t1:.2},sh={s1},m={m1},tri={tr1}) | mid={fm:.2}ms(t={tm:.2},sh={sm}) | bot={fb:.2}ms(t={tb:.2},sh={sb})",
                px * py
            );
        }
        app.doc.view.view_mode = 0;
        app.doc.view.scroll = Vec2::ZERO;
        let _ = run_full_frame(&mut app, &ctx);

        // Rapid arrow-key nav (40 steps inside viewport = pure Tier-2 viewport_hit!)
        app.sel = (6, 0);
        app.sel_end = (6, 0);
        let _ = run_full_frame(&mut app, &ctx);
        let mut arrow_full = Vec::new();
        let mut arrow_grid = Vec::new();
        for i in 0..40u32 {
            app.sel = (6 + (i % 20), 0);
            app.sel_end = app.sel;
            let (u, _, _, _, _) = run_full_frame(&mut app, &ctx);
            arrow_full.push(u);
        }
        for i in 0..40u32 {
            app.sel = (6 + (i % 20), 0);
            app.sel_end = app.sel;
            let (u, _, _) = run_grid_only_frame(&mut app, &ctx);
            arrow_grid.push(u);
        }
        let (_, af50, af95, afmax, _) = stats(&arrow_full);
        let (_, ag50, ag95, agmax, _) = stats(&arrow_grid);
        println!(
            "  [ARROW-NAV-40 viewport_hit sh16] full: p50={af50:.2} p95={af95:.2} max={afmax:.2} | grid_only: p50={ag50:.2} p95={ag95:.2} max={agmax:.2}"
        );

        // Sheet-switch thrashing sh16 (1.57M) <-> sh12 (36k)
        let mut sw16 = Vec::new();
        for _ in 0..4 {
            app.switch_sheet_view(12);
            let (u12, _, _, _, _) = run_full_frame(&mut app, &ctx);
            app.switch_sheet_view(16);
            let (u16, _, _, _, _) = run_full_frame(&mut app, &ctx);
            sw16.push((u12, u16));
        }
        println!("  [SHEET-SWITCH-THRASH 03_data_pivots sh12<->sh16] {:?}", sw16);

        // Cascading Filter open + UI draw + search with 65,540 items
        // First apply a real filter on col 2 (say Region/Category) to trigger true cascading on col 0!
        if let Some(mut pop2) = FilterPopup::open_with_styles(
            app.wb.sheet(16), &app.wb.styles, app.wb.date_system, app.doc_gen, 2,
            egui::pos2(200.0, 200.0), Some(ctx.clone()),
        ) {
            if let Some(rx) = pop2.loading.take() {
                if let Ok(l) = rx.recv_timeout(Duration::from_secs(30)) { pop2.list = l; }
            }
            let allow2: std::collections::HashSet<String> = pop2.list.items.iter().take(2).map(|(v, _)| v.clone()).collect();
            if let Some(f) = app.wb.sheet_mut(16).filter.as_mut() {
                f.allows.insert(2, allow2);
            }
            app.recalc_filter_hidden();
        }
        let t_fc = Instant::now();
        let mut pop0 = FilterPopup::open_with_styles(
            app.wb.sheet(16), &app.wb.styles, app.wb.date_system, app.doc_gen, 0,
            egui::pos2(200.0, 200.0), Some(ctx.clone()),
        );
        let fc_ui = ms(t_fc.elapsed());
        let mut fc_bg = 0.0;
        let mut fc_items = 0usize;
        if let Some(p) = pop0.as_mut() {
            if let Some(rx) = p.loading.take() {
                let tb = Instant::now();
                if let Ok(l) = rx.recv_timeout(Duration::from_secs(30)) { p.list = l; }
                fc_bg = ms(tb.elapsed());
            }
            fc_items = p.list.items.len();
        }
        // Attach open popup and render frames + search typing!
        app.dialogs.data.filter_popup = pop0;
        let (fp_f1, fp_t1, _, _, _) = run_full_frame(&mut app, &ctx);
        if let Some(p) = app.dialogs.data.filter_popup.as_mut() {
            p.search = "00".into();
        }
        let (fp_search1, _, _, _, _) = run_full_frame(&mut app, &ctx);
        if let Some(p) = app.dialogs.data.filter_popup.as_mut() {
            p.search = "001".into();
        }
        let (fp_search2, _, _, _, _) = run_full_frame(&mut app, &ctx);
        app.dialogs.data.filter_popup = None;
        if let Some(f) = app.wb.sheet_mut(16).filter.as_mut() {
            f.allows.clear();
        }
        app.recalc_filter_hidden();
        println!(
            "  [FILTER-CASCADING+UI sh16] open_ui={fc_ui:.2}ms bg_cascading={fc_bg:.2}ms items={fc_items} | popup_f1={fp_f1:.2}ms(t={fp_t1:.2}) | search('00')={fp_search1:.2}ms search('001')={fp_search2:.2}ms"
        );

        // Bulk 20,000 x 10 (200k cells) Clipboard copy / paste / clear / undo!
        app.sel = (6, 0);
        app.sel_end = (20_005, 9);
        let t_cp = Instant::now();
        app.clip_copy(false, &ctx);
        let cp_ms = ms(t_cp.elapsed());

        app.sel = (70_000, 0);
        app.sel_end = (70_000, 0);
        let t_pa = Instant::now();
        app.clip_paste(false, None);
        let pa_ms = ms(t_pa.elapsed());
        let (pa_fr, _, _, _, _) = run_full_frame(&mut app, &ctx);

        app.sel = (70_000, 0);
        app.sel_end = (89_999, 9);
        let t_cl = Instant::now();
        app.clear_selection();
        let cl_ms = ms(t_cl.elapsed());
        let (cl_fr, _, _, _, _) = run_full_frame(&mut app, &ctx);

        let t_un = Instant::now();
        app.do_undo(false);
        let un_ms = ms(t_un.elapsed());
        println!(
            "  [BULK-CLIPBOARD 20000x10 sh16] copy={cp_ms:.2}ms | paste={pa_ms:.2}ms(post_frame={pa_fr:.2}ms) | clear={cl_ms:.2}ms(post_frame={cl_fr:.2}ms) | undo_clear={un_ms:.2}ms"
        );
    }
}

#[test]
fn phase2_incremental_font_merge_preserves_atlas_and_updates_families() {
    let ctx = egui::Context::default();
    let mut defs1 = egui::FontDefinitions::default();
    defs1.families.insert(
        egui::FontFamily::Name("p2-initial".into()),
        defs1
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    system_fonts::install(&ctx, defs1.clone());
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("warmup glyph");
        });
    });
    let atlas_before = grid_render_cache::FontAtlasId::current(&ctx);
    let gen_before = system_fonts::generation();
    let mut defs2 = defs1;
    defs2.families.insert(
        egui::FontFamily::Name("p2-dynamic".into()),
        defs2
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    );
    system_fonts::install(&ctx, defs2);
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label(
                egui::RichText::new("after merge")
                    .font(egui::FontId::new(12.0, egui::FontFamily::Name("p2-dynamic".into()))),
            );
        });
    });
    assert!(
        grid_render_cache::FontAtlasId::current(&ctx) == atlas_before,
        "mid-session font install must update Fonts in place without wiping TextureAtlas"
    );
    assert!(
        system_fonts::generation() > gen_before,
        "system_fonts::generation must advance after in-place font merge"
    );
    let has_dynamic = ctx.fonts(|f| {
        f.families()
            .into_iter()
            .any(|fam| fam == egui::FontFamily::Name("p2-dynamic".into()))
    });
    assert!(has_dynamic, "newly added font family must be immediately active");
}

#[test]
fn phase2_per_sheet_render_lru_retains_caches_across_tab_switches() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("p2-sheet-lru");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    for si in 0..2 {
        let sh = app.wb.sheet_mut(si);
        for r in 0..20u32 {
            for c in 0..5u32 {
                sh.set(
                    r,
                    c,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number((si * 1000 + r as usize * 10 + c as usize) as f64),
                        formula: None,
                    },
                );
            }
        }
        sh.merges.push((0, 0, 0, 2));
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([220, 240, 220]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 19, 4)],
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: sheetcore::cf::CfKind::CellIs {
                    op: sheetcore::cf::CfOp::Greater,
                    a: "5".into(),
                    b: String::new(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
    }
    app.sheet_idx = 0;
    let _ = run_full_frame(&mut app, &ctx);
    let cells_sh0 = app.caches.cf_inputs.grid.cells.len();
    assert!(cells_sh0 > 0, "Sheet 0 should populate PreparedCell cache");
    assert!(app.caches.cf_cache.is_some(), "Sheet 0 should populate cf_cache");

    app.sheet_idx = 1;
    let _ = run_full_frame(&mut app, &ctx);
    assert!(app.caches.cf_inputs.grid.cells.len() > 0, "Sheet 1 should populate PreparedCell cache");

    // Switch back to Sheet 0: LRU should restore Sheet 0's caches immediately.
    app.sheet_idx = 0;
    let cur_id = app.wb.sheet(0).identity;
    app.caches.cf_inputs.activate_sheet(
        cur_id,
        app.workspace.wb_epoch,
        &mut app.caches.cf_stats,
        &mut app.caches.cf_cache,
        &mut app.caches.cf_stats_gen,
    );
    assert_eq!(
        app.caches.cf_inputs.grid.cells.len(),
        cells_sh0,
        "returning to Sheet 0 must restore cached PreparedCells from LRU"
    );
    assert!(app.caches.cf_cache.is_some(), "returning to Sheet 0 must restore cf_cache from LRU");

    // Invalidation must clear the LRU so stale caches cannot leak after mutations.
    app.invalidate_render_and_layout_caches();
    app.sheet_idx = 1;
    let id1 = app.wb.sheet(1).identity;
    app.caches.cf_inputs.activate_sheet(
        id1,
        app.workspace.wb_epoch,
        &mut app.caches.cf_stats,
        &mut app.caches.cf_cache,
        &mut app.caches.cf_stats_gen,
    );
    assert!(app.caches.cf_inputs.grid.cells.is_empty(), "invalidate_render_and_layout_caches must clear sheet LRU");
}

#[test]
fn phase2_page_view_visible_index_range_matches_linear_scan() {
    for &(origin, stride, span, count, clip_min, clip_max) in &[
        (0.0f32, 820.0f32, 800.0f32, 0usize, 0.0f32, 1280.0f32),
        (10.0, 820.0, 800.0, 5000, 0.0, 1280.0),
        (-250_000.0, 820.0, 800.0, 5000, 50.0, 1400.0),
        (-9_000_000.0, 820.0, 800.0, 5000, 50.0, 1400.0),
        (2000.0, 820.0, 800.0, 100, 50.0, 1400.0),
        (-810.0, 820.0, 20.0, 1000, 0.0, 820.0),
    ] {
        let got = crate::grid::page_view::visible_page_index_range(
            origin, stride, span, count, clip_min, clip_max,
        );
        let mut brute_lo = usize::MAX;
        let mut brute_hi = 0usize;
        for i in 0..count {
            let p0 = origin + i as f32 * stride;
            let p1 = p0 + span;
            if p0 < clip_max && p1 > clip_min {
                brute_lo = brute_lo.min(i);
                brute_hi = brute_hi.max(i + 1);
            }
        }
        if brute_lo == usize::MAX {
            for i in got {
                let p0 = origin + i as f32 * stride;
                assert!(p0 >= clip_max || p0 + span <= clip_min);
            }
        } else {
            assert!(
                got.start <= brute_lo && got.end >= brute_hi,
                "got={got:?} must cover brute={brute_lo}..{brute_hi}"
            );
            assert!(
                got.len() <= (brute_hi - brute_lo) + 2,
                "got={got:?} should stay O(visible) vs brute={brute_lo}..{brute_hi}"
            );
        }
    }
}

#[test]
fn phase2_autofit_undo_uses_meta_edit_and_restores_exact_dimensions() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("p2-autofit-meta-undo");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let before_w = [app.wb.sheet(0).cols.size(0), app.wb.sheet(0).cols.size(2)];
    let before_h = [app.wb.sheet(0).rows.size(1), app.wb.sheet(0).rows.size(4)];

    app.apply_col_widths_undoable(vec![(0, 128.0), (2, 210.0)], "col".into());
    app.apply_row_heights_undoable(vec![(1, 34.0), (4, 52.0)], "row".into());
    assert_eq!(app.undo.depth(), (2, 0));
    assert!((app.wb.sheet(0).cols.size(0) - 128.0).abs() < 0.01);
    assert!((app.wb.sheet(0).cols.size(2) - 210.0).abs() < 0.01);
    assert!((app.wb.sheet(0).rows.size(1) - 34.0).abs() < 0.01);
    assert!((app.wb.sheet(0).rows.size(4) - 52.0).abs() < 0.01);

    app.do_undo(false);
    assert!((app.wb.sheet(0).rows.size(1) - before_h[0]).abs() < 0.01);
    assert!((app.wb.sheet(0).rows.size(4) - before_h[1]).abs() < 0.01);
    assert!((app.wb.sheet(0).cols.size(0) - 128.0).abs() < 0.01);

    app.do_undo(false);
    assert!((app.wb.sheet(0).cols.size(0) - before_w[0]).abs() < 0.01);
    assert!((app.wb.sheet(0).cols.size(2) - before_w[1]).abs() < 0.01);
    assert_eq!(app.undo.depth(), (0, 2));

    app.do_undo(true);
    assert!((app.wb.sheet(0).cols.size(0) - 128.0).abs() < 0.01);
    app.do_undo(true);
    assert!((app.wb.sheet(0).rows.size(4) - 52.0).abs() < 0.01);
}

#[test]
fn phase2_async_encrypted_open_emits_needs_password_without_ui_block() {
    use crate::test_env::TestEnv;
    let env = TestEnv::new("p2-async-pw-open");
    let enc_path = env.path("secret.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Text("top-secret".into()),
            formula: None,
        },
    );
    wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "pw123".into(),
        spin: 1000,
    });
    sheetcore::xlsx::save_atomic(&enc_path, &wb).unwrap();
    assert!(sheetcore::crypto::needs_password(&enc_path));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.open_path(enc_path.clone());
    assert!(
        app.dialogs.security.pw_prompt.is_none(),
        "open_path must not synchronously parse CFB / set pw_prompt on UI thread"
    );
    assert!(app.tasks.open_rx.is_some());

    let deadline = Instant::now() + Duration::from_secs(10);
    while app.dialogs.security.pw_prompt.is_none() && Instant::now() < deadline {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(2));
    }
    let prompt = app
        .dialogs.security.pw_prompt
        .as_ref()
        .expect("background open worker must emit OpenMsg::NeedsPassword");
    assert_eq!(prompt.0, enc_path);
    assert!(!app.tasks.busy);
    assert!(app.tasks.open_label.is_none());
}

#[test]
fn phase2_clean_save_fast_audit_verification_preserves_chain_and_rollback_detection() {
    use crate::test_env::TestEnv;
    let env = TestEnv::new("p2-fast-audit-save");
    let path = env.path("audited.xlsx");
    let backup_v1 = env.path("audited_v1_backup.xlsx");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.opt_in_audit_for_current_workbook(false);
    app.wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(10.0),
            formula: None,
        },
    );

    let save_once = |app: &mut SheetApp, dst: &Path| {
        app.wb.dirty = true;
        let my_name = app.app.my_name.clone();
        let mut kpc = app.app.audit_keypair.clone();
        SheetApp::prepare_audit_save_ctx_for(
            &app.wb,
            &app.doc.audit.audit_state,
            &mut app.tasks,
            app.net.as_ref(),
            &my_name,
            &mut kpc,
            app.doc.audit.rev.len(),
        );
        app.app.audit_keypair = kpc;
        app.tasks.start_save(&mut app.wb, dst.to_path_buf());
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.tasks.saving.is_some() {
            app.poll_save();
            if app.tasks.saving.is_some() {
                assert!(Instant::now() < deadline, "save timed out");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };

    // Save #1: auto-enables genesis + commit #2 (parallel state hashes + verify_after_clean_save).
    save_once(&mut app, &path);
    let ver1 = app
        .doc.audit.audit_state
        .verification
        .as_ref()
        .expect("Save #1 must produce audit verification");
    assert_eq!(ver1.severity, sheetcore::audit::AuditSeverity::Verified);
    assert!(ver1.issues.is_empty());
    assert_eq!(ver1.head_seq, 2);
    std::fs::copy(&path, &backup_v1).unwrap();

    // Save #2: incremental commit #3 on already-verified chain (verify_after_clean_save fast path).
    app.wb.sheet_mut(0).set(
        0,
        1,
        sheetcore::Cell {
            value: sheetcore::Value::Number(20.0),
            formula: None,
        },
    );
    save_once(&mut app, &path);
    let ver2 = app
        .doc.audit.audit_state
        .verification
        .as_ref()
        .expect("Save #2 must produce audit verification");
    assert_eq!(ver2.severity, sheetcore::audit::AuditSeverity::Verified);
    assert!(ver2.issues.is_empty());
    assert_eq!(ver2.head_seq, 3);

    // Independent full verification of reloaded file must agree 100%.
    let pk = app.app.audit_keypair.as_ref().map(|k| k.pubkey_hex.clone());
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    let full_ver = audit_store::verify_workbook_full(Some(&path), &reloaded, pk.as_deref())
        .expect("reloaded file must have audit log");
    assert_eq!(full_ver.severity, sheetcore::audit::AuditSeverity::Verified);
    assert_eq!(full_ver.head_seq, 3);

    // Overwriting with older backup_v1 (seq 2 < watermark seq 3) MUST still trigger RollbackDetected!
    std::fs::copy(&backup_v1, &path).unwrap();
    let rolled_back = sheetcore::xlsx::load(&path).unwrap();
    let rb_ver = audit_store::verify_workbook_full(Some(&path), &rolled_back, pk.as_deref())
        .expect("rollback must be detected");
    assert_eq!(rb_ver.severity, sheetcore::audit::AuditSeverity::Tampered);
    assert!(
        rb_ver
            .issues
            .iter()
            .any(|i| i.kind == sheetcore::audit::AuditIssueKind::RollbackDetected),
        "watermark rollback detection must remain intact: {:?}",
        rb_ver.issues
    );
}

#[test]
fn phase2_bulk_sparse_paste_2d_style_coalescing_preserves_exact_styles() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("p2-bulk-paste-styles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut sids = Vec::new();
    for i in 0..4u8 {
        let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: i % 2 == 1,
            fill: Some([200 + i * 10, 210, 220]),
            ..Default::default()
        });
        sids.push(sid);
    }
    // 1_000 rows x 8 cols = 8_000 cells (> COW_BATCH_THRESHOLD = 5_000) to hit streaming CoW path.
    let rows = 1_000u32;
    let cols = 8u32;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..rows {
            for c in 0..cols {
                if (r + c) % 17 == 0 {
                    continue; // sparse blank hole
                }
                sh.set(
                    r,
                    c,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number((r * 10 + c) as f64),
                        formula: None,
                    },
                );
                let sid = if r == 500 && c == 3 {
                    sids[1] // distinct single-cell override inside column 3 band (sids[3])
                } else {
                    sids[(c as usize) % sids.len()]
                };
                sh.set_style(r, c, sid);
            }
        }
    }
    assert_ne!(sids[1], sids[3], "override style must differ from column 3 band style");
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.style_of(500, 3), sids[1]);
        assert_eq!(sh.style_of(499, 3), sids[3]);
        assert_eq!(sh.style_of(501, 3), sids[3]);
        assert_ne!(
            sh.style_of(500, 3),
            sh.style_of(499, 3),
            "source override at (500, 3) must differ from (499, 3)"
        );
        assert_ne!(
            sh.style_of(500, 3),
            sh.style_of(501, 3),
            "source override at (500, 3) must differ from (501, 3)"
        );
    }
    app.sel = (0, 0);
    app.sel_end = (rows - 1, cols - 1);
    app.clip_copy(false, &ctx);
    app.sel = (2_000, 2);
    app.sel_end = (2_000, 2);
    app.clip_paste(false, None);

    let sh = app.wb.sheet(0);
    for r in 0..rows {
        for c in 0..cols {
            let expected_val = sh.value(r, c);
            let got_val = sh.value(2_000 + r, 2 + c);
            assert_eq!(got_val, expected_val, "value mismatch at ({r},{c})");
            let expected_sid = sh.style_of(r, c);
            let got_sid = sh.style_of(2_000 + r, 2 + c);
            assert_eq!(got_sid, expected_sid, "style mismatch at ({r},{c})");
        }
    }
    assert_eq!(
        sh.style_of(2_500, 5),
        sids[1],
        "distinct single-cell override must be preserved at destination (2500, 5)"
    );
    assert_eq!(sh.style_of(2_499, 5), sids[3]);
    assert_eq!(sh.style_of(2_501, 5), sids[3]);

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(2_000, 3), sheetcore::Value::Empty);
    assert_eq!(app.wb.sheet(0).style_of(2_000, 3), 0);
    assert_eq!(
        app.wb.sheet(0).value(2_500, 5),
        sheetcore::Value::Empty,
        "undo must clear destination override value at (2500, 5)"
    );
    assert_eq!(
        app.wb.sheet(0).style_of(2_500, 5),
        0,
        "undo must restore destination override style at (2500, 5)"
    );
    assert_eq!(
        app.wb.sheet(0).style_of(500, 3),
        sids[1],
        "source override at (500, 3) must remain intact after undo"
    );
}

#[test]
fn phase2_filter_popup_background_meta_and_lightweight_snapshot_matches_sync() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("p2-filter-bg-meta");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let fill_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([255, 240, 200]),
        ..Default::default()
    });
    let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    let nrows = 2_500u32;
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::Cell { value: sheetcore::Value::Text("Date".into()), formula: None });
        for r in 1..=nrows {
            sh.set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(45_000.0 + (r % 15) as f64),
                    formula: None,
                },
            );
            sh.set_style(r, 0, if r % 10 == 0 { fill_sid } else { date_sid });
        }
        sh.filter = Some(sheetcore::sort_filter::Filter {
            range: (0, 0, nrows, 0),
            ..Default::default()
        });
    }
    let sync_meta = sheetcore::sort_filter::collect_column_dates_and_colors(
        app.wb.sheet(0),
        &app.wb.styles,
        app.wb.date_system,
        (0, 0, nrows, 0),
        0,
    );
    let mut popup = FilterPopup::open_with_styles(
        app.wb.sheet(0),
        &app.wb.styles,
        app.wb.date_system,
        app.doc_gen,
        0,
        egui::pos2(100.0, 100.0),
        Some(ctx.clone()),
    )
    .expect("filter popup should open");
    assert!(popup.loading.is_some());
    assert!(popup.meta_loading.is_some());

    let list = popup
        .loading
        .take()
        .unwrap()
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    popup.list = list;
    let bg_meta = popup
        .meta_loading
        .take()
        .unwrap()
        .try_recv()
        .expect("meta must already be sent before choices list arrives");
    assert_eq!(bg_meta.dates, sync_meta.dates);
    assert_eq!(bg_meta.fill_colors, sync_meta.fill_colors);
    assert_eq!(bg_meta.font_colors, sync_meta.font_colors);
    // 15 dates, and three of those numbers again in the cells that have no date format.
    assert_eq!(popup.list.items.len(), 18);
}

#[test]
fn goto_blanks_drag_selection_11738_rows_debounces_stats_and_settles_exact() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("goto-blanks-drag-stats");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let total_rows = 11_738u32;
    let mut expected_sum = 0.0f64;
    let mut expected_count = 0u64;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..total_rows {
            if r % 2 == 0 {
                let v = (r / 2 + 1) as f64;
                sh.set(r, 0, sheetcore::Cell { value: sheetcore::Value::Number(v), formula: None });
                expected_sum += v;
                expected_count += 1;
            }
        }
    }
    app.doc_gen += 1;

    // Simulate active mouse drag extending from row 0 down to row 11,737 across 40 frames.
    app.sel = (0, 0);
    app.interaction.grid_press = Some((0, 0));
    let t_drag = Instant::now();
    for step in 1..=40u32 {
        let end_r = ((total_rows - 1) * step / 40).min(total_rows - 1);
        app.sel_end = (end_r, 0);
        let _ = app.selection_stats_label_cached(&ctx, 0b111111);
    }
    assert!(
        t_drag.elapsed() < Duration::from_secs(2),
        "40 drag-selection frames on 11,738 rows must stay non-blocking, took {:?}",
        t_drag.elapsed()
    );
    assert!(
        app.caches.cf_inputs.stats_drag_last_submit.is_some(),
        "active drag should arm stats debounce timestamp"
    );

    // Release drag and verify stats immediately submits and settles to exact values.
    app.interaction.grid_press = None;
    app.sel_end = (total_rows - 1, 0);
    let mut expected_acc = selection_stats::StatsAcc::default();
    for k in 1..=expected_count {
        expected_acc.add(Some(k as f64));
    }
    let expected_text = expected_acc.text(0b111111);
    assert_eq!(expected_acc.sum, expected_sum);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = String::new();
    while Instant::now() < deadline {
        got = app.selection_stats_label_cached(&ctx, 0b111111);
        if got == expected_text {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(got, expected_text, "settled drag stats must match exact Sum/Count/Avg/Min/Max");
    assert!(
        app.caches.cf_inputs.stats_drag_last_submit.is_none(),
        "releasing drag must clear debounce timestamp"
    );
}

#[test]
fn goto_blanks_5869_disjoint_extra_sel_steady_state_render_and_index_cache() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("goto-blanks-5869-render");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let total_rows = 11_738u32;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..total_rows {
            if r % 2 == 0 {
                sh.set(r, 0, sheetcore::Cell { value: sheetcore::Value::Number(r as f64), formula: None });
            }
        }
    }
    app.doc_gen += 1;

    // 5,869 disjoint odd-row blank selections (row 1 primary + 5,868 extra_sel).
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.doc.view.extra_sel = (1..5_869u32)
        .map(|k| {
            let r = k * 2 + 1;
            (r, 0, r, 0)
        })
        .collect();
    app.doc.view.bump_extra_sel_rev();

    let idx1 = app.selection_index();
    let idx2 = app.selection_index();
    assert!(std::sync::Arc::ptr_eq(&idx1, &idx2), "SelectionIndex must cache-hit by Arc pointer");
    assert_eq!(idx1.rect_count(), 5_869);
    assert!(idx1.known_disjoint());
    assert!(idx1.contains_cell(11_737, 0));
    assert!(!idx1.contains_cell(11_736, 0));
    assert!(idx1.expanded_contains_cell(5_001, 0));
    assert!(!idx1.expanded_contains_cell(5_000, 0));

    let mut visited_in_viewport = 0usize;
    idx1.visit_extra_in_row_bands(Some((0, 40)), None, |_| {
        visited_in_viewport += 1;
    });
    assert_eq!(
        visited_in_viewport, 19,
        "viewport row band 0..=40 should visit only visible odd extra rows (3..=39), not all 5,868"
    );

    assert!(find_replace::has_multi_cell_selection(
        &app.wb,
        app.sheet_idx,
        app.sel_rect(),
        &app.doc.view.extra_sel
    ));

    // Warmup + steady-state grid-only and full frames.
    let _ = run_grid_only_frame(&mut app, &ctx);
    let mut max_grid_shapes = 0usize;
    let t_grid = Instant::now();
    for _ in 0..15 {
        let (_, _, shapes_len) = run_grid_only_frame(&mut app, &ctx);
        max_grid_shapes = max_grid_shapes.max(shapes_len);
    }
    assert!(
        max_grid_shapes < 1_500,
        "viewport culling + Mesh batching must bound shapes (got {max_grid_shapes}, unfixed would emit >11,700)"
    );
    assert!(
        t_grid.elapsed() < Duration::from_secs(10),
        "15 grid frames with 5,869 disjoint selections took too long: {:?}",
        t_grid.elapsed()
    );

    let mut max_full_shapes = 0usize;
    for _ in 0..5 {
        let (_, _, shapes_len, _, _) = run_full_frame(&mut app, &ctx);
        max_full_shapes = max_full_shapes.max(shapes_len);
    }
    assert!(
        max_full_shapes < 2_500,
        "full frame shapes must stay bounded with 5,869 disjoint selections (got {max_full_shapes})"
    );
    assert!(
        std::sync::Arc::ptr_eq(&idx1, &app.selection_index()),
        "steady-state frames must reuse the exact same SelectionIndex without rebuilding"
    );
}

#[test]
fn goto_blanks_post_fill_5869_disjoint_rects_stats_and_overlap_dedup() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("goto-blanks-5869-stats");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let total_rects = 5_869u32;

    // Fill all 5,869 odd rows with 10.0 while keeping all 5,869 disjoint rects selected (post Ctrl+Enter).
    {
        let sh = app.wb.sheet_mut(0);
        for k in 0..total_rects {
            let r = k * 2 + 1;
            sh.set(r, 0, sheetcore::Cell { value: sheetcore::Value::Number(10.0), formula: None });
        }
    }
    app.doc_gen += 1;
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.doc.view.extra_sel = (1..total_rects)
        .map(|k| {
            let r = k * 2 + 1;
            (r, 0, r, 0)
        })
        .collect();
    app.doc.view.bump_extra_sel_rev();

    let mut expected_acc = selection_stats::StatsAcc::default();
    for _ in 0..total_rects {
        expected_acc.add(Some(10.0));
    }
    let expected_text = expected_acc.text(0b111111);

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(10);
    let mut got = String::new();
    while Instant::now() < deadline {
        got = app.selection_stats_label_cached(&ctx, 0b111111);
        if got == expected_text {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        got, expected_text,
        "post-fill stats for 5,869 disjoint rects must settle to exact Count=5869 and Sum=58690"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "disjoint O(K) stats calculation took too long: {:?}",
        t0.elapsed()
    );

    // Also verify HashSet dedup path when > 8 overlapping rects are selected.
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..30u32 {
            sh.set(r, 1, sheetcore::Cell { value: sheetcore::Value::Number(1.0), formula: None });
        }
    }
    app.doc_gen += 1;
    app.sel = (0, 1);
    app.sel_end = (9, 1);
    app.doc.view.extra_sel = (1..20u32).map(|start| (start, 1, start + 10, 1)).collect();
    app.doc.view.bump_extra_sel_rev();
    assert!(!app.selection_index().known_disjoint());

    let mut overlap_acc = selection_stats::StatsAcc::default();
    for _ in 0..30 {
        overlap_acc.add(Some(1.0));
    }
    let overlap_expected = overlap_acc.text(0b111111);
    let deadline2 = Instant::now() + Duration::from_secs(10);
    let mut got_overlap = String::new();
    while Instant::now() < deadline2 {
        got_overlap = app.selection_stats_label_cached(&ctx, 0b111111);
        if got_overlap == overlap_expected {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        got_overlap, overlap_expected,
        "overlapping >8 rects must deduplicate cells via HashSet without double counting"
    );
}

#[test]
fn goto_blanks_protected_sheet_edit_blocked_cache_dv_index_and_outline_covers() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("goto-blanks-prot-dv");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    let locked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: true,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.protection = Some(sheetcore::protection::SheetProtection::default());
        sh.col_styles.insert(0, unlocked_sid);
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 11_737, 0)],
            kind: sheetcore::dv::DvKind::List,
            f1: "\"Yes,No\"".into(),
            ..Default::default()
        });
        for r in 0..=10_000u32 {
            sh.row_levels.insert(r, 1);
        }
        sh.hidden_rows_user.insert_range(0, 10_000);
    }
    app.doc_gen += 1;

    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.doc.view.extra_sel = (1..5_869u32)
        .map(|k| {
            let r = k * 2 + 1;
            (r, 0, r, 0)
        })
        .collect();
    app.doc.view.bump_extra_sel_rev();

    // Protected sheet with unlocked col 0 -> not blocked; repeated calls hit predicate cache.
    assert!(!app.is_edit_blocked());
    let t_repeat = Instant::now();
    for _ in 0..200 {
        assert!(!app.is_edit_blocked());
    }
    assert!(
        t_repeat.elapsed() < Duration::from_millis(500),
        "cached is_edit_blocked repeated 200 times should be near-instant, took {:?}",
        t_repeat.elapsed()
    );

    // Lock one cell inside selection -> cache invalidates via doc_gen and reports blocked = true.
    app.wb.sheet_mut(0).set_style(7_777, 0, locked_sid);
    app.doc_gen += 1;
    assert!(app.is_edit_blocked());

    // DataValidation cached spatial index lookup.
    assert!(app.dv_find_cached(app.wb.sheet(0), 7_777, 0).is_some());
    assert!(app.dv_find_cached(app.wb.sheet(0), 7_777, 1).is_none());
    assert!(app.dv_find_cached(app.wb.sheet(0), 11_737, 0).is_some());
    assert!(app.dv_find_cached(app.wb.sheet(0), 11_738, 0).is_none());

    // Outline group HiddenIndices::covers_range O(log K) verification + grid paint sanity.
    assert!(app.wb.sheet(0).hidden_rows_user.covers_range(0, 10_000));
    assert!(!app.wb.sheet(0).hidden_rows_user.covers_range(0, 10_001));
    let _ = run_grid_only_frame(&mut app, &ctx);
}

#[test]
fn standalone_drilldown_materializes_15k_and_50k_without_previous_probe() {
    let env = crate::test_env::TestEnv::new("standalone-drilldown");
    let (small, large) = build_drilldown_xls(env.root()).unwrap();
    assert_ne!(small, large);
    for (path, sheet, row, id) in [
        (small, "Ledger15k", 15_000u32, "ORD-015000"),
        (large, "Ledger50k", 49_999, "ORD-049999"),
    ] {
        assert!(path.starts_with(env.root()));
        let (book, _) = sheetcore::xlsx::load_diag(&path).unwrap();
        assert!(sheetcore::crypto::has_magic(&path, &[0xd0, 0xcf, 0x11, 0xe0]));
        assert_eq!(book.sheets[0].name.as_str(), sheet);
        assert_eq!(book.sheets[0].get(row, 0).unwrap().value, Value::Text(id.into()));
        assert!(book.sheets[0].get(row + 1, 0).is_none());
    }
}

#[test]
fn converted_probe_cannot_reuse_a_prior_success_or_failure_by_filename() {
    let env = crate::test_env::TestEnv::new("conversion-source");
    let source = env.path("in.xlsx");
    let mut paths = Vec::new();
    for (attempt, value) in [41.0, 73.0].into_iter().enumerate() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
        sheetcore::xlsx::save_atomic(&source, &wb).unwrap();
        let run = env.path(&format!("r{attempt}"));
        std::fs::create_dir_all(&run).unwrap();
        let original = std::fs::read(&source).unwrap();
        let result = convert_probe_xlsx(&source, &run).unwrap();
        assert!(result.starts_with(&run));
        let converted = sheetcore::xlsx::load_diag(&result).unwrap().0;
        assert!(sheetcore::crypto::has_magic(&result, &[0xd0, 0xcf, 0x11, 0xe0]));
        assert_eq!(converted.sheets[0].get(0, 0).unwrap().value, Value::Number(value));
        assert_eq!(std::fs::read(&source).unwrap(), original);
        paths.push((run, result));
    }
    let (run, last) = paths.pop().unwrap();
    let mut changed = Workbook::new_blank();
    changed.sheets[0].set(0, 0, Cell { value: Value::Number(89.0), formula: None });
    sheetcore::xlsx::save_atomic(&source, &changed).unwrap();
    assert_eq!(convert_probe_xlsx(&source, &run).unwrap(), last);
    assert_eq!(sheetcore::xlsx::load(&last).unwrap().sheet(0).value(0, 0), Value::Number(89.0));
    let previous = std::fs::read(&last).unwrap();
    // The exact output name from the previous conversion still exists.
    std::fs::write(&source, b"synthetic failure").unwrap();
    assert!(convert_probe_xlsx(&source, &run).is_err());
    assert_eq!(std::fs::read(&last).unwrap(), previous);
    assert_eq!(std::fs::read(&source).unwrap(), b"synthetic failure");
    std::fs::remove_file(&source).unwrap();
    assert!(convert_probe_xlsx(&source, &run).is_err());
    assert_eq!(std::fs::read(&last).unwrap(), previous);
    let blocked = env.path("not-a-directory");
    std::fs::write(&blocked, b"keep").unwrap();
    sheetcore::xlsx::save_atomic(&source, &Workbook::new_blank()).unwrap();
    assert!(convert_probe_xlsx(&source, &blocked).is_err());
    assert_eq!(std::fs::read(&blocked).unwrap(), b"keep");
}
