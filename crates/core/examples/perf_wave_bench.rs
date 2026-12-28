//! Wave 0-4 端到端性能基线套件（覆盖存储/格式、公式引擎、文件 IO/加密/剪贴板/XLS）。
//!
//! 运行（release + offline）：
//!   cargo run --release --offline -p sheetcore --example perf_wave_bench
//!   cargo run --release --offline -p sheetcore --example perf_wave_bench -- --filter date_format
use sheetcore::cf::{CfBlock, CfKind, CfRule, CfSheet, CfStats, Cfvo, refresh_stats};
use sheetcore::clipboard_xmlss;
use sheetcore::crypto::EncryptionSettings;
use sheetcore::csv;
use sheetcore::data_tools::CompactSort;
use sheetcore::display;
use sheetcore::formula::{self, deps::Deps};
use sheetcore::merges::Merges;
use sheetcore::page::PageSetup;
use sheetcore::print::{self, SheetPageRenderer};
use sheetcore::search::{self, CompiledReplace, ReplaceScratch, SearchOpts, SearchOrder};
use sheetcore::sort_filter::{self, CmpOp, Criterion, Filter};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::style::{CellStyle, format_value};
use sheetcore::undo::{Action, UndoStack, capture, finish, rect_keys};
use sheetcore::{Cell, Value, Workbook};
use std::collections::HashSet;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn rss_mb() -> f64 {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
            return c.WorkingSetSize as f64 / 1_048_576.0;
        }
    }
    0.0
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn emit(name: &str, value: serde_json::Value) {
    println!("PERF_WAVE_JSON: {}", serde_json::json!({ "bench": name, "metrics": value }));
}

fn should_run(filter: Option<&str>, name: &str) -> bool {
    filter.is_none_or(|f| name.contains(f))
}

fn bench_date_format_100k() {
    let n = 100_000usize;
    let fmt = "yyyy-mm-dd hh:mm:ss";
    let t = Instant::now();
    let mut total_len = 0usize;
    for i in 0..n {
        let v = Value::Number(45292.25 + (i as f64) * 0.0007);
        let s = format_value(&v, fmt);
        total_len += s.len();
    }
    let elapsed_ms = ms(t.elapsed());
    black_box(total_len);
    emit(
        "date_format_100k",
        serde_json::json!({ "n": n, "ms": (elapsed_ms * 100.0).round() / 100.0, "total_len": total_len }),
    );
}

fn bench_cf_stats_edit_200k() {
    let rows = 200_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((r % 10_000) as f64), formula: None });
        }
        sh.cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, rows - 1, 0)],
                rules: vec![
                    CfRule {
                        kind: CfKind::Scale {
                            points: vec![
                                (Cfvo::min(), [248, 105, 107]),
                                (Cfvo::max(), [99, 190, 123]),
                            ],
                        },
                        stop: false,
                        priority: 1,
                    },
                    CfRule {
                        kind: CfKind::Bar {
                            color: [99, 142, 198],
                            neg_color: None,
                            show_value: true,
                            min: Cfvo::min(),
                            max: Cfvo::max(),
                        },
                        stop: false,
                        priority: 2,
                    },
                ],
                pivot: false,
            }],
            ..Default::default()
        };
    }

    let mut cached = CfStats::default();
    let t0 = Instant::now();
    refresh_stats(wb.sheet(0), &mut cached);
    let cold_ms = ms(t0.elapsed());

    wb.sheet_mut(0).set(rows / 2, 0, Cell { value: Value::Number(12345.0), formula: None });

    let t1 = Instant::now();
    let mut fresh = CfStats::default();
    refresh_stats(wb.sheet(0), &mut fresh);
    let fresh_after_edit_ms = ms(t1.elapsed());

    let t2 = Instant::now();
    refresh_stats(wb.sheet(0), &mut cached);
    let reused_after_edit_ms = ms(t2.elapsed());

    assert_eq!(fresh.ranges, cached.ranges);
    emit(
        "cf_stats_edit_200k",
        serde_json::json!({
            "rows": rows,
            "cold_ms": (cold_ms * 100.0).round() / 100.0,
            "fresh_after_edit_ms": (fresh_after_edit_ms * 100.0).round() / 100.0,
            "reused_after_edit_ms": (reused_after_edit_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_merge_query_10k_tall() {
    let mut m = Merges::new();
    let mut initial = Vec::with_capacity(10_001);
    initial.push((0, 0, 100_000, 0)); // single tall merge causing worst-case prefix-max scan
    for r in 0..10_000u32 {
        initial.push((r * 2, 1, r * 2, 2));
    }
    let t_build = Instant::now();
    m.merge_ranges(initial);
    let build_ms = ms(t_build.elapsed());

    let t_q = Instant::now();
    let mut hits = 0usize;
    for i in 0..50_000u32 {
        let r = (i * 2) % 20_000;
        if m.at(r, 1).is_some() {
            hits += 1;
        }
        if m.at(r, 5).is_some() {
            hits += 1;
        }
    }
    let query_50k_ms = ms(t_q.elapsed());
    black_box(hits);

    let mut m2 = Merges::new();
    let base: Vec<_> = (0..2_000u32).map(|r| (r * 2, 1, r * 2, 2)).collect();
    m2.merge_ranges(base);
    let incoming: Vec<_> = (0..2_000u32).map(|r| (r * 2, 4, r * 2, 5)).collect();
    let t_batch = Instant::now();
    m2.merge_ranges(incoming);
    let batch_2k_into_2k_ms = ms(t_batch.elapsed());

    emit(
        "merge_query_10k_tall",
        serde_json::json!({
            "build_10k_ms": (build_ms * 100.0).round() / 100.0,
            "query_100k_lookups_ms": (query_50k_ms * 100.0).round() / 100.0,
            "batch_2k_into_2k_ms": (batch_2k_into_2k_ms * 100.0).round() / 100.0,
            "hits": hits,
        }),
    );
}

fn bench_spilled_set_cow_100k() {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..100_000u32 {
            sh.spilled.insert(sheetcore::CellRef { row: r, col: 1 });
        }
    }
    let mut cow_broken = 0usize;
    let t = Instant::now();
    for round in 0..20u32 {
        let snap = wb.sheet(0).clone();
        wb.sheet_mut(0).set(200_000 + round, 0, Cell { value: Value::Number(round as f64), formula: None });
        if !wb.sheet(0).spilled.ptr_eq(&snap.spilled) {
            cow_broken += 1;
        }
        black_box(&snap);
    }
    let cow_20_edits_ms = ms(t.elapsed());
    emit(
        "spilled_set_cow_100k",
        serde_json::json!({
            "spilled_len": wb.sheet(0).spilled.len(),
            "cow_20_edits_ms": (cow_20_edits_ms * 100.0).round() / 100.0,
            "cow_broken_count": cow_broken,
        }),
    );
}

fn bench_undo_paste_500k() {
    let rows = 50_000u32;
    let cols = 10u32;

    // 1) Legacy dense CellDelta path (currently what app paste uses, capped at 500k)
    let mut wb_dense = Workbook::new_blank();
    let mut undo_dense = UndoStack::new();
    let t1 = Instant::now();
    let keys = rect_keys(0, 0, rows - 1, cols - 1);
    let deltas = capture(wb_dense.sheet(0), 0, &keys);
    {
        let sh = wb_dense.sheet_mut(0);
        for r in 0..rows {
            for c in 0..cols {
                sh.set(r, c, Cell { value: Value::Number((r + c) as f64), formula: None });
            }
        }
    }
    let deltas = finish(deltas, wb_dense.sheet(0));
    undo_dense.push(Action {
        label: "粘贴".into(),
        deltas,
        focus: (0, 0, 0),
        snap_before: None,
        snap_after: None,
        by_site: 0,
        shapes: None,
        pictures: None,
        merges: None,
        refresh_sizes: None,
    });
    let dense_500k_ms = ms(t1.elapsed());

    // 2) CoW batch path (implemented in undo.rs but not wired in app yet)
    let mut wb_cow = Workbook::new_blank();
    let mut undo_cow = UndoStack::new();
    let t2 = Instant::now();
    let before = wb_cow.sheet(0).clone();
    {
        let sh = wb_cow.sheet_mut(0);
        for r in 0..rows {
            for c in 0..cols {
                sh.set(r, c, Cell { value: Value::Number((r + c) as f64), formula: None });
            }
        }
    }
    undo_cow.push_cow_batch("粘贴", 0, &before, wb_cow.sheet(0), (0, 0, 0));
    let cow_500k_ms = ms(t2.elapsed());

    emit(
        "undo_paste_500k",
        serde_json::json!({
            "cells": rows * cols,
            "dense_delta_ms": (dense_500k_ms * 100.0).round() / 100.0,
            "cow_batch_ms": (cow_500k_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_sort_200k_x10() {
    let rows = 200_000u32;
    let cols = 10u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("SKU-{:06}", rows - r).into()), formula: None });
            for c in 1..cols {
                sh.set(r, c, Cell { value: Value::Number(((r + c * 7) % 10_000) as f64), formula: None });
            }
        }
    }
    let t_plan = Instant::now();
    let plan = CompactSort::plan(wb.sheet(0), 0, (0, 0, rows - 1, cols - 1), 0, true, false)
        .unwrap()
        .unwrap();
    let plan_ms = ms(t_plan.elapsed());

    let mut gather_sheet = wb.sheet(0).clone();
    let t_gather = Instant::now();
    let gather_changed = plan.apply_to_sheet(&mut gather_sheet);
    let apply_gather_ms = ms(t_gather.elapsed());
    assert_eq!(gather_sheet.value(0, 0), Value::Text("SKU-000001".into()));

    let t_apply = Instant::now();
    let mut applied = 0usize;
    for d in plan.deltas() {
        wb.sheet_mut(0).set(d.row, d.col, d.after);
        applied += 1;
    }
    let apply_ms = ms(t_apply.elapsed());
    emit(
        "sort_200k_x10",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "plan_ms": (plan_ms * 100.0).round() / 100.0,
            "apply_gather_ms": (apply_gather_ms * 100.0).round() / 100.0,
            "total_gather_ms": ((plan_ms + apply_gather_ms) * 100.0).round() / 100.0,
            "gather_changed": gather_changed,
            "apply_ms": (apply_ms * 100.0).round() / 100.0,
            "total_ms": ((plan_ms + apply_ms) * 100.0).round() / 100.0,
            "deltas": applied,
        }),
    );
}

fn bench_structural_insert_50k_formulas() {
    let rows = 50_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r % 97) as f64), formula: None });
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Number((r + (r % 97)) as f64),
                    formula: Some(format!("=A{}+B{}", r + 1, r + 1).into()),
                },
            );
        }
    }
    let op = Structural::InsertRows { at: rows / 2, n: 1 };
    let t = Instant::now();
    apply_structural_wb(&mut wb, 0, &op);
    let insert_ms = ms(t.elapsed());
    emit(
        "structural_insert_50k_formulas",
        serde_json::json!({
            "formulas": rows,
            "insert_ms": (insert_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_cell_memory_1m_num() {
    let rss_before = rss_mb();
    let rows = 100_000u32;
    let cols = 10u32;
    let t = Instant::now();
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            for c in 0..cols {
                sh.set(r, c, Cell { value: Value::Number((r + c) as f64), formula: None });
            }
        }
    }
    let fill_ms = ms(t.elapsed());
    let rss_after = rss_mb();
    let (pages, slabs, slots) = wb.sheet(0).cells_stats();
    let raw_slots_mb = (slots * std::mem::size_of::<Cell>()) as f64 / 1_048_576.0;
    let payload_mb = wb.sheet(0).unique_payload_bytes() as f64 / 1_048_576.0;
    black_box(&wb);
    drop(wb);

    let mut xfd_wb = Workbook::new_blank();
    {
        let sh = xfd_wb.sheet_mut(0);
        for r in 0..100_000u32 {
            sh.set(r, 16_383, Cell { value: Value::Number(r as f64), formula: None });
        }
    }
    let xfd_100k_payload_mb = xfd_wb.sheet(0).unique_payload_bytes() as f64 / 1_048_576.0;
    black_box(&xfd_wb);

    emit(
        "cell_memory_1m_num",
        serde_json::json!({
            "cells": rows * cols,
            "size_of_cell": std::mem::size_of::<Cell>(),
            "raw_slots_mb": (raw_slots_mb * 100.0).round() / 100.0,
            "payload_mb": (payload_mb * 100.0).round() / 100.0,
            "xfd_100k_payload_mb": (xfd_100k_payload_mb * 100.0).round() / 100.0,
            "fill_ms": (fill_ms * 100.0).round() / 100.0,
            "rss_delta_mb": ((rss_after - rss_before) * 10.0).round() / 10.0,
            "pages": pages,
            "slabs": slabs,
            "slots": slots,
        }),
    );
}

fn bench_deps_make_mut_200k() {
    let rows = 200_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: Some(format!("=A{}+1", r + 1).into()),
                },
            );
        }
    }
    let t_build = Instant::now();
    let mut deps = Arc::new(Deps::build(&wb));
    let build_ms = ms(t_build.elapsed());

    // Simulate background recalc / save holding an Arc<Deps> clone while user edits 1 formula
    let _bg_guard = Arc::clone(&deps);
    wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: Some("=A1+2".into()) });
    let t_edit = Instant::now();
    Arc::make_mut(&mut deps).update_cell(&wb, (0, 0, 1));
    let make_mut_clone_ms = ms(t_edit.elapsed());

    emit(
        "deps_make_mut_200k",
        serde_json::json!({
            "formulas": rows,
            "deps_build_ms": (build_ms * 100.0).round() / 100.0,
            "make_mut_clone_and_update_ms": (make_mut_clone_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_recalc_degraded_name_50k() {
    let rows = 50_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=IF(A{}>0, A{}*2, 0)", r + 1, r + 1).into()),
                },
            );
        }
        // Single undefined-name formula triggers runtime_refs -> requires_full_recalc()
        sh.set(0, 3, Cell { value: Value::Empty, formula: Some("=UndefinedName+1".into()) });
    }
    formula::recalc_all(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    let forces_full = deps.requires_full_recalc();

    wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(42.0), formula: None });
    let t = Instant::now();
    let count = if forces_full {
        formula::recalc_all_force(&mut wb);
        rows as usize + 1
    } else {
        formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)])
    };
    let edit_recalc_ms = ms(t.elapsed());
    emit(
        "recalc_degraded_name_50k",
        serde_json::json!({
            "formulas": rows + 1,
            "requires_full_recalc": forces_full,
            "recalced_cells": count,
            "edit_recalc_ms": (edit_recalc_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_recalc_full_100k_mixed() {
    let source_rows = 10_000u32;
    let formula_rows = 100_000u32;
    let mut wb = Workbook::new_blank();
    let mut report = sheetcore::Sheet::new("Report");
    {
        let src = wb.sheet_mut(0);
        for r in 0..source_rows {
            src.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            src.set(r, 1, Cell { value: Value::Text(format!("G{}", r % 32).into()), formula: None });
            src.set(r, 2, Cell { value: Value::Number((r % 19 + 1) as f64), formula: None });
        }
    }
    for r in 0..formula_rows {
        let f = match r % 3 {
            0 => format!("=IF(Sheet1!A{}>0, VLOOKUP({},Sheet1!$A$1:$C${source_rows},3,FALSE), 0)", (r % source_rows) + 1, r % source_rows),
            1 => format!("=SUMIFS(Sheet1!$C$1:$C${source_rows},Sheet1!$B$1:$B${source_rows},\"G{}\")", r % 32),
            _ => format!("=Sheet1!C{}*2+1", (r % source_rows) + 1),
        };
        report.set(r, 0, Cell { value: Value::Empty, formula: Some(f.into()) });
    }
    wb.sheets.push(report);

    let t1 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_ms = ms(t1.elapsed());

    let t2 = Instant::now();
    let _deps = Deps::build_after_recalc(&wb);
    let deps_ms = ms(t2.elapsed());

    emit(
        "recalc_full_100k_mixed",
        serde_json::json!({
            "formulas": formula_rows,
            "recalc_ms": (recalc_ms * 100.0).round() / 100.0,
            "deps_build_ms": (deps_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_recalc_narrow_chains_20x2000() {
    let chains = 20u32;
    let depth = 2_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for c in 0..chains {
            let col = sheetcore::col_label(c);
            sh.set(0, c, Cell { value: Value::Number(1.0), formula: None });
            for r in 1..depth {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("=IF({col}{r}>0,{col}{r}+1,0)").into()),
                    },
                );
            }
        }
    }
    let t = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_ms = ms(t.elapsed());
    assert_eq!(wb.sheet(0).value(depth - 1, 0), Value::Number(depth as f64));
    emit(
        "recalc_narrow_chains_20x2000",
        serde_json::json!({
            "formulas": chains * (depth - 1),
            "recalc_ms": (recalc_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_countif_text_on_nums_200k() {
    let rows = 200_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((r % 100_000) as f64), formula: None });
        }
        for i in 0..50u32 {
            sh.set(
                i,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=COUNTIF($A$1:$A${rows},\"苹果{i}\")").into()),
                },
            );
        }
    }
    let t = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_ms = ms(t.elapsed());
    assert_eq!(wb.sheet(0).value(0, 2), Value::Number(0.0));
    emit(
        "countif_text_on_nums_200k",
        serde_json::json!({
            "rows": rows,
            "formulas": 50,
            "recalc_ms": (recalc_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_cond_index_edit_200k() {
    let rows = 200_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Number((r % 100) as f64), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(1.0), formula: None });
        }
        for i in 0..500u32 {
            sh.set(
                i,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=SUMIFS($B$1:$B${rows},$A$1:$A${rows},\">={}\")", i % 50).into()),
                },
            );
        }
    }
    formula::recalc_all(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    wb.sheet_mut(0).set(rows / 2, 0, Cell { value: Value::Number(99.0), formula: None });
    let t = Instant::now();
    let n = formula::recalc_dirty(&mut wb, &deps, &[(0, rows / 2, 0)]);
    let edit_ms = ms(t.elapsed());
    emit(
        "cond_index_edit_200k",
        serde_json::json!({
            "rows": rows,
            "recalced": n,
            "edit_ms": (edit_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_xlsx_open_save_delta_200k_x10() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave_200k_x10.xlsx");
    let rows = 200_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("Dept{}", r % 64).into()), formula: None });
            for c in 1..9u32 {
                sh.set(r, c, Cell { value: Value::Number(((r + c) % 10_000) as f64), formula: None });
            }
            if r < 10_000 {
                sh.set(
                    r,
                    9,
                    Cell {
                        value: Value::Number(((r + 1) % 10_000 + (r + 2) % 10_000) as f64),
                        formula: Some(format!("=B{}+C{}", r + 1, r + 1).into()),
                    },
                );
            }
        }
    }

    let t_fresh = Instant::now();
    let r1 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let fresh_save_ms = ms(t_fresh.elapsed());
    let file_mb = std::fs::metadata(&path).unwrap().len() as f64 / 1_048_576.0;
    drop(wb);

    let t_load = Instant::now();
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    let load_ms = ms(t_load.elapsed());

    loaded.sheet_mut(0).set(100_000, 1, Cell { value: Value::Number(99999.0), formula: None });
    let t_delta = Instant::now();
    let r2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    let delta_save_ms = ms(t_delta.elapsed());
    assert!(r2.used_cell_delta, "expected an incremental save");
    let (check, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag.is_complete());
    assert_eq!(check.sheet(0).value(100_000, 1), Value::Number(99999.0));
    drop(check);

    emit(
        "xlsx_open_save_delta_200k_x10",
        serde_json::json!({
            "file_mb": (file_mb * 100.0).round() / 100.0,
            "fresh_save_ms": (fresh_save_ms * 100.0).round() / 100.0,
            "load_ms": (load_ms * 100.0).round() / 100.0,
            "delta_save_ms": (delta_save_ms * 100.0).round() / 100.0,
            "fresh_used_delta": r1.used_cell_delta,
            "edit_used_delta": r2.used_cell_delta,
        }),
    );
}

fn bench_xlsx_styles_3000_open_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave_styles_3000.xlsx");
    let mut wb = Workbook::new_blank();
    let mut style_ids = Vec::with_capacity(3000);
    for i in 0..3000u32 {
        let mut s = CellStyle::default();
        s.fill = Some([(i & 0xFF) as u8, ((i >> 8) & 0xFF) as u8, ((i * 29) & 0xFF) as u8]);
        s.bold = i % 2 == 0;
        s.italic = i % 3 == 0;
        s.format = format!("#,##0.{:0>width$}", 0, width = (i % 4 + 1) as usize);
        style_ids.push(wb.styles.intern(s));
    }
    {
        let sh = wb.sheet_mut(0);
        for r in 0..30_000u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            sh.set_style(r, 0, style_ids[(r as usize) % style_ids.len()]);
        }
    }
    let t_save = Instant::now();
    sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let fresh_save_ms = ms(t_save.elapsed());
    drop(wb);

    let t_load = Instant::now();
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    let load_ms = ms(t_load.elapsed());

    let mut s = loaded.styles.get(0).clone();
    s.bold = true;
    s.color = [200, 10, 10];
    let new_sid = loaded.styles.intern(s);
    loaded.sheet_mut(0).set_style(0, 0, new_sid);
    let t_delta = Instant::now();
    let r2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    let style_delta_save_ms = ms(t_delta.elapsed());
    assert!(r2.used_cell_delta, "expected an incremental save");
    let (check, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag.is_complete());
    let a1 = check.styles.get(check.sheet(0).style_of(0, 0));
    assert!(a1.bold);
    assert_eq!(a1.color, [200, 10, 10]);
    assert_eq!(check.sheet(0).value(0, 0), Value::Number(0.0));
    drop(check);

    emit(
        "xlsx_styles_3000_open_save",
        serde_json::json!({
            "styles": loaded.styles.len(),
            "fresh_save_ms": (fresh_save_ms * 100.0).round() / 100.0,
            "load_ms": (load_ms * 100.0).round() / 100.0,
            "style_delta_save_ms": (style_delta_save_ms * 100.0).round() / 100.0,
            "used_delta": r2.used_cell_delta,
        }),
    );
}

fn bench_xlsx_encrypted_50k_x5() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave_enc_50k_x5.xlsx");
    let pw = "CellanPerf2026!";
    let mut wb = Workbook::new_blank();
    wb.encryption = Some(EncryptionSettings::new(pw));
    {
        let sh = wb.sheet_mut(0);
        for r in 0..50_000u32 {
            for c in 0..5u32 {
                sh.set(r, c, Cell { value: Value::Number((r * 5 + c) as f64), formula: None });
            }
        }
    }
    let t_save1 = Instant::now();
    sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    let save1_ms = ms(t_save1.elapsed());
    let file_mb = std::fs::metadata(&path).unwrap().len() as f64 / 1_048_576.0;
    drop(wb);

    let t_load = Instant::now();
    let mut loaded = sheetcore::xlsx::load_with_password(&path, pw).unwrap();
    let load_ms = ms(t_load.elapsed());

    loaded.sheet_mut(0).set(100, 0, Cell { value: Value::Number(777.0), formula: None });
    let t_save2 = Instant::now();
    sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    let save2_ms = ms(t_save2.elapsed());

    emit(
        "xlsx_encrypted_50k_x5",
        serde_json::json!({
            "file_mb": (file_mb * 100.0).round() / 100.0,
            "save1_ms": (save1_ms * 100.0).round() / 100.0,
            "load_ms": (load_ms * 100.0).round() / 100.0,
            "save2_ms": (save2_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_xmlss_parse_sparse_100k() {
    let mut xml = String::with_capacity(8 * 1024 * 1024);
    xml.push_str(
        "<?xml version=\"1.0\"?><Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\" xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\"><Worksheet ss:Name=\"S1\"><Table>",
    );
    for r in 0..100_000u32 {
        xml.push_str("<Row><Cell><Data ss:Type=\"Number\">");
        xml.push_str(&r.to_string());
        xml.push_str("</Data></Cell><Cell><Data ss:Type=\"String\">Item</Data></Cell></Row>");
    }
    xml.push_str("</Table></Worksheet></Workbook>");

    let t = Instant::now();
    let parsed = clipboard_xmlss::parse_sparse(&xml).unwrap();
    let parse_ms = ms(t.elapsed());
    emit(
        "xmlss_parse_sparse_100k",
        serde_json::json!({
            "xml_mb": ((xml.len() as f64 / 1_048_576.0) * 100.0).round() / 100.0,
            "rows": parsed.rows,
            "cells": parsed.cells.len(),
            "parse_sparse_ms": (parse_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_xls_read_write_30k_x5() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wave_30k_x5.xls");
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..30_000u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("Row{}", r % 500).into()), formula: None });
            for c in 1..5u32 {
                sh.set(r, c, Cell { value: Value::Number((r + c) as f64), formula: None });
            }
        }
    }
    let t_w = Instant::now();
    sheetcore::xls_write::write(&path, &wb).unwrap();
    let write_ms = ms(t_w.elapsed());
    let file_mb = std::fs::metadata(&path).unwrap().len() as f64 / 1_048_576.0;

    let t_r = Instant::now();
    let loaded = sheetcore::xls_read::load(&path).unwrap();
    let read_ms = ms(t_r.elapsed());
    assert_eq!(loaded.sheet(0).len(), 150_000);

    emit(
        "xls_read_write_30k_x5",
        serde_json::json!({
            "file_mb": (file_mb * 100.0).round() / 100.0,
            "write_ms": (write_ms * 100.0).round() / 100.0,
            "read_ms": (read_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_autofilter_50k_x6() {
    let rows = 50_000u32;
    let cols = 6u32;
    let regions = ["华东", "华北", "华南", "西南", "西北", "东北"];
    let statuses = ["已审核", "待审批", "草稿", "已归档"];
    let mut wb = Workbook::new_blank();
    let date_sid = wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    {
        let sh = wb.sheet_mut(0);
        for (c, h) in ["订单号", "区域", "状态", "日期", "金额", "备注"].iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        for r in 1..=rows {
            let i = r as usize;
            sh.set(r, 0, Cell { value: Value::Text(format!("AF-{r:06}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(regions[i % regions.len()].into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(statuses[(i / 3) % statuses.len()].into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(46023.0 + (r % 365) as f64), formula: None });
            sh.set_style(r, 3, date_sid);
            sh.set(r, 4, Cell { value: Value::Number((((r * 17) % 2_000) * 25) as f64), formula: None });
            sh.set(
                r,
                5,
                Cell {
                    value: Value::Text(if r % 8 == 0 { "Priority-Batch".into() } else { "Normal".into() }),
                    formula: None,
                },
            );
        }
    }
    let sh = wb.sheet(0);
    let range = (0, 0, rows, cols - 1);

    let t_uniq = Instant::now();
    let uniq_reg = sort_filter::unique_values(sh, range, 1);
    let uniq_amt = sort_filter::unique_values(sh, range, 4);
    let unique_values_ms = ms(t_uniq.elapsed());
    assert_eq!(uniq_reg.len(), regions.len());
    assert!(!uniq_amt.is_empty());

    let mut f_allow = Filter::new(range.0, range.1, range.2, range.3);
    let keep: HashSet<String> = uniq_reg.iter().take(2).cloned().collect();
    f_allow.allows.insert(1, keep);

    let mut f_num = Filter::new(range.0, range.1, range.2, range.3);
    f_num.criteria.insert(4, Criterion::new(CmpOp::Gt, "25000"));

    let mut f_txt = Filter::new(range.0, range.1, range.2, range.3);
    f_txt.criteria.insert(5, Criterion::new(CmpOp::Contains, "Priority"));

    let t_apply = Instant::now();
    let h1 = f_allow.hidden_row_intervals(sh);
    let h2 = f_num.hidden_row_intervals(sh);
    let h3 = f_txt.hidden_row_intervals(sh);
    let filter_apply_ms = ms(t_apply.elapsed());
    assert!(!h1.is_empty() && !h2.is_empty() && !h3.is_empty());

    let t_casc = Instant::now();
    let (casc, _) = sort_filter::cascading_column_choices(sh, &f_allow, 2, &wb.styles, wb.date_system);
    let cascading_choices_ms = ms(t_casc.elapsed());
    assert_eq!(casc.len(), statuses.len());

    emit(
        "autofilter_50k_x6",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "unique_values_ms": (unique_values_ms * 100.0).round() / 100.0,
            "filter_apply_ms": (filter_apply_ms * 100.0).round() / 100.0,
            "cascading_choices_ms": (cascading_choices_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_find_replace_50k_x6() {
    let rows = 50_000u32;
    let cols = 6u32;
    let cancel = AtomicBool::new(false);
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("SKU-2026-{r:05}").into()), formula: None });
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Text(if r % 5 == 0 { "华东分公司-ALPHA".into() } else { "华北分公司-BETA".into() }),
                    formula: None,
                },
            );
            sh.set(r, 2, Cell { value: Value::Number((r % 10_000) as f64), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(((r * 3) % 997) as f64), formula: None });
            sh.set(
                r,
                4,
                Cell {
                    value: Value::Number((r % 10_000) as f64),
                    formula: Some(format!("=SUM(C{}:C{})", r + 1, r + 1).into()),
                },
            );
            sh.set(r, 5, Cell { value: Value::Text(format!("Batch-{}", r % 200).into()), formula: None });
        }
    }

    let queries: &[(&str, SearchOpts)] = &[
        ("ALPHA", SearchOpts::default()),
        ("华东", SearchOpts::default()),
        ("__NO_MATCH__", SearchOpts::default()),
        ("SUM", SearchOpts { in_formula: true, ..SearchOpts::default() }),
        ("SKU-2026-00*", SearchOpts { use_wildcards: true, ..SearchOpts::default() }),
    ];
    let t_search = Instant::now();
    let mut total_hits = 0usize;
    let mut alpha_hits = Vec::new();
    for (idx, &(raw, ref opts)) in queries.iter().enumerate() {
        let needle = search::normalize_needle(raw, opts);
        let hits = search::scoped_hits(&wb, None, &[], &needle, opts, SearchOrder::RowMajor, &cancel);
        total_hits += hits.len();
        if idx == 0 {
            alpha_hits = hits;
        }
    }
    let search_hits_ms = ms(t_search.elapsed());
    assert_eq!(alpha_hits.len(), (rows / 5) as usize);

    let replace_opts = SearchOpts::default();
    let replacer = CompiledReplace::new("ALPHA", "GAMMA", &replace_opts);
    let mut scratch = ReplaceScratch::default();
    let t_replace = Instant::now();
    let mut replaced = 0usize;
    for hit in &alpha_hits {
        if let Some(cell) = wb.sheet(hit.sheet).get(hit.row, hit.col)
            && let Value::Text(ref s) = cell.value
            && let Some(next) = replacer.replace_if_changed(s, &mut scratch)
        {
            wb.sheet_mut(hit.sheet).set(
                hit.row,
                hit.col,
                Cell { value: Value::Text(next.into()), formula: None },
            );
            replaced += 1;
        }
    }
    let replace_all_ms = ms(t_replace.elapsed());
    assert_eq!(replaced, (rows / 5) as usize);
    assert_eq!(wb.sheet(0).value(0, 1), Value::Text("华东分公司-GAMMA".into()));

    emit(
        "find_replace_50k_x6",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "hits": total_hits,
            "replaced": replaced,
            "search_hits_ms": (search_hits_ms * 100.0).round() / 100.0,
            "replace_all_ms": (replace_all_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_csv_roundtrip_50k_x8() {
    let rows = 50_000u32;
    let cols = 8u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("ROW-{r:06}").into()), formula: None });
            sh.set(
                r,
                1,
                Cell {
                    value: Value::Text(if r % 4 == 0 { "上海, 浦东\"新区\"".into() } else { "北京朝阳区".into() }),
                    formula: None,
                },
            );
            for c in 2..cols {
                sh.set(r, c, Cell { value: Value::Number(((r * 13 + c * 7) % 100_000) as f64 * 0.25), formula: None });
            }
        }
    }

    let t_exp = Instant::now();
    let bytes = csv::export_sheet_csv_bytes(wb.sheet(0), &wb.styles, wb.date_system, ',', csv::Encoding::Utf8, false)
        .expect("export_sheet_csv_bytes");
    let export_ms = ms(t_exp.elapsed());
    assert!(bytes.len() > 1_000_000);

    let t_parse = Instant::now();
    let (decoded, enc, _lossy) = csv::decode_cow(&bytes, Some(csv::Encoding::Utf8));
    assert_eq!(enc, csv::Encoding::Utf8);
    let parsed = csv::records_strict(&decoded, ',').expect("records_strict");
    let decode_parse_ms = ms(t_parse.elapsed());
    assert_eq!(parsed.len(), rows as usize);
    assert_eq!(parsed[0].len(), cols as usize);
    assert_eq!(parsed[0][1], "上海, 浦东\"新区\"");

    emit(
        "csv_roundtrip_50k_x8",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "parsed_rows": parsed.len(),
            "export_ms": (export_ms * 100.0).round() / 100.0,
            "decode_parse_ms": (decode_parse_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_print_paginate_20k_x8() {
    let rows = 20_000u32;
    let cols = 8u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.page = PageSetup {
            fit_to_page: true,
            fit_width: 1,
            fit_height: 0,
            ..PageSetup::default()
        };
        sh.page.row_breaks.extend((500..rows).step_by(500));
        for c in 0..cols {
            sh.cols.set(c, 84.0 + (c % 3) as f32 * 24.0);
        }
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("科目-{r:05}").into()), formula: None });
            for c in 1..cols {
                sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
            }
        }
    }
    let setup = print::effective_page_setup(&wb, 0);
    let t_pag = Instant::now();
    let layout = print::paginate(wb.sheet(0), &setup);
    let paginate_ms = ms(t_pag.elapsed());
    let pages = layout.pages.len();
    assert!(pages >= 50, "expected >= 50 paginated pages, got {pages}");

    let t_ops = Instant::now();
    let mut renderer = SheetPageRenderer::new(&wb, 0);
    let mut total_texts = 0usize;
    for pi in 0..pages.min(10) {
        let out = renderer.page_ops(&layout, pi, None);
        total_texts += out.texts.len();
    }
    let first_10_pages_ops_ms = ms(t_ops.elapsed());
    assert!(total_texts > 0);
    black_box(total_texts);

    emit(
        "print_paginate_20k_x8",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "pages": pages,
            "paginate_ms": (paginate_ms * 100.0).round() / 100.0,
            "first_10_pages_ops_ms": (first_10_pages_ops_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_pdf_export_2k_x6() {
    let rows = 2_000u32;
    let cols = 6u32;
    let font_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    assert!(font_path.exists(), "missing bundled subset font: {}", font_path.display());
    let dir = tempfile::tempdir().unwrap();
    let pdf_path = dir.path().join("wave_pdf_2k_x6.pdf");

    let mut wb = Workbook::new_blank();
    let hdr_sid = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([235, 241, 248]),
        ..CellStyle::default()
    });
    let num_sid = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..CellStyle::default()
    });
    {
        let sh = wb.sheet_mut(0);
        for (c, h) in ["编号", "部门", "摘要", "借方", "贷方", "余额"].iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            sh.set_style(0, c as u32, hdr_sid);
        }
        for r in 1..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("V-{r:05}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text(if r % 2 == 0 { "华东财务部".into() } else { "华北运营部".into() }), formula: None });
            sh.set(r, 2, Cell { value: Value::Text(format!("月度结算凭证 #{r}").into()), formula: None });
            for c in 3..cols {
                sh.set(r, c, Cell { value: Value::Number((r as f64) * 12.34 + c as f64), formula: None });
                sh.set_style(r, c, num_sid);
            }
        }
    }

    let t_pdf = Instant::now();
    let pages = print::export_pdf(&wb, 0, &pdf_path, &font_path).expect("export_pdf");
    let export_pdf_ms = ms(t_pdf.elapsed());
    let pdf_bytes = std::fs::read(&pdf_path).expect("read exported pdf");
    assert!(pages >= 10, "expected >= 10 PDF pages, got {pages}");
    assert!(pdf_bytes.starts_with(b"%PDF-1."), "invalid PDF header");
    let tail = String::from_utf8_lossy(&pdf_bytes[pdf_bytes.len().saturating_sub(64)..]);
    assert!(tail.trim_end().ends_with("%%EOF"), "missing PDF EOF");
    let file_mb = pdf_bytes.len() as f64 / 1_048_576.0;

    emit(
        "pdf_export_2k_x6",
        serde_json::json!({
            "rows": rows,
            "cols": cols,
            "pages": pages,
            "file_mb": (file_mb * 100.0).round() / 100.0,
            "export_pdf_ms": (export_pdf_ms * 100.0).round() / 100.0,
        }),
    );
}

fn bench_autofit_measure_100k() {
    let n = 100_000usize;
    let samples: Vec<String> = (0..1_000usize)
        .map(|i| match i % 4 {
            0 => format!("华东财务共享中心-科目{:04}", i),
            1 => format!("ORD-2026-{i:06}-EXPORT"),
            2 => format!("{}.{:02}", 123_456 + i, i % 100),
            _ => format!("多行摘要示例\n第二行明细编号 #{i}"),
        })
        .collect();

    let t = Instant::now();
    let mut sum_w = 0.0_f64;
    for i in 0..n {
        let s = &samples[i % samples.len()];
        let w = if i % 4 == 3 {
            display::excel_autofit_chars_wrapped_at_size(s, i % 2 == 0, (i % 3) as u8, true, 11.0)
        } else {
            display::excel_autofit_chars_styled(s, i % 2 == 0, (i % 3) as u8)
        };
        sum_w += w as f64;
    }
    let measure_ms = ms(t.elapsed());
    assert!(sum_w > 0.0);
    black_box(sum_w);

    emit(
        "autofit_measure_100k",
        serde_json::json!({
            "n": n,
            "measure_ms": (measure_ms * 100.0).round() / 100.0,
        }),
    );
}

/// Stack-only CPU frequency warmup (zero heap allocations so `cell_memory_1m_num.rss_delta_mb` stays exact).
fn warmup_cpu_clock() {
    let mut acc = 1.000_001_f64;
    for i in 1..=200_000u32 {
        acc = (acc * 1.000_000_1 + (i as f64) * 1e-7).fract() + 1.0;
    }
    black_box(acc);
}

/// Independent subsystem warmup (F66): primes date formatting, merge/CF caches, parallel sort/collate,
/// formula worker pool / dependency builder, and OOXML zip/IO paths before timed core benchmarks.
fn warmup_core_subsystems() {
    // 1) Date formatter
    let mut fmt_len = 0usize;
    for i in 0..500usize {
        fmt_len += format_value(&Value::Number(45292.25 + (i as f64) * 0.01), "yyyy-mm-dd hh:mm:ss").len();
    }
    black_box(fmt_len);

    // 2) Merges + CfStats + CompactSort + formula worker pool + Deps
    let rows = 2_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 0, Cell { value: Value::Text(format!("W-{:04}", rows - r).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r % 64) as f64), formula: None });
            sh.set(
                r,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=IF(B{}>0, B{}*2+1, 0)", r + 1, r + 1).into()),
                },
            );
        }
        sh.set(0, 3, Cell { value: Value::Empty, formula: Some(format!("=SUMIFS($B$1:$B${rows},$A$1:$A${rows},\"W-0001\")").into()) });
        sh.set(1, 3, Cell { value: Value::Empty, formula: Some(format!("=COUNTIF($B$1:$B${rows},\"0\")").into()) });
        sh.cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 1, rows - 1, 1)],
                rules: vec![CfRule {
                    kind: CfKind::Scale {
                        points: vec![(Cfvo::min(), [248, 105, 107]), (Cfvo::max(), [99, 190, 123])],
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }],
            ..Default::default()
        };
    }
    let mut m = Merges::new();
    m.merge_ranges((0..200u32).map(|r| (r * 2, 4u32, r * 2, 5u32)));
    black_box(m.at(10, 4).is_some());

    let mut cf_stats = CfStats::default();
    refresh_stats(wb.sheet(0), &mut cf_stats);
    black_box(cf_stats.ranges.len());

    formula::recalc_all_force(&mut wb);
    let deps = Deps::build_after_recalc(&wb);
    black_box(deps.requires_full_recalc());

    if let Ok(Some(plan)) = CompactSort::plan(wb.sheet(0), 0, (0, 0, rows - 1, 2), 0, true, false) {
        let mut copy = wb.sheet(0).clone();
        black_box(plan.apply_to_sheet(&mut copy));
    }

    // 3) OOXML save/load warmup
    if let Ok(dir) = tempfile::tempdir() {
        let path = dir.path().join("warmup.xlsx");
        if sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).is_ok() {
            if let Ok(loaded) = sheetcore::xlsx::load(&path) {
                black_box(loaded.sheet(0).len());
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let filter = args
        .windows(2)
        .find(|w| w[0] == "--filter")
        .map(|w| w[1].as_str());
    let no_warmup = args.iter().any(|a| a == "--no-warmup");

    let benches: &[(&str, fn())] = &[
        ("cell_memory_1m_num", bench_cell_memory_1m_num),
        ("date_format_100k", bench_date_format_100k),
        ("cf_stats_edit_200k", bench_cf_stats_edit_200k),
        ("merge_query_10k_tall", bench_merge_query_10k_tall),
        ("spilled_set_cow_100k", bench_spilled_set_cow_100k),
        ("undo_paste_500k", bench_undo_paste_500k),
        ("sort_200k_x10", bench_sort_200k_x10),
        ("structural_insert_50k_formulas", bench_structural_insert_50k_formulas),
        ("deps_make_mut_200k", bench_deps_make_mut_200k),
        ("recalc_degraded_name_50k", bench_recalc_degraded_name_50k),
        ("recalc_full_100k_mixed", bench_recalc_full_100k_mixed),
        ("recalc_narrow_chains_20x2000", bench_recalc_narrow_chains_20x2000),
        ("countif_text_on_nums_200k", bench_countif_text_on_nums_200k),
        ("cond_index_edit_200k", bench_cond_index_edit_200k),
        ("xlsx_open_save_delta_200k_x10", bench_xlsx_open_save_delta_200k_x10),
        ("xlsx_styles_3000_open_save", bench_xlsx_styles_3000_open_save),
        ("xlsx_encrypted_50k_x5", bench_xlsx_encrypted_50k_x5),
        ("xmlss_parse_sparse_100k", bench_xmlss_parse_sparse_100k),
        ("xls_read_write_30k_x5", bench_xls_read_write_30k_x5),
        // F67 deterministic synthetic benchmarks (additive; M0 19-bench contract preserved above)
        ("autofilter_50k_x6", bench_autofilter_50k_x6),
        ("find_replace_50k_x6", bench_find_replace_50k_x6),
        ("csv_roundtrip_50k_x8", bench_csv_roundtrip_50k_x8),
        ("print_paginate_20k_x8", bench_print_paginate_20k_x8),
        ("pdf_export_2k_x6", bench_pdf_export_2k_x6),
        ("autofit_measure_100k", bench_autofit_measure_100k),
    ];

    let selected: Vec<_> = benches.iter().map(|(name, _)| *name)
        .filter(|name| should_run(filter, name)).collect();
    if selected.is_empty() || (args.iter().any(|s| s == "--filter") && filter.is_none_or(str::is_empty)) {
        eprintln!("no matching benchmark for --filter {filter:?}");
        std::process::exit(2);
    }
    if args.iter().any(|s| s == "--list") {
        println!("{}", serde_json::to_string(&selected).unwrap());
        return;
    }
    let mut subsystems_warmed = false;
    if !no_warmup {
        warmup_cpu_clock();
        if !should_run(filter, "cell_memory_1m_num") {
            warmup_core_subsystems();
            subsystems_warmed = true;
        }
    }

    for &(name, f) in benches {
        if should_run(filter, name) {
            f();
            if !no_warmup && !subsystems_warmed && name == "cell_memory_1m_num" {
                warmup_core_subsystems();
                subsystems_warmed = true;
            }
        }
    }
}
