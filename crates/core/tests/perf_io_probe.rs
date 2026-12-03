//! Reproducible `--release` IO profiling harness for `.xlsx` (OOXML) and `.xls` (BIFF8).
//!
//! Run with D-drive artifacts/temp:
//! ```powershell
//! $env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
//! $env:CARGO_TARGET_DIR = "D:\cellan-perf-work\target-io"
//! $env:TEMP = "D:\cellan-perf-work\temp"
//! $env:TMP = "D:\cellan-perf-work\temp"
//! cargo test --release --offline -p sheetcore --test perf_io_probe -- --ignored --nocapture --test-threads=1
//! ```

#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use sheetcore::cfb::read_biff_container_file;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::style::CellStyle;
use sheetcore::{xls_read, xls_write, xlsx};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

fn mem_mb() -> (f64, f64) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
            return (
                c.WorkingSetSize as f64 / 1_048_576.0,
                c.PeakWorkingSetSize as f64 / 1_048_576.0,
            );
        }
    }
    (0.0, 0.0)
}

fn stats_ms(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min = samples[0];
    let max = samples[samples.len() - 1];
    let med = samples[samples.len() / 2];
    (med, min, max)
}

fn out_dir() -> PathBuf {
    let dir = PathBuf::from(r"D:\cellan-perf-work\temp\io-probe");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

struct WbStats {
    sheets: usize,
    cells: usize,
    formulas: usize,
    nums: usize,
    texts: usize,
    bools: usize,
    errs: usize,
    max_row: u32,
    max_col: u32,
    styles_table: usize,
    styled_cells: usize,
    merges: usize,
    cf_blocks: usize,
    dvs: usize,
    tables: usize,
    pivots: usize,
    ext_pivots: usize,
    charts: usize,
    pictures: usize,
    textboxes: usize,
    notes: usize,
    threads: usize,
    links: usize,
    names: usize,
    store_bytes: usize,
    largest_sheet_idx: usize,
    largest_sheet_cells: usize,
}

fn collect_stats(wb: &Workbook) -> WbStats {
    let mut s = WbStats {
        sheets: wb.sheets.len(),
        cells: 0,
        formulas: 0,
        nums: 0,
        texts: 0,
        bools: 0,
        errs: 0,
        max_row: 0,
        max_col: 0,
        styles_table: wb.styles.len(),
        styled_cells: 0,
        merges: 0,
        cf_blocks: 0,
        dvs: 0,
        tables: 0,
        pivots: wb.pivots.len(),
        ext_pivots: wb.external_pivots.len(),
        charts: 0,
        pictures: 0,
        textboxes: 0,
        notes: 0,
        threads: 0,
        links: wb.links.len(),
        names: wb.names.len(),
        store_bytes: 0,
        largest_sheet_idx: 0,
        largest_sheet_cells: 0,
    };
    for (idx, sh) in wb.sheets.iter().enumerate() {
        let sc = sh.len();
        if sc > s.largest_sheet_cells {
            s.largest_sheet_cells = sc;
            s.largest_sheet_idx = idx;
        }
        s.cells += sc;
        s.styled_cells += sh.styles.len();
        s.merges += sh.merges.len();
        s.cf_blocks += sh.cf.blocks.len();
        s.dvs += sh.dv.len();
        s.tables += sh.tables.len();
        s.charts += sh.charts.len();
        s.pictures += sh.pictures.len();
        s.textboxes += sh.textboxes.len();
        s.notes += sh.notes.len();
        s.threads += sh.threads.len();
        s.store_bytes += sh.allocated_bytes();
        for (cref, cell) in sh.iter() {
            if cref.row > s.max_row {
                s.max_row = cref.row;
            }
            if cref.col > s.max_col {
                s.max_col = cref.col;
            }
            if cell.formula.is_some() {
                s.formulas += 1;
            }
            match &cell.value {
                Value::Number(_) => s.nums += 1,
                Value::Text(_) => s.texts += 1,
                Value::Bool(_) => s.bools += 1,
                Value::Error(_) => s.errs += 1,
                Value::Empty => {}
            }
        }
    }
    s
}

/// Build a detached Workbook copy with no source package/base, forcing true fresh save.
fn make_fresh_copy(src: &Workbook) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.date_system = src.date_system;
    wb.calc_manual = src.calc_manual;
    wb.calc_iterate = src.calc_iterate;
    wb.calc_max_iterations = src.calc_max_iterations;
    wb.calc_max_change = src.calc_max_change;
    wb.precision_as_displayed = src.precision_as_displayed;
    wb.styles = src.styles.clone();
    wb.names = src.names.clone();
    wb.sheets.clear();
    for sh in &src.sheets {
        let mut copy = sh.clone();
        copy.source_part = None;
        wb.sheets.push(copy);
    }
    wb
}

fn bench_xlsx_one(label: &str, path: &Path, runs: usize) {
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!("\n======================================================================");
    println!("XLSX: {} ({:.2} MB) -> {}", label, file_size as f64 / 1_048_576.0, path.display());

    // 1. Warmup load
    let (rss0, _) = mem_mb();
    let t_warm = Instant::now();
    let (wb, diag) = xlsx::load_diag(path).expect("load_diag failed");
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    let (rss1, peak1) = mem_mb();

    let st = collect_stats(&wb);
    println!(
        "  Stats: sheets={} cells={} (num={} txt={} bool={} err={} formulas={}) max=({}x{})",
        st.sheets, st.cells, st.nums, st.texts, st.bools, st.errs, st.formulas,
        st.max_row + 1, st.max_col + 1
    );
    println!(
        "  Meta : styles={} styled_cells={} merges={} cf={} dv={} tables={} pivots={}+{}ext charts={} pics={} tb={} notes={} threads={} links={} names={}",
        st.styles_table, st.styled_cells, st.merges, st.cf_blocks, st.dvs, st.tables,
        st.pivots, st.ext_pivots, st.charts, st.pictures, st.textboxes, st.notes, st.threads,
        st.links, st.names
    );
    println!(
        "  Mem  : store_alloc={:.1} MB | rss {:.1}->{:.1} MB (peak {:.1} MB) | load_incomplete={} problems={}",
        st.store_bytes as f64 / 1_048_576.0, rss0, rss1, peak1, wb.load_incomplete, diag.problems.len()
    );
    if !diag.problems.is_empty() {
        for p in diag.problems.iter().take(3) {
            println!("    diag: fatal={} part={} what={} detail={}", p.fatal, p.part, p.what, p.detail);
        }
    }
    println!(
        "  Largest sheet: [{}] '{}' cells={}",
        st.largest_sheet_idx, wb.sheets[st.largest_sheet_idx].name, st.largest_sheet_cells
    );

    // 2. Warm load runs
    let mut load_samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let (w, _) = xlsx::load_diag(path).expect("load_diag run failed");
        load_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        drop(w);
    }
    let (l_med, l_min, l_max) = stats_ms(load_samples);
    println!("  LOAD (xlsx::load_diag)       : warmup={:.1} ms | med={:.1} ms (min={:.1}, max={:.1})", warm_ms, l_med, l_min, l_max);

    let dir = out_dir();
    let slug = label.replace(['/', '\\', ' ', '(', ')'], "_");

    // 3a. Save-As Unmodified (bypass/copy + verify + retain)
    let out_unmod = dir.join(format!("{slug}_unmod.xlsx"));
    let mut s_unmod = Vec::with_capacity(runs);
    let mut unmod_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_unmod);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_unmod, &wb) {
            Ok(r) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_unmod.push(ms);
                } else {
                    unmod_bytes = std::fs::metadata(&out_unmod).map(|m| m.len()).unwrap_or(0);
                    let _ = r.used_cell_delta;
                }
            }
            Err(e) => {
                println!("  SAVE Unmodified (bypass)     : ERROR ({e:#})");
                s_unmod.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_unmod);
    if !s_unmod.is_empty() {
        let (u_med, u_min, u_max) = stats_ms(s_unmod);
        println!("  SAVE Unmodified (bypass)     : med={:.1} ms (min={:.1}, max={:.1}) | out={:.2} MB", u_med, u_min, u_max, unmod_bytes as f64 / 1_048_576.0);
    }

    // 3b. Save Delta (1-cell edit on largest sheet)
    let mut wb_delta = wb.clone();
    wb_delta.sheets[st.largest_sheet_idx].set(
        0,
        0,
        Cell {
            value: Value::Number(123456.789),
            formula: None,
        },
    );
    let out_delta = dir.join(format!("{slug}_delta.xlsx"));
    let mut s_delta = Vec::with_capacity(runs);
    let mut delta_used = false;
    let mut delta_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_delta);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_delta, &wb_delta) {
            Ok(r) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_delta.push(ms);
                } else {
                    delta_used = r.used_cell_delta;
                    delta_bytes = std::fs::metadata(&out_delta).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE Delta (1-cell edit)     : ERROR ({e:#})");
                s_delta.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_delta);
    if !s_delta.is_empty() {
        let (d_med, d_min, d_max) = stats_ms(s_delta);
        println!(
            "  SAVE Delta (1-cell edit)     : med={:.1} ms (min={:.1}, max={:.1}) | delta={} | out={:.2} MB",
            d_med, d_min, d_max, delta_used, delta_bytes as f64 / 1_048_576.0
        );
    }

    // 3c. Save Rebuild 1 Sheet (largest sheet forced through fresh::rebuild_from_base)
    let mut wb_reb1 = wb_delta.clone();
    wb_reb1.sheets[st.largest_sheet_idx].merges_dirty = true;
    let out_reb1 = dir.join(format!("{slug}_rebuild1.xlsx"));
    let mut s_reb1 = Vec::with_capacity(runs);
    let mut reb1_delta = false;
    let mut reb1_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_reb1);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_reb1, &wb_reb1) {
            Ok(r) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_reb1.push(ms);
                } else {
                    reb1_delta = r.used_cell_delta;
                    reb1_bytes = std::fs::metadata(&out_reb1).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE Rebuild (largest sheet) : ERROR ({e:#})");
                s_reb1.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_reb1);
    if !s_reb1.is_empty() {
        let (r1_med, r1_min, r1_max) = stats_ms(s_reb1);
        println!(
            "  SAVE Rebuild (largest sheet) : med={:.1} ms (min={:.1}, max={:.1}) | delta={} | out={:.2} MB",
            r1_med, r1_min, r1_max, reb1_delta, reb1_bytes as f64 / 1_048_576.0
        );
    }

    // 3d. Save Merges-Dirty All Sheets (exercises prefixed <x:worksheet> streaming delta!)
    let mut wb_reball = wb.clone();
    for sh in &mut wb_reball.sheets {
        sh.merges_dirty = true;
        sh.edited = true;
    }
    let out_reball = dir.join(format!("{slug}_rebuild_all.xlsx"));
    let mut s_reball = Vec::with_capacity(runs);
    let mut reball_delta = false;
    let mut reball_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_reball);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_reball, &wb_reball) {
            Ok(r) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_reball.push(ms);
                } else {
                    reball_delta = r.used_cell_delta;
                    reball_bytes = std::fs::metadata(&out_reball).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE Merges-All (delta/reb)  : ERROR ({e:#})");
                s_reball.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_reball);
    if !s_reball.is_empty() {
        let (ra_med, ra_min, ra_max) = stats_ms(s_reball);
        println!(
            "  SAVE Merges-All (delta/reb)  : med={:.1} ms (min={:.1}, max={:.1}) | delta={} | out={:.2} MB",
            ra_med, ra_min, ra_max, reball_delta, reball_bytes as f64 / 1_048_576.0
        );
    }

    // 3d2. Save TRUE Rebuild All Sheets (forces Bucket-3 fresh::rebuild_from_base via date_system flip + merges_dirty)
    let mut wb_truereb = wb.clone();
    wb_truereb.date_system = if wb_truereb.date_system.is_1904() {
        sheetcore::model::DateSystem::D1900
    } else {
        sheetcore::model::DateSystem::D1904
    };
    for sh in &mut wb_truereb.sheets {
        sh.merges_dirty = true;
        sh.edited = true;
    }
    let out_truereb = dir.join(format!("{slug}_true_rebuild_all.xlsx"));
    let mut s_truereb = Vec::with_capacity(runs);
    let mut truereb_delta = false;
    let mut truereb_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_truereb);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_truereb, &wb_truereb) {
            Ok(r) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_truereb.push(ms);
                } else {
                    truereb_delta = r.used_cell_delta;
                    truereb_bytes = std::fs::metadata(&out_truereb).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE TRUE Rebuild (ALL sh)   : ERROR ({e:#})");
                s_truereb.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_truereb);
    if !s_truereb.is_empty() {
        let (tr_med, tr_min, tr_max) = stats_ms(s_truereb);
        println!(
            "  SAVE TRUE Rebuild (ALL sh)   : med={:.1} ms (min={:.1}, max={:.1}) | delta={} | out={:.2} MB",
            tr_med, tr_min, tr_max, truereb_delta, truereb_bytes as f64 / 1_048_576.0
        );
    }

    // 3e. Save Fresh (from scratch without base package)
    let out_fresh = dir.join(format!("{slug}_fresh.xlsx"));
    let mut s_fresh = Vec::with_capacity(runs);
    let mut fresh_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_fresh);
        let wb_fresh = make_fresh_copy(&wb);
        let t = Instant::now();
        match xlsx::save_atomic_with_receipt(&out_fresh, &wb_fresh) {
            Ok(_) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    s_fresh.push(ms);
                } else {
                    fresh_bytes = std::fs::metadata(&out_fresh).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE Fresh (from scratch)    : ERROR ({e:#})");
                s_fresh.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_fresh);
    if !s_fresh.is_empty() {
        let (f_med, f_min, f_max) = stats_ms(s_fresh);
        let (rss2, peak2) = mem_mb();
        println!(
            "  SAVE Fresh (from scratch)    : med={:.1} ms (min={:.1}, max={:.1}) | out={:.2} MB | rss={:.1}MB peak={:.1}MB",
            f_med, f_min, f_max, fresh_bytes as f64 / 1_048_576.0, rss2, peak2
        );
    }
}

#[test]
#[ignore]
fn perf_io_xlsx_corpus() {
    let corpus: &[(&str, &str, usize)] = &[
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx", 3),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx", 3),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx", 3),
        ("绩效大表-5月(1).xlsx", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx", 3),
        (
            "Excel_reference.xlsx",
            r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx",
            3,
        ),
        (
            "04_CELLAN_formula_diagnostics_6c645ee.xlsx",
            r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\04_CELLAN_formula_diagnostics_6c645ee.xlsx",
            3,
        ),
    ];
    for &(label, p, runs) in corpus {
        bench_xlsx_one(label, Path::new(p), runs);
    }
}

/// Extract a BIFF8-safe workbook (max 65,536 rows x 256 cols) from an XLSX workbook.
fn clip_for_biff8(src: &Workbook, max_rows: u32, max_cols: u32, sheet_indices: Option<&[usize]>) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.date_system = src.date_system;
    wb.styles = src.styles.clone();
    wb.sheets.clear();
    let indices: Vec<usize> = match sheet_indices {
        Some(list) => list.to_vec(),
        None => (0..src.sheets.len()).collect(),
    };
    for idx in indices {
        let Some(sh) = src.sheets.get(idx) else { continue };
        let mut dst = Sheet::new(sh.name.clone());
        dst.loading = true;
        for (cref, cell) in sh.iter() {
            if cref.row < max_rows && cref.col < max_cols {
                let mut c = cell.into_owned();
                // Skip very long formulas or dynamic array functions that BIFF8 writer might warn on?
                // Keep all cells & formulas as-is to test realistic BIFF8 behavior!
                if let Value::Text(ref t) = c.value {
                    if t.len() > 32767 {
                        let truncated: String = t.chars().take(16000).collect();
                        c.value = Value::Text(truncated.into());
                    }
                }
                dst.set(cref.row, cref.col, c);
            }
        }
        for (cref, &sid) in sh.styles.iter() {
            if cref.row < max_rows && cref.col < max_cols && sid != 0 {
                dst.set_style_loaded(cref.row, cref.col, sid);
            }
        }
        for &(r1, c1, r2, c2) in sh.merges.iter() {
            if r2 < max_rows && c2 < max_cols {
                dst.merges.push((r1, c1, r2, c2));
            }
        }
        for (cref, note) in sh.notes.iter() {
            if cref.row < max_rows && cref.col < max_cols {
                dst.notes.insert(*cref, note.clone());
            }
        }
        dst.loading = false;
        dst.edited = false;
        wb.sheets.push(dst);
    }
    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new("Sheet1"));
    }
    wb
}

fn build_synthetic_biff8_formula_wb(rows: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    let mut styles = Vec::new();
    for i in 0..24u8 {
        let sid = wb.styles.intern(CellStyle {
            bold: i % 3 == 0,
            italic: i % 5 == 0,
            size: 10.0 + (i % 4) as f32,
            color: [i.wrapping_mul(17), 30, 60],
            fill: if i % 2 == 0 { Some([240, 245, 250u8.saturating_sub(i * 3)]) } else { None },
            format: match i % 4 {
                0 => String::new(),
                1 => "#,##0.00".into(),
                2 => "0.0%".into(),
                _ => "yyyy-mm-dd".into(),
            },
            ..Default::default()
        });
        styles.push(sid);
    }
    let sh = &mut wb.sheets[0];
    sh.name = "Ledger20K".into();
    sh.loading = true;
    let depts = ["华东销售部", "华北运营部", "华南技术中心", "西南财务部", "总部职能", "海外事业部"];
    let cats = ["差旅费", "办公用品", "研发投入", "市场推广", "云服务费", "人力成本", "培训费", "设备折旧"];
    for c in 0..10u32 {
        sh.set(0, c, Cell { value: Value::Text(format!("Col_{c}").into()), formula: None });
        sh.set_style_loaded(0, c, styles[0]);
    }
    for r in 1..=rows {
        let er = r + 1;
        sh.set(r, 0, Cell { value: Value::Text(format!("TX-{r:06}").into()), formula: None });
        sh.set(r, 1, Cell { value: Value::Text(depts[(r as usize) % depts.len()].into()), formula: None });
        sh.set(r, 2, Cell { value: Value::Text(cats[(r as usize) % cats.len()].into()), formula: None });
        sh.set(r, 3, Cell { value: Value::Number(45000.0 + (r % 365) as f64), formula: None });
        sh.set(r, 4, Cell { value: Value::Number((r % 1000) as f64 * 1.25), formula: None });
        sh.set(r, 5, Cell { value: Value::Number(((r * 7) % 500) as f64 * 0.5), formula: None });
        sh.set(r, 6, Cell { value: Value::Number(((r % 1000) as f64 * 1.25) + (((r * 7) % 500) as f64 * 0.5)), formula: Some(Arc::from(format!("=E{er}+F{er}"))) });
        sh.set(r, 7, Cell { value: Value::Number(0.13), formula: Some(Arc::from(format!("=ROUND(G{er}*0.13,2)"))) });
        sh.set(r, 8, Cell { value: Value::Text("OK".into()), formula: Some(Arc::from(format!("=IF(G{er}>500,\"HIGH\",\"LOW\")"))) });
        sh.set(r, 9, Cell { value: Value::Number(100.0), formula: Some(Arc::from(format!("=SUM(E{er}:H{er})"))) });
        let base_s = (r as usize) % styles.len();
        for c in 0..10u32 {
            sh.set_style_loaded(r, c, styles[(base_s + c as usize) % styles.len()]);
        }
    }
    sh.loading = false;
    wb
}

fn bench_xls_file(label: &str, path: &Path, runs: usize) {
    let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!("\n----------------------------------------------------------------------");
    println!("XLS (BIFF8): {} ({:.1} KB) -> {}", label, file_size as f64 / 1024.0, path.display());

    // 1. Warmup + measure full xlsx::load_diag
    let (wb, diag) = match xlsx::load_diag(path) {
        Ok(r) => r,
        Err(e) => {
            println!("  LOAD xlsx::load_diag         : SKIPPED ({e:#})");
            return;
        }
    };
    let st = collect_stats(&wb);
    println!(
        "  Stats: sheets={} cells={} (num={} txt={} formulas={}) styles={} styled={} merges={} notes={} load_incomplete={} probs={}",
        st.sheets, st.cells, st.nums, st.texts, st.formulas, st.styles_table, st.styled_cells,
        st.merges, st.notes, wb.load_incomplete, diag.problems.len()
    );

    let mut load_full = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        let (w, _) = xlsx::load_diag(path).expect("xls load_diag run failed");
        load_full.push(t.elapsed().as_secs_f64() * 1000.0);
        drop(w);
    }
    let (lf_med, lf_min, lf_max) = stats_ms(load_full);

    // 2. Breakdown: CFB container read vs preflight vs load_biff_fast_stream
    let mut cfb_samples = Vec::with_capacity(runs);
    let mut preflight_samples = Vec::with_capacity(runs);
    let mut parse_samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let container = read_biff_container_file(path, true);
        let t1 = Instant::now();
        if let Some(c) = container {
            let _pf = xls_read::preflight_biff_stream(&c.stream);
            let t2 = Instant::now();
            let _res = xls_read::load_biff_fast_stream(path, &c.stream, c.has_vba, None);
            let t3 = Instant::now();
            cfb_samples.push((t1 - t0).as_secs_f64() * 1000.0);
            preflight_samples.push((t2 - t1).as_secs_f64() * 1000.0);
            parse_samples.push((t3 - t2).as_secs_f64() * 1000.0);
        }
    }
    println!(
        "  LOAD xlsx::load_diag         : med={:.2} ms (min={:.2}, max={:.2})",
        lf_med, lf_min, lf_max
    );
    if !cfb_samples.is_empty() {
        let (c_med, _, _) = stats_ms(cfb_samples);
        let (p_med, _, _) = stats_ms(preflight_samples);
        let (b_med, _, _) = stats_ms(parse_samples);
        println!(
            "    sub-stages                 : cfb_read={:.2} ms | preflight={:.2} ms | fast_stream_parse={:.2} ms | overhead(digest+retain+meta)={:.2} ms",
            c_med, p_med, b_med, (lf_med - c_med - p_med - b_med).max(0.0)
        );
    }

    // 3. Pure BIFF8 write payload (bypassing save_atomic verification/retain via non-.xls extension)
    let dir = out_dir().join("xls-out");
    std::fs::create_dir_all(&dir).unwrap();
    let slug = label.replace(['/', '\\', ' ', '(', ')'], "_");
    let out_direct = dir.join(format!("{slug}_direct.biff8"));
    let mut w_direct = Vec::with_capacity(runs);
    let mut direct_bytes = 0u64;
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_direct);
        let wb_clean = make_fresh_copy(&wb);
        let t = Instant::now();
        match xls_write::write(&out_direct, &wb_clean) {
            Ok(()) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if i > 0 {
                    w_direct.push(ms);
                } else {
                    direct_bytes = std::fs::metadata(&out_direct).map(|m| m.len()).unwrap_or(0);
                }
            }
            Err(e) => {
                println!("  SAVE xls_write payload       : SKIPPED ({e:#})");
                w_direct.clear();
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&out_direct);
    let mut wd_med = 0.0;
    if !w_direct.is_empty() {
        let (med, wd_min, wd_max) = stats_ms(w_direct);
        wd_med = med;
        println!(
            "  SAVE xls_write payload       : med={:.2} ms (min={:.2}, max={:.2}) | out={:.1} KB",
            wd_med, wd_min, wd_max, direct_bytes as f64 / 1024.0
        );
    }

    // 4. Full xlsx::save_atomic (.xls extension: includes staging, validation, digest, retain, sync, rename)
    let out_atomic = dir.join(format!("{slug}_atomic.xls"));
    let mut w_atomic = Vec::with_capacity(runs);
    for i in 0..=runs {
        let _ = std::fs::remove_file(&out_atomic);
        let wb_clean = make_fresh_copy(&wb);
        let t = Instant::now();
        if let Err(e) = xlsx::save_atomic(&out_atomic, &wb_clean) {
            println!("  SAVE xlsx::save_atomic(.xls) : SKIPPED ({e:#})");
            w_atomic.clear();
            break;
        }
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        if i > 0 {
            w_atomic.push(ms);
        }
    }
    let _ = std::fs::remove_file(&out_atomic);
    if !w_atomic.is_empty() {
        let (wa_med, wa_min, wa_max) = stats_ms(w_atomic);
        println!(
            "  SAVE xlsx::save_atomic(.xls) : med={:.2} ms (min={:.2}, max={:.2}) | verify+retain+sync overhead={:.2} ms",
            wa_med, wa_min, wa_max, (wa_med - wd_med).max(0.0)
        );
    }
}

#[test]
#[ignore]
fn perf_io_xls_biff8() {
    // Part A: Real .xls fixtures
    let fixtures = [
        ("real_excel.xls", fixture("real_excel.xls")),
        ("office-compat/real.xls", fixture("office-compat/real.xls")),
        ("office-compat/metadata.xls", fixture("office-compat/metadata.xls")),
        ("office-compat/gb2312-val.xls", fixture("office-compat/gb2312-double-underline-validation.xls")),
        ("office-compat/gb2312-val-cf.xls", fixture("office-compat/gb2312-double-underline-validation-cf.xls")),
        ("qa01/formats/features.xls", fixture("qa01/formats/features.xls")),
    ];
    for (label, p) in &fixtures {
        if p.exists() {
            bench_xls_file(label, p, 10);
        }
    }

    // Part B: Generate realistic scaled .xls files on D:\cellan-perf-work\temp\io-probe\scaled\
    let scaled_dir = out_dir().join("scaled");
    std::fs::create_dir_all(&scaled_dir).unwrap();

    // B1: 50,000 rows from 03_data_pivots.xlsx largest sheet
    let p_03 = Path::new(r"D:\CELLAN-acceptance\03_data_pivots.xlsx");
    if p_03.exists() {
        let (wb03, _) = xlsx::load_diag(p_03).expect("load 03_data_pivots");
        let st03 = collect_stats(&wb03);
        let mut clipped = clip_for_biff8(&wb03, 50_000, 256, Some(&[st03.largest_sheet_idx]));
        let scaled_50k = scaled_dir.join("scaled_03_pivots_50k.xls");
        if let Err(e) = xls_write::write(&scaled_50k, &clipped) {
            println!("  [gen] scaled_03_pivots_50k.xls retrying without unsupported formulas: {e:#}");
            for sh in &mut clipped.sheets {
                let fixes: Vec<_> = sh.iter().filter(|(_, c)| c.formula.is_some()).map(|(k, c)| (k, c.value.clone())).collect();
                for (k, v) in fixes {
                    sh.set(k.row, k.col, Cell { value: v, formula: None });
                }
            }
            xls_write::write(&scaled_50k, &clipped).expect("write scaled_50k.xls");
        }
        drop(clipped);
        drop(wb03);
        bench_xls_file("scaled_03_pivots_50k.xls", &scaled_50k, 3);
    }

    // B2: 绩效大表-5月(1).xlsx converted to .xls (all sheets clipped to BIFF8 limits)
    let p_jx = Path::new(r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx");
    if p_jx.exists() {
        let (wbjx, _) = xlsx::load_diag(p_jx).expect("load 绩效大表");
        let mut clipped = clip_for_biff8(&wbjx, 65_536, 256, None);
        let scaled_jx = scaled_dir.join("scaled_jixiao_dense.xls");
        if let Err(e) = xls_write::write(&scaled_jx, &clipped) {
            println!("  [gen] scaled_jixiao_dense.xls retrying without unsupported formulas: {e:#}");
            for sh in &mut clipped.sheets {
                let fixes: Vec<_> = sh.iter().filter(|(_, c)| c.formula.is_some()).map(|(k, c)| (k, c.value.clone())).collect();
                for (k, v) in fixes {
                    sh.set(k.row, k.col, Cell { value: v, formula: None });
                }
            }
            xls_write::write(&scaled_jx, &clipped).expect("write scaled_jixiao_dense.xls");
        }
        drop(clipped);
        drop(wbjx);
        bench_xls_file("scaled_jixiao_dense.xls", &scaled_jx, 3);
    }

    // B3: 01_formula_engine.xlsx clipped to BIFF8 limits (strip only BIFF-incompatible formulas if needed)
    let p_01 = Path::new(r"D:\CELLAN-acceptance\01_formula_engine.xlsx");
    if p_01.exists() {
        let (wb01, _) = xlsx::load_diag(p_01).expect("load 01_formula_engine");
        let mut clipped = clip_for_biff8(&wb01, 65_536, 256, None);
        let scaled_01 = scaled_dir.join("scaled_01_formulas.xls");
        if let Err(e) = xls_write::write(&scaled_01, &clipped) {
            println!("  [gen] scaled_01_formulas.xls retrying with classic BIFF8-compatible formulas only: {e:#}");
            for sh in &mut clipped.sheets {
                let fixes: Vec<_> = sh.iter().filter(|(_, c)| c.formula.is_some()).map(|(k, c)| (k, c.value.clone())).collect();
                for (k, v) in fixes {
                    sh.set(k.row, k.col, Cell { value: v, formula: None });
                }
            }
            xls_write::write(&scaled_01, &clipped).expect("write scaled_01_formulas.xls");
        }
        drop(clipped);
        drop(wb01);
        bench_xls_file("scaled_01_formulas.xls", &scaled_01, 3);
    }

    // B4: Synthetic 25,000-row x 10-col BIFF8 workbook with 100k formulas, 24 styles, shared strings
    let wb_synth = build_synthetic_biff8_formula_wb(25_000);
    let scaled_synth = scaled_dir.join("scaled_synth_25k_formulas.xls");
    xls_write::write(&scaled_synth, &wb_synth).expect("write scaled_synth_25k_formulas.xls");
    drop(wb_synth);
    bench_xls_file("scaled_synth_25k_formulas.xls", &scaled_synth, 3);
}

#[test]
#[ignore]
fn perf_io_breakdown() {
    let corpus: &[(&str, &str)] = &[
        ("01_formula_engine.xlsx", r"D:\CELLAN-acceptance\01_formula_engine.xlsx"),
        ("02_rendering_layout.xlsx", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"),
        ("03_data_pivots.xlsx", r"D:\CELLAN-acceptance\03_data_pivots.xlsx"),
        ("绩效大表-5月(1).xlsx", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx"),
        (
            "Excel_reference.xlsx",
            r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx",
        ),
        (
            "04_CELLAN_formula_diagnostics_6c645ee.xlsx",
            r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\04_CELLAN_formula_diagnostics_6c645ee.xlsx",
        ),
    ];
    let dir = out_dir().join("breakdown");
    std::fs::create_dir_all(&dir).unwrap();

    for &(label, p) in corpus {
        let path = Path::new(p);
        let slug = label.replace(['/', '\\', ' ', '(', ')'], "_");
        eprintln!("\n#################### BREAKDOWN XLSX: {label} ####################");
        // Warmup once first (ignore first-touch OS page cache coldness)
        let (wb0, _) = xlsx::load_diag(path).unwrap();
        drop(wb0);

        eprintln!("--- [1] LOAD ---");
        let (wb, _) = xlsx::load_diag(path).unwrap();
        let st = collect_stats(&wb);

        eprintln!("--- [2] SAVE Unmodified (bypass) ---");
        let f_unmod = dir.join(format!("{slug}_u.xlsx"));
        let _ = std::fs::remove_file(&f_unmod);
        let _ = xlsx::save_atomic_with_receipt(&f_unmod, &wb);
        let _ = std::fs::remove_file(&f_unmod);

        eprintln!("--- [3] SAVE Delta (1-cell edit on largest sheet) ---");
        let mut wb_delta = wb.clone();
        wb_delta.sheets[st.largest_sheet_idx].set(
            0,
            0,
            Cell {
                value: Value::Number(123456.789),
                formula: None,
            },
        );
        let f_delta = dir.join(format!("{slug}_d.xlsx"));
        let _ = std::fs::remove_file(&f_delta);
        let _ = xlsx::save_atomic_with_receipt(&f_delta, &wb_delta);
        let _ = std::fs::remove_file(&f_delta);

        eprintln!("--- [4] SAVE Rebuild (largest sheet merges_dirty) ---");
        let mut wb_reb1 = wb_delta.clone();
        wb_reb1.sheets[st.largest_sheet_idx].merges_dirty = true;
        let f_reb1 = dir.join(format!("{slug}_r1.xlsx"));
        let _ = std::fs::remove_file(&f_reb1);
        let _ = xlsx::save_atomic_with_receipt(&f_reb1, &wb_reb1);
        let _ = std::fs::remove_file(&f_reb1);

        eprintln!("--- [5] SAVE Rebuild (ALL sheets merges_dirty) ---");
        let mut wb_reball = wb.clone();
        for sh in &mut wb_reball.sheets {
            sh.merges_dirty = true;
            sh.edited = true;
        }
        let f_reball = dir.join(format!("{slug}_ra.xlsx"));
        let _ = std::fs::remove_file(&f_reball);
        if let Err(e) = xlsx::save_atomic_with_receipt(&f_reball, &wb_reball) {
            eprintln!("  ERROR: {e:#}");
        }
        let _ = std::fs::remove_file(&f_reball);

        eprintln!("--- [6] SAVE Fresh (from scratch) ---");
        let wb_fresh = make_fresh_copy(&wb);
        let f_fresh = dir.join(format!("{slug}_f.xlsx"));
        let _ = std::fs::remove_file(&f_fresh);
        let _ = xlsx::save_atomic_with_receipt(&f_fresh, &wb_fresh);
        let _ = std::fs::remove_file(&f_fresh);
    }

    // Scaled XLS breakdowns (files already generated in temp\io-probe\scaled\)
    let scaled_dir = out_dir().join("scaled");
    for name in [
        "scaled_03_pivots_50k.xls",
        "scaled_jixiao_dense.xls",
        "scaled_01_formulas.xls",
        "scaled_synth_25k_formulas.xls",
    ] {
        let p = scaled_dir.join(name);
        if !p.exists() {
            continue;
        }
        eprintln!("\n#################### BREAKDOWN XLS: {name} ####################");
        let (wb0, _) = xlsx::load_diag(&p).unwrap();
        drop(wb0);

        eprintln!("--- [1] BIFF LOAD ---");
        let (wb, _) = xlsx::load_diag(&p).unwrap();

        eprintln!("--- [2] BIFF SAVE payload (.biff8) ---");
        let f_raw = dir.join(format!("{name}.biff8"));
        let _ = std::fs::remove_file(&f_raw);
        let wb_c1 = make_fresh_copy(&wb);
        let _ = xls_write::write(&f_raw, &wb_c1);
        let _ = std::fs::remove_file(&f_raw);

        eprintln!("--- [3] BIFF SAVE atomic (.xls) ---");
        let f_xls = dir.join(format!("{name}.out.xls"));
        let _ = std::fs::remove_file(&f_xls);
        let wb_c2 = make_fresh_copy(&wb);
        let _ = xlsx::save_atomic(&f_xls, &wb_c2);
        let _ = std::fs::remove_file(&f_xls);
    }
}
