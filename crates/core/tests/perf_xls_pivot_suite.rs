//! BIFF8 advanced-object, snapshot and displayed-precision benchmarks.
//!
//! Correctness is asserted on every run. Timings are only meaningful in an optimized build:
//!   cargo test --profile bench --locked --offline -p sheetcore --test core_biff8 -- perf_xls_pivot_suite:: --ignored --nocapture --test-threads=1

use sheetcore::{
    formula::{self, deps::Deps},
    model::{Cell, Sheet, Value, Workbook},
    notes::{ThreadEntry, ThreadedComment},
    pivot::Agg,
    pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled},
    pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    xlsx,
};
use std::hint::black_box;
use std::time::Instant;

const ROWS: u32 = 50_000;

fn emit(name: &str, metrics: serde_json::Value) {
    println!(
        "PERF_XLS_PIVOT_JSON: {}",
        serde_json::json!({ "bench": name, "metrics": metrics })
    );
}

/// Median of `n` timed runs, in milliseconds.
fn median_ms(n: usize, mut run: impl FnMut()) -> f64 {
    let mut samples: Vec<f64> = (0..n)
        .map(|_| {
            let t = Instant::now();
            run();
            t.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    (samples[n / 2] * 1000.0).round() / 1000.0
}

fn put(sheet: &mut Sheet, row: u32, col: u32, value: Value) {
    sheet.set(
        row,
        col,
        Cell {
            value,
            formula: None,
        },
    );
}

/// A ledger with text and numeric axes. `grid` selects an aggregate without a native record.
fn ledger(rows: u32, grid: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Source".into();
    wb.sheets.push(Sheet::new("Report"));
    for (col, title) in ["Region", "Product", "Month", "Amount"].iter().enumerate() {
        put(&mut wb.sheets[0], 0, col as u32, Value::text(*title));
    }
    for r in 1..=rows {
        let sheet = &mut wb.sheets[0];
        put(sheet, r, 0, Value::text(format!("Region {:02}", r % 37)));
        put(sheet, r, 1, Value::text(format!("SKU {:03}", r % 211)));
        put(sheet, r, 2, Value::Number(f64::from(r % 12 + 1)));
        put(sheet, r, 3, Value::Number(f64::from(r) * 1.25));
    }
    let spec = PivotSpec2 {
        source: (0, 0, rows, 3),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![AxisField::plain(2)],
        filters: vec![],
        values: vec![ValueField {
            col: 3,
            agg: if grid { Agg::Median } else { Agg::Sum },
            label: Some("Total".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new(
        "Summary".into(),
        "Source".into(),
        Some(wb.sheets[0].identity),
        1,
        (2, 1),
        spec,
    );
    model.ensure_ext_synced();
    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    model.rect = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        model.anchor,
        &computed,
        &model,
    );
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    let thread = ThreadedComment {
        r: 0,
        c: 0,
        resolved: false,
        entries: vec![ThreadEntry {
            id: "{00000000-0000-0000-0000-000000000001}".into(),
            author: "Reviewer".into(),
            timestamp: "2026-12-17T00:00:00Z".into(),
            text: "Check this figure".into(),
        }],
    };
    wb.sheets[0]
        .threads
        .insert(sheetcore::CellRef::new(0, 0), thread);
    wb
}

#[test]
#[ignore = "timing benchmark: run explicitly in an optimized build"]
fn bench_fresh_save_load_and_incremental_save() {
    for (label, grid) in [("native", false), ("grid", true)] {
        let dir = tempfile::tempdir().unwrap();
        let wb = ledger(ROWS, grid);
        assert_eq!(xlsx::biff8_grid_report_count(&wb), usize::from(grid));
        let path = dir.path().join("fresh.xls");
        let fresh = median_ms(5, || {
            let _ = std::fs::remove_file(&path);
            xlsx::save_atomic(&path, &wb).unwrap();
        });
        let load = median_ms(5, || {
            let opened = xlsx::load(&path).unwrap();
            assert_eq!(opened.pivots.len(), 1);
            assert_eq!(opened.sheets[0].threads, wb.sheets[0].threads);
            assert_eq!(opened.sheets[0].value(ROWS, 3), wb.sheets[0].value(ROWS, 3));
        });
        let mut live = xlsx::load(&path).unwrap();
        let mut edit = 0.0;
        // A cell outside the pivot source leaves the report valid while the grid changes.
        let incremental = median_ms(5, || {
            edit += 1.0;
            put(&mut live.sheets[0], 5, 8, Value::Number(edit));
            xlsx::save_atomic(&path, &live).unwrap();
            live = xlsx::load(&path).unwrap();
            assert_eq!(live.sheets[0].value(5, 8), Value::Number(edit));
        });
        emit(
            &format!("xls_{label}_pivot_50k"),
            serde_json::json!({
                "fresh_save_ms": fresh,
                "load_ms": load,
                "incremental_save_and_load_ms": incremental,
                "bytes": std::fs::metadata(&path).unwrap().len(),
            }),
        );
    }
}

#[test]
#[ignore = "timing benchmark: run explicitly in an optimized build"]
fn bench_workbook_snapshot() {
    use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
    let base = ledger(2_000, false);
    let mut wb = base.clone();
    for i in 0..5_000u32 {
        let style = sheetcore::style::CellStyle {
            size: 8.0 + (i as f32) / 100.0,
            font: format!("Font {}", i % 40),
            format: format!("#,##0.{}", "0".repeat((i % 9) as usize)),
            ..Default::default()
        };
        wb.styles.intern(style);
    }
    let mut parts = serde_json::Map::new();
    let mut time = |name: &str, wb: &Workbook| {
        parts.insert(
            name.into(),
            (median_ms(301, || {
                black_box(wb.clone());
            }) * 1000.0)
                .into(),
        );
    };
    time("styles_5000_us", &wb);
    let mut step = base.clone();
    for i in 0..500u32 {
        step.sheets[0].dv.push(DataValidation {
            ranges: vec![(i + 1, 5, i + 1, 5)],
            kind: DvKind::List,
            op: DvOp::Between,
            f1: format!("$A$1:$A${}", i + 2),
            f2: String::new(),
            allow_blank: true,
            show_dropdown: true,
            multi_select: false,
            error_style: DvStyle::Stop,
            show_error: true,
            show_prompt: true,
            error_title: "Invalid".into(),
            error_msg: "Choose a listed value".into(),
            prompt_title: String::new(),
            prompt_msg: String::new(),
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
        });
    }
    time("dv_500_us", &step);
    wb.sheets[0].dv = step.sheets[0].dv.clone();
    let mut step = base.clone();
    step.names = (0..1_000)
        .map(|i| (format!("Name_{i}"), None, format!("Source!$A${}", i + 1)))
        .collect();
    time("names_1000_us", &step);
    wb.names = step.names.clone();
    let mut step = base.clone();
    for i in 1..10u64 {
        let mut copy = step.pivots[0].clone();
        copy.id += i;
        copy.name = format!("Summary {i}");
        step.pivots.push(copy);
    }
    time("pivots_10_us", &step);
    wb.pivots = step.pivots.clone();
    time("combined_us", &wb);
    time("baseline_us", &base);
    emit("workbook_clone", serde_json::Value::Object(parts));
}

/// 50,000 unrelated formulas plus a ten-cell chain rounded at every displayed step.
fn precision_book(rows: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    let style = wb.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    let sheet = &mut wb.sheets[0];
    for r in 0..rows {
        put(sheet, r, 0, Value::Number(f64::from(r) / 4.0));
        formula::set_formula(
            sheet,
            r,
            1,
            &format!("=A{}*1.5+1", r + 1),
            formula::FValue::Empty,
        );
    }
    put(sheet, 0, 4, Value::Number(1.25));
    sheet.set_style(0, 4, style);
    for c in 5..15u32 {
        let prev = sheetcore::col_label(c - 1);
        formula::set_formula(sheet, 0, c, &format!("={prev}1/3"), formula::FValue::Empty);
        sheet.set_style(0, c, style);
    }
    wb.precision_as_displayed = true;
    formula::recalc_all_force(&mut wb);
    wb
}

#[test]
#[ignore = "timing benchmark: run explicitly in an optimized build"]
fn bench_displayed_precision_edit() {
    let mut wb = precision_book(50_000);
    let deps = Deps::build(&wb);
    let mut n = 0.0;
    let mut evaluated = 0;
    let edit = median_ms(9, || {
        n += 1.0;
        put(&mut wb.sheets[0], 0, 4, Value::Number(1.259 + n));
        evaluated = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 4)]);
    });
    let mut full = wb.clone();
    let full_ms = median_ms(5, || formula::recalc_all_force(&mut full));
    for c in 4..15 {
        assert_eq!(wb.sheets[0].value(0, c), full.sheets[0].value(0, c));
    }
    emit(
        "displayed_precision_50k",
        serde_json::json!({ "edit_ms": edit, "evaluated": evaluated, "full_ms": full_ms }),
    );
}
