#![cfg(test)]

//! Offline business workloads. Ordinary tests use small but real fixtures. The
//! PowerShell driver runs each full workload in its own process for peak metrics.
//! No model, network, UI polling, or fabricated inference timings are involved.

use crate::SheetApp;
use crate::ai_sandbox::{
    MountSpec, OutputDirSpec, SandboxCancel, SandboxConfig, SandboxLimits, SandboxProgress,
    SandboxSession, host_ops::WorkbookBridge, mount_specs_from_paths,
};
use crate::test_env::TestEnv;
use eframe::egui;
use serde_json::{Value as Json, json};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::xlsx;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

fn full() -> bool {
    std::env::var("CELLAN_AGENT_BUSINESS_BENCH").as_deref() == Ok("full")
}

fn put(wb: &mut Workbook, row: u32, col: u32, value: Value) {
    wb.sheets[0].set(
        row,
        col,
        Cell {
            value,
            formula: None,
        },
    );
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

#[cfg(windows)]
fn host_peak_working_set() -> Option<usize> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // PROCESS_MEMORY_COUNTERS (psapi.h). The app does not enable the optional
    // ProcessStatus feature. Keep this benchmark-only query out of production.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        other_size_t_fields: [usize; 7],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut Counters, size: u32) -> i32;
    }
    let size = std::mem::size_of::<Counters>() as u32;
    let mut counters = Counters {
        cb: size,
        ..Default::default()
    };
    // SAFETY: Current process pseudo-handle and a writable buffer of the
    // exact size expected by K32GetProcessMemoryInfo for this architecture.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.peak_working_set_size)
}

#[cfg(not(windows))]
fn host_peak_working_set() -> Option<usize> {
    None
}

#[derive(Default)]
struct Counts {
    scripts: usize,
    host_calls: usize,
    os_calls: usize,
    host_ms: u64,
    sandbox_ms: u64,
    worker_peak: Option<usize>,
    cells_written: usize,
    images_inserted: usize,
    files_exported: usize,
    verified_scripts: usize,
}

struct Bench {
    name: &'static str,
    shape: Json,
    setup_ms: f64,
    started: Instant,
    session: SandboxSession,
    app: Box<SheetApp>,
    mounts: Vec<MountSpec>,
    output: PathBuf,
    counts: Counts,
    // Drop the worker and workbook before releasing the isolated profile.
    env: TestEnv,
}

impl Bench {
    fn new(name: &'static str, shape: Json, seed: impl FnOnce(&Path, &mut Workbook)) -> Self {
        let env = TestEnv::new(name);
        let setup = Instant::now();
        let input = env.path("input");
        let output = env.path("output");
        fs::create_dir(&input).unwrap();
        fs::create_dir(&output).unwrap();
        let mut wb = Workbook::new_blank();
        seed(&input, &mut wb);
        let source = env.path("source.xlsx");
        xlsx::save_atomic(&source, &wb).unwrap();
        drop(wb);
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb = xlsx::load(&source).unwrap();
        let mounts = mount_specs_from_paths(&[input]);
        let setup_ms = ms(setup);
        let started = Instant::now();
        let session = SandboxSession::spawn(
            mounts.clone(),
            SandboxLimits::default().max_process_memory_bytes,
        )
        .unwrap();
        Self {
            name,
            shape,
            setup_ms,
            started,
            session,
            app,
            mounts,
            output,
            counts: Counts::default(),
            env,
        }
    }

    fn run(&mut self, code: impl Into<String>) -> Json {
        let progress = Arc::new(SandboxProgress::new());
        let cancel = SandboxCancel::new();
        let mut cfg = SandboxConfig::new(code);
        cfg.input_mounts = self.mounts.clone();
        cfg.output_dir = Some(OutputDirSpec::new(self.output.clone()));
        cfg.progress = Some(progress.clone());
        let mut bridge =
            WorkbookBridge::from_app(&self.app, &cfg.input_mounts, cfg.output_dir.clone())
                .unwrap()
                .with_progress(progress)
                .with_cancel(cancel.clone());
        let result = self.session.exec(&cfg, &mut bridge, &cancel).unwrap();
        let stats = result.stats;
        assert_ne!(stats.worker_pid.unwrap(), std::process::id());
        let counts = &mut self.counts;
        if let Some(check) = bridge.file_verification() {
            assert_eq!(check["matched"], true, "{check}");
            assert_eq!(check["stale"], false, "{check}");
            counts.verified_scripts += 1;
        }
        let receipt = bridge.into_patch().commit_to_app(&mut self.app).unwrap();
        assert!(receipt.pending_room_tx.is_none());
        counts.scripts += 1;
        counts.host_calls += stats.host_calls;
        counts.os_calls += stats.os_calls;
        counts.host_ms += stats.host_elapsed_ms;
        counts.sandbox_ms += stats.elapsed_ms;
        counts.worker_peak = counts.worker_peak.max(stats.peak_process_memory_bytes);
        counts.cells_written += receipt.stats.cells_written;
        counts.images_inserted += receipt.stats.images_inserted;
        counts.files_exported += receipt.exported_files.len();
        result.value
    }

    fn finish(self, expected: u32, verify: impl FnOnce(&Workbook, &TestEnv) -> u32) {
        let c = &self.counts;
        let result = self.env.path("result.xlsx");
        // The split workload already persisted its final files through the host.
        let save = c.files_exported == 0;
        if save {
            xlsx::save_atomic(&result, &self.app.wb).unwrap();
        }
        let execution_ms = ms(self.started);
        let host_peak = host_peak_working_set();
        let validation = Instant::now();
        let correct = if save {
            verify(&xlsx::load(&result).unwrap(), &self.env)
        } else {
            verify(&self.app.wb, &self.env)
        };
        let validation_ms = ms(validation);
        let report = json!({
            "case": self.name, "scale": if full() { "full" } else { "smoke" },
            "fixtures": self.shape, "mode": "offline_fixed_python", "model_calls": 0,
            "setup_ms": self.setup_ms, "execution_ms": execution_ms, "validation_ms": validation_ms,
            "sandbox_ms": c.sandbox_ms, "host_callback_ms": c.host_ms,
            "host_peak_working_set_bytes": host_peak, "worker_job_peak_commit_bytes": c.worker_peak,
            "scripts": c.scripts, "host_calls": c.host_calls, "os_calls": c.os_calls,
            "cells_written": c.cells_written, "images_inserted": c.images_inserted,
            "files_exported": c.files_exported, "verified_scripts": c.verified_scripts,
            "checks_total": expected, "checks_correct": correct,
            "accuracy": f64::from(correct) / f64::from(expected),
        });
        println!("AGENT_BUSINESS_JSON {report}");
        assert_eq!(correct, expected, "persisted business output mismatch");
    }
}

#[test]
fn photos_by_id() {
    let n: u32 = if full() { 1000 } else { 8 };
    // A permutation for both fixture sizes. Matching the sorted directory by
    // row instead of joining by SKU must fail the byte-for-byte check.
    let sku = |row: u32| format!("sku-{:05}", (row * 37 + 3) % n);
    let mut bench = Bench::new(
        "photos_by_id",
        json!({"png_files":n, "pixels":[160,96], "sku_rows":n, "batch_size":100}),
        |input, wb| {
            for row in 0..n {
                let img = image::RgbaImage::from_fn(160, 96, |x, y| {
                    image::Rgba([(x + row) as u8, (y + row / 256) as u8, (x ^ y) as u8, 255])
                });
                img.save(input.join(format!("sku-{row:05}.png"))).unwrap();
                put(wb, row, 0, Value::Text(sku(row).into()));
            }
        },
    );
    let batches = bench
        .run(format!(
            r#"
page = list_files_page('/input', exts=['png'])
assert not page['truncated']
by_id = {{entry['stem']:entry['path'] for entry in page['entries']}}
keys = wb_read_range('A1:A{n}')['values']
paths = [by_id[row[0]] for row in keys]
plan = plan_image_batches(paths, batch_size=100)['batches']
len(plan)
"#
        ))
        .as_u64()
        .unwrap();
    for index in 0..batches {
        bench.run(format!(
            r#"
batch = plan[{index}]
first, end = batch['start'], batch['end']
items = [{{'row': i + 1, 'col': 2, 'path': paths[i]}} for i in range(first, end)]
wb_insert_images(items, fit='embed')
verify_files(paths[first:end])
"#
        ));
    }
    assert_eq!(bench.counts.verified_scripts as u64, batches);
    assert_eq!(bench.counts.images_inserted, n as usize);
    bench.finish(n, |wb, env| {
        let sheet = wb.sheet(0);
        assert_eq!(sheet.used_bounds(), Some((0, 0, n - 1, 1)));
        assert_eq!(wb.cell_images.len(), n as usize);
        (0..n)
            .filter(|&row| {
                let key = sku(row);
                let original = fs::read(env.path(&format!("input/{key}.png"))).unwrap();
                sheet.value(row, 0) == Value::Text(key.into())
                    && sheet
                        .formula_of(row, 1)
                        .and_then(|formula| sheetcore::cell_images::resolve(wb, 0, row, 1, formula))
                        .and_then(|spec| wb.cell_images.get(&spec.source))
                        .is_some_and(|asset| asset.data.as_slice() == original.as_slice())
            })
            .count() as u32
    });
}

#[test]
fn summarize_books() {
    let (books, rows): (u32, u32) = if full() { (100, 100) } else { (3, 4) };
    let mut bench = Bench::new(
        "summarize_books",
        json!({"xlsx_files":books, "rows_per_book":rows, "currency_unit":"cents"}),
        |input, _| {
            for i in 0..books {
                let mut src = Workbook::new_blank();
                put(&mut src, 0, 0, Value::Text("invoice".into()));
                put(&mut src, 0, 1, Value::Text("cents".into()));
                for r in 1..=rows {
                    put(&mut src, r, 0, Value::Number(f64::from(r)));
                    put(&mut src, r, 1, Value::Number(f64::from(i * 1000 + r)));
                }
                xlsx::save_atomic(&input.join(format!("book-{i:03}.xlsx")), &src).unwrap();
            }
        },
    );
    bench.run(
        r#"
page = list_files_page('/input', exts=['xlsx'])
assert not page['truncated']
files = page['entries']
totals = {}
for item in files:
    table = read_table(item['path'])
    assert not table['truncated']
    amounts = [int(row[1]) for row in table['rows'][1:]]
    totals[item['stem']] = [len(amounts), sum(amounts)]
edits = []
for i, name in enumerate(sorted(totals.keys()), start=1):
    for j, value in enumerate([name, totals[name][0], totals[name][1]], start=1):
        edits.append({'row': i, 'col': j, 'value': value})
wb_set_cells(edits)
verify_files(files, kind='reads')
"#,
    );
    assert_eq!(bench.counts.verified_scripts, 1);
    bench.finish(books, |wb, _| {
        let sheet = wb.sheet(0);
        assert_eq!(sheet.used_bounds(), Some((0, 0, books - 1, 2)));
        (0..books)
            .filter(|&i| {
                let cents = rows * i * 1000 + rows * (rows + 1) / 2;
                sheet.value(i, 0) == Value::Text(format!("book-{i:03}").into())
                    && sheet.value(i, 1) == Value::Number(f64::from(rows))
                    && sheet.value(i, 2) == Value::Number(f64::from(cents))
            })
            .count() as u32
    });
}

#[test]
fn clean_rows() {
    let n: u32 = if full() { 100_000 } else { 24 };
    let chunk: u32 = if full() { 5000 } else { 12 };
    let dirty = |row| format!("  sku-{:05}  ", row);
    let mut bench = Bench::new(
        "clean_rows",
        json!({"source_xlsx_rows":n, "batch_size":chunk, "transforms":["strip","upper"]}),
        |_, wb| {
            for r in 0..n {
                put(wb, r, 0, Value::Text(dirty(r).into()));
            }
        },
    );
    for start in (0..n).step_by(chunk as usize) {
        let first = start + 1;
        let end = (start + chunk).min(n);
        bench.run(format!(r#"
rows = wb_read_range('A{first}:A{end}')['values']
wb_set_cells([{{'row': i, 'col': 2, 'value': row[0].strip().upper()}} for i, row in enumerate(rows, start={first})])
"#));
    }
    assert_eq!(bench.counts.cells_written, n as usize);
    bench.finish(n, |wb, _| {
        let sheet = wb.sheet(0);
        assert_eq!(sheet.used_bounds(), Some((0, 0, n - 1, 1)));
        (0..n)
            .filter(|&r| {
                sheet.value(r, 0) == Value::Text(dirty(r).into())
                    && sheet.value(r, 1) == Value::Text(format!("SKU-{r:05}").into())
            })
            .count() as u32
    });
}

#[test]
fn split_exports() {
    let (groups, rows): (u32, u32) = if full() { (20, 500) } else { (3, 4) };
    let n = groups * rows;
    let dept = |i: u32| format!("dept-{i:02}");
    let mut bench = Bench::new(
        "split_exports",
        json!({"source_xlsx_rows":n, "output_xlsx_files":groups, "rows_per_group":rows}),
        |_, wb| {
            put(wb, 0, 0, Value::Text("department".into()));
            put(wb, 0, 1, Value::Text("invoice".into()));
            for r in 0..n {
                put(wb, r + 1, 0, Value::Text(dept(r % groups).into()));
                put(wb, r + 1, 1, Value::Number(f64::from(r + 1)));
            }
        },
    );
    bench.run(format!(
        r#"
rows = wb_read_range('A2:A{}')['values']
groups = {{}}
for i, row in enumerate(rows, start=2):
    groups.setdefault(row[0], []).append(i)
for name, indices in sorted(groups.items()):
    export_filtered_xlsx(name + '.xlsx', indices, header_rows=1, include_images=False)
len(groups)
"#,
        n + 1
    ));
    assert_eq!(bench.counts.files_exported, groups as usize);
    bench.finish(n, |wb, env| {
        let output = env.path("output");
        assert_eq!(fs::read_dir(&output).unwrap().count(), groups as usize);
        assert_eq!(wb.sheet(0).used_bounds(), Some((0, 0, n, 1)));
        let mut correct = 0;
        for group in 0..groups {
            let part = xlsx::load(&output.join(format!("{}.xlsx", dept(group)))).unwrap();
            let sheet = part.sheet(0);
            assert_eq!(sheet.used_bounds(), Some((0, 0, rows, 1)));
            assert_eq!(sheet.value(0, 0), Value::Text("department".into()));
            assert_eq!(sheet.value(0, 1), Value::Text("invoice".into()));
            for r in 0..rows {
                let id = r * groups + group + 1;
                let ok = sheet.value(r + 1, 0) == Value::Text(dept(group).into())
                    && sheet.value(r + 1, 1) == Value::Number(f64::from(id))
                    && wb.sheet(0).value(id, 0) == sheet.value(r + 1, 0)
                    && wb.sheet(0).value(id, 1) == sheet.value(r + 1, 1);
                correct += u32::from(ok);
            }
        }
        correct
    });
}
