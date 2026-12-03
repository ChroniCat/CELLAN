//! Data Operations Performance Benchmarks & Regression Tests (Ranks 1, 4, 5, 6):
//! - Rank 1: `pivot_parts2::build_model_wb` (whole-column & dense 65k pivot cache XML)
//! - Rank 4: `collate`, `sort_filter`, `data_tools` (ASCII collation fast path, sort, AutoFilter)
//! - Rank 5: `search::scoped_hits` (precompiled wildcards, workbook StyleSearchCache, multi-sheet parallel)
//! - Rank 6: `pivot_engine` (`distinct_field_items_with_styles`, `compute_table_with_styles`, `profile_source_fields`)

use sheetcore::collate;
use sheetcore::data_tools::{
    CompactSort, MultiSortPlan, SortKey, SortMode, plan_large_sort_multi_with_context, sort_multi,
};
use sheetcore::model::Value;
use sheetcore::pivot::{Agg, GroupBy};
use sheetcore::pivot_engine;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::pivot_parts2;
use sheetcore::search::{self, SearchOpts, SearchOrder};
use sheetcore::sort_filter::{self, CmpOp, Criterion, Filter, FilterColumn};
use sheetcore::xlsx;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const XLSX_CORPUS: &[(&str, &str)] = &[
    ("01_formula_engine", r"D:\CELLAN-acceptance\01_formula_engine.xlsx"),
    ("02_rendering_layout", r"D:\CELLAN-acceptance\02_rendering_layout.xlsx"),
    ("03_data_pivots", r"D:\CELLAN-acceptance\03_data_pivots.xlsx"),
    ("绩效大表-5月(1)", r"D:\CELLAN-acceptance\绩效大表-5月(1).xlsx"),
    (
        "Excel_reference_20k",
        r"D:\CELLAN-acceptance\CELLAN_formula_baseline_Excel2021_20326_UTF8_r1\Excel_reference.xlsx",
    ),
];

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[test]
#[ignore]
fn bench_data_ops_corpus() {
    let cancel = AtomicBool::new(false);

    // =========================================================================
    // 1. PIVOT TABLES (Rank 1 + Rank 6)
    // =========================================================================
    println!("\n==================== 1. PIVOT TABLES (Rank 1 & Rank 6) ====================");
    for &(label, path_str) in &[XLSX_CORPUS[2], XLSX_CORPUS[3]] {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb, _) = xlsx::load_diag(path).expect("load_diag");
        println!("WORKBOOK {label}: {} pivots", wb.pivots.len());
        for pi in 0..wb.pivots.len() {
            let model = wb.pivots[pi].clone();
            let src_si = wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&model.source_sheet))
                .unwrap_or(0);
            let t0 = Instant::now();
            let c1 = pivot_engine::compute_table_with_styles(wb.sheet(src_si), &wb.styles, &model);
            let dt_c1 = ms(t0.elapsed());
            let t0 = Instant::now();
            let c2 = pivot_engine::compute_table_with_styles(wb.sheet(src_si), &wb.styles, &model);
            let dt_c2 = ms(t0.elapsed());

            let t0 = Instant::now();
            let prof = pivot_engine::profile_source_fields(wb.sheet(src_si), &wb.styles, model.spec.source);
            let dt_prof = ms(t0.elapsed());

            let sample_col = model.spec.rows.first().map(|f| f.col).unwrap_or(model.spec.source.1);
            let t0 = Instant::now();
            let dist = pivot_engine::distinct_field_items_with_styles(
                wb.sheet(src_si),
                Some(&wb.styles),
                model.spec.source,
                sample_col,
                &GroupBy::None,
            );
            let dt_dist = ms(t0.elapsed());

            let t0 = Instant::now();
            let built = pivot_parts2::build_model_wb(&wb, &model, (pi + 1) as u32, &model.name, "sheetcore")
                .expect("build_model_wb");
            let dt_xml = ms(t0.elapsed());

            let grand = c2
                .grid
                .rows
                .last()
                .and_then(|r| r.last())
                .map(|v| v.display())
                .unwrap_or_default();
            println!(
                "  [Pivot {pi}] {:?} compute={dt_c1:.2}/{dt_c2:.2}ms ({}x{}, grand={grand}) profile={dt_prof:.2}ms({}f) distinct(c{sample_col})={dt_dist:.2}ms({}) build_model_wb={dt_xml:.2}ms(def={}B,rec={}B,tbl={}B)",
                model.name,
                c1.grid.rows.len(),
                c1.grid.rows.first().map_or(0, Vec::len),
                prof.len(),
                dist.len(),
                built.0.len(),
                built.1.len(),
                built.2.len(),
            );
        }

        // Synthetic Pivot65k on 03_data_pivots 交易明细
        if label == "03_data_pivots" {
            let sh16 = wb.sheet(16);
            let range = sh16.used_bounds().expect("used_bounds");
            let spec = PivotSpec2 {
                source: range,
                rows: vec![AxisField::plain(2), AxisField::plain(4)],
                cols: vec![AxisField::plain(3)],
                values: vec![
                    ValueField {
                        col: 14,
                        agg: Agg::Sum,
                        label: Some("Sum14".into()),
                        show_as: ShowAs::Normal,
                        base: None,
                    },
                    ValueField {
                        col: 15,
                        agg: Agg::Avg,
                        label: Some("Avg15".into()),
                        show_as: ShowAs::Normal,
                        base: None,
                    },
                ],
                filters: Vec::new(),
                layout: PivotLayout::default(),
            };
            let mut model = pivot_engine::PivotTableModel::new(
                "Pivot65k".into(),
                sh16.name.clone(),
                Some(sh16.identity),
                3,
                (0, 0),
                spec,
            );
            let t0 = Instant::now();
            let c1 = pivot_engine::compute_table_with_styles(sh16, &wb.styles, &model);
            let dt_c1 = ms(t0.elapsed());
            let t0 = Instant::now();
            let c2 = pivot_engine::compute_table_with_styles(sh16, &wb.styles, &model);
            let dt_c2 = ms(t0.elapsed());
            let t0 = Instant::now();
            let prof = pivot_engine::profile_source_fields(sh16, &wb.styles, range);
            let dt_prof = ms(t0.elapsed());
            let t0 = Instant::now();
            let dist0 = pivot_engine::distinct_field_items_with_styles(
                sh16,
                Some(&wb.styles),
                range,
                0,
                &GroupBy::None,
            );
            let dt_d0 = ms(t0.elapsed());
            let t0 = Instant::now();
            let dist2 = pivot_engine::distinct_field_items_with_styles(
                sh16,
                Some(&wb.styles),
                range,
                2,
                &GroupBy::None,
            );
            let dt_d2 = ms(t0.elapsed());
            let mut wb_w = wb.clone();
            let rect = pivot_engine::write_table_styled(
                &mut wb_w.sheets[3],
                &mut wb_w.styles,
                (0, 0),
                &c2,
                &model,
            );
            model.rect = rect;
            model.last_meta = c2.meta;
            let t0 = Instant::now();
            let built = pivot_parts2::build_model_wb(&wb, &model, 9, "Pivot65k", "sheetcore")
                .expect("build_model_wb 65k");
            let dt_xml = ms(t0.elapsed());
            // Also time build_model_wb when last_meta is empty (cold meta)
            let mut model_cold = model.clone();
            model_cold.last_meta.row_kinds.clear();
            let t0 = Instant::now();
            let built_cold = pivot_parts2::build_model_wb(&wb, &model_cold, 9, "Pivot65k", "sheetcore")
                .expect("build_model_wb 65k cold");
            let dt_xml_cold = ms(t0.elapsed());
            let grand = c2
                .grid
                .rows
                .last()
                .and_then(|r| r.last())
                .map(|v| v.display())
                .unwrap_or_default();
            println!(
                "  [Pivot65k] compute={dt_c1:.2}/{dt_c2:.2}ms ({}x{}, grand={grand}) profile={dt_prof:.2}ms({}f) distinct(c0)={dt_d0:.2}ms({}) distinct(c2)={dt_d2:.2}ms({}) build_model_wb={dt_xml:.2}ms(cold={dt_xml_cold:.2}ms, def={}B,rec={}B,cold_rec={}B)",
                c1.grid.rows.len(),
                c1.grid.rows.first().map_or(0, Vec::len),
                prof.len(),
                dist0.len(),
                dist2.len(),
                built.0.len(),
                built.1.len(),
                built_cold.1.len(),
            );
        }
    }

    // =========================================================================
    // 2. AUTOFILTER, SORT & COLLATE (Rank 4)
    // =========================================================================
    println!("\n==================== 2. AUTOFILTER & SORT (Rank 4) ====================");
    for &(label, path_str) in &[XLSX_CORPUS[2], XLSX_CORPUS[3]] {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb, _) = xlsx::load_diag(path).expect("load_diag");
        let target_si = wb
            .sheets
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.len())
            .map(|(i, _)| i)
            .unwrap_or(0);
        let sh = wb.sheet(target_si);
        let bounds = sh.used_bounds().unwrap_or((0, 0, 10, 5));
        let range = sh.filter.as_ref().map(|f| f.range).unwrap_or(bounds);
        let mut text_col = range.1;
        let mut num_col = (range.1 + 1).min(range.3);
        let mut found_text = false;
        let mut found_num = false;
        for c in range.1..=range.3 {
            let mut n_txt = 0;
            let mut n_num = 0;
            for r in (range.0 + 1)..=(range.0 + 30).min(range.2) {
                match sh.value_ref(r, c).as_ref() {
                    Value::Text(_) => n_txt += 1,
                    Value::Number(_) => n_num += 1,
                    _ => {}
                }
            }
            if !found_text && n_txt >= 10 {
                text_col = c;
                found_text = true;
            }
            if !found_num && n_num >= 10 {
                num_col = c;
                found_num = true;
            }
        }
        println!(
            "\nDATA SHEET: {label} sheet[{target_si}]={:?} cells={} range={range:?} text_col={text_col} num_col={num_col}",
            sh.name,
            sh.len()
        );

        let t0 = Instant::now();
        let uniq_txt = sort_filter::unique_values(sh, range, text_col);
        let dt_uniq_txt = ms(t0.elapsed());

        let t0 = Instant::now();
        let uniq_num = sort_filter::unique_values(sh, range, num_col);
        let dt_uniq_num = ms(t0.elapsed());

        let t0 = Instant::now();
        let fc = FilterColumn::new(sh, range, text_col);
        let (choices, _) = fc.choices();
        let dt_fc = ms(t0.elapsed());

        let t0 = Instant::now();
        let meta_num = sort_filter::collect_column_dates_and_colors(
            sh,
            &wb.styles,
            wb.date_system,
            range,
            num_col,
        );
        let dt_meta_num = ms(t0.elapsed());

        let mut f_allow = Filter::new(range.0, range.1, range.2, range.3);
        let keep_set: HashSet<String> = uniq_txt.iter().take(3).cloned().collect();
        f_allow.allows.insert(text_col, keep_set);
        let t0 = Instant::now();
        let hid_allow = f_allow.hidden_row_intervals(sh);
        let dt_f_allow = ms(t0.elapsed());

        let t0 = Instant::now();
        let (casc, _) = sort_filter::cascading_column_choices(
            sh,
            &f_allow,
            num_col,
            &wb.styles,
            wb.date_system,
        );
        let dt_casc = ms(t0.elapsed());

        let mut f_num = Filter::new(range.0, range.1, range.2, range.3);
        f_num.criteria.insert(num_col, Criterion::new(CmpOp::Gt, "100"));
        let t0 = Instant::now();
        let hid_num = f_num.hidden_row_intervals(sh);
        let dt_f_num = ms(t0.elapsed());

        let mut f_txt = Filter::new(range.0, range.1, range.2, range.3);
        f_txt.criteria.insert(text_col, Criterion::new(CmpOp::Contains, "a"));
        let t0 = Instant::now();
        let hid_txt = f_txt.hidden_row_intervals(sh);
        let dt_f_txt = ms(t0.elapsed());

        println!(
            "  [Filter] unique(txt)={dt_uniq_txt:.2}ms({}) unique(num)={dt_uniq_num:.2}ms({}) choices={dt_fc:.2}ms({}) dates_colors(num)={dt_meta_num:.2}ms(dates={}) cascading={dt_casc:.2}ms({})",
            uniq_txt.len(),
            uniq_num.len(),
            choices.len(),
            meta_num.dates.len(),
            casc.len(),
        );
        println!(
            "  [Filter] apply allow={dt_f_allow:.2}ms(hid={}) num_gt={dt_f_num:.2}ms(hid={}) txt_contains={dt_f_txt:.2}ms(hid={})",
            hid_allow.len(),
            hid_num.len(),
            hid_txt.len(),
        );

        let data_r1 = range.0 + 1;
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            sort_filter::sort_range(&mut sh1, data_r1, range.1, range.2, range.3, num_col, true).unwrap();
            println!(
                "  [Sort] sort_range(num asc): {:.2}ms (first={})",
                ms(t0.elapsed()),
                sh1.value_ref(data_r1, num_col).display()
            );
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            sort_filter::sort_range(&mut sh1, data_r1, range.1, range.2, range.3, text_col, true).unwrap();
            println!(
                "  [Sort] sort_range(txt asc): {:.2}ms (first={})",
                ms(t0.elapsed()),
                sh1.value_ref(data_r1, text_col).display()
            );
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let ch = sort_filter::plan_sort_axis(
                &sh1,
                target_si,
                (data_r1, range.1, range.2, range.3),
                num_col,
                true,
                false,
            )
            .unwrap();
            let dt_plan = ms(t0.elapsed());
            let deltas_n = ch.deltas.len();
            let t0 = Instant::now();
            ch.apply(&mut sh1);
            let dt_app = ms(t0.elapsed());
            println!(
                "  [Sort] plan_sort_axis(num)={dt_plan:.2}ms + apply={dt_app:.2}ms = {:.2}ms (deltas={deltas_n}, first={})",
                dt_plan + dt_app,
                sh1.value_ref(data_r1, num_col).display()
            );
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let plan = sort_filter::plan_large_sort_axis(
                &sh1,
                target_si,
                (data_r1, range.1, range.2, range.3),
                num_col,
                true,
                false,
            )
            .unwrap();
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            let kind = match plan {
                MultiSortPlan::Compact(c) => {
                    c.apply_to_sheet(&mut sh1);
                    "Compact"
                }
                MultiSortPlan::Cells(d) => {
                    d.apply(&mut sh1);
                    "Cells"
                }
            };
            let dt_app = ms(t0.elapsed());
            println!(
                "  [Sort] plan_large_sort_axis(num,{kind})={dt_plan:.2}ms + apply={dt_app:.2}ms = {:.2}ms (first={})",
                dt_plan + dt_app,
                sh1.value_ref(data_r1, num_col).display()
            );
        }
        {
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let compact = CompactSort::plan(
                &sh1,
                target_si,
                (data_r1, range.1, range.2, range.3),
                num_col,
                true,
                false,
            )
            .unwrap();
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            let kind = if let Some(c) = compact {
                c.apply_to_sheet(&mut sh1);
                "Compact"
            } else {
                "None"
            };
            let dt_app = ms(t0.elapsed());
            println!("  [Sort] CompactSort::plan(num,{kind})={dt_plan:.2}ms + apply={dt_app:.2}ms = {:.2}ms", dt_plan + dt_app);
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Default },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let moved = sort_multi(&mut sh1, range, &keys, true);
            println!("  [Sort] sort_multi(Default): {:.2}ms (moved={moved})", ms(t0.elapsed()));
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let moved = sort_multi(&mut sh1, range, &keys, true);
            println!("  [Sort] sort_multi(Pinyin asc): {:.2}ms (moved={moved})", ms(t0.elapsed()));
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: false, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: true, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let moved = sort_multi(&mut sh1, range, &keys, true);
            println!(
                "  [Sort] sort_multi(Pinyin desc): {:.2}ms (moved={moved}, first={})",
                ms(t0.elapsed()),
                sh1.value_ref(data_r1, text_col).display()
            );
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: true, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: false, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let plan = plan_large_sort_multi_with_context(
                &sh1,
                Some(&wb.styles),
                None,
                target_si,
                range,
                &keys,
                true,
                false,
            )
            .unwrap();
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            let kind = match plan {
                MultiSortPlan::Compact(c) => {
                    c.apply_to_sheet(&mut sh1);
                    "Compact"
                }
                MultiSortPlan::Cells(d) => {
                    d.apply(&mut sh1);
                    "Cells"
                }
            };
            let dt_app = ms(t0.elapsed());
            println!(
                "  [Sort] plan_large_sort_multi(Pinyin asc,{kind})={dt_plan:.2}ms + apply={dt_app:.2}ms = {:.2}ms",
                dt_plan + dt_app
            );
        }
        {
            let keys = vec![
                SortKey { col: text_col, asc: false, ignore_case: true, mode: SortMode::Pinyin },
                SortKey { col: num_col, asc: true, ignore_case: true, mode: SortMode::Default },
            ];
            let mut sh1 = sh.clone();
            let t0 = Instant::now();
            let plan = plan_large_sort_multi_with_context(
                &sh1,
                Some(&wb.styles),
                None,
                target_si,
                range,
                &keys,
                true,
                false,
            )
            .unwrap();
            let dt_plan = ms(t0.elapsed());
            let t0 = Instant::now();
            let kind = match plan {
                MultiSortPlan::Compact(c) => {
                    c.apply_to_sheet(&mut sh1);
                    "Compact"
                }
                MultiSortPlan::Cells(d) => {
                    d.apply(&mut sh1);
                    "Cells"
                }
            };
            let dt_app = ms(t0.elapsed());
            println!(
                "  [Sort] plan_large_sort_multi(Pinyin desc,{kind})={dt_plan:.2}ms + apply={dt_app:.2}ms = {:.2}ms",
                dt_plan + dt_app
            );
        }
    }

    // Collate microbench
    {
        let ascii: Vec<String> = (0..65_540).map(|i| format!("ORD-{i:06}")).collect();
        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        for s in &ascii {
            total_bytes += collate::sort_key(s).len();
        }
        println!(
            "\n  [Collate] 65,540 ASCII sort_key: {:.2}ms (total_bytes={total_bytes})",
            ms(t0.elapsed())
        );
    }

    // =========================================================================
    // 3. FIND / SEARCH (Rank 5)
    // =========================================================================
    println!("\n==================== 3. FIND / SEARCH (Rank 5) ====================");
    let queries: &[(&str, &str, SearchOpts)] = &[
        ("common('0')", "0", SearchOpts::default()),
        ("rare('华东')", "华东", SearchOpts::default()),
        ("miss('__ZZZ_NO_MATCH__')", "__ZZZ_NO_MATCH__", SearchOpts::default()),
        (
            "formula('SUM')",
            "SUM",
            SearchOpts { in_formula: true, ..SearchOpts::default() },
        ),
        (
            "wildcard('202?*')",
            "202?*",
            SearchOpts { use_wildcards: true, ..SearchOpts::default() },
        ),
    ];
    for &(label, path_str) in XLSX_CORPUS {
        let path = Path::new(path_str);
        if !path.exists() {
            continue;
        }
        let (wb, _) = xlsx::load_diag(path).expect("load_diag");
        println!("WORKBOOK {label}:");
        for &(qname, raw, ref opts) in queries {
            let needle = search::normalize_needle(raw, opts);
            let t0 = Instant::now();
            let hits = search::scoped_hits(&wb, None, &[], &needle, opts, SearchOrder::RowMajor, &cancel);
            let dt = ms(t0.elapsed());
            let first = hits.first().copied();
            let last = hits.last().copied();
            println!("  {qname:<28} {dt:>7.2}ms (hits={}, first={first:?}, last={last:?})", hits.len());
        }
    }
}

// =============================================================================
// REGRESSION TESTS (Always run in `cargo test --offline -p sheetcore`)
// =============================================================================

fn c_text(s: &str) -> sheetcore::model::Cell {
    sheetcore::model::Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn c_num(v: f64) -> sheetcore::model::Cell {
    sheetcore::model::Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn c_val(v: Value) -> sheetcore::model::Cell {
    sheetcore::model::Cell {
        value: v,
        formula: None,
    }
}

fn c_formula(f: String, v: Value) -> sheetcore::model::Cell {
    sheetcore::model::Cell {
        value: v,
        formula: Some(f.into()),
    }
}

#[test]
fn rank1_pivot_whole_col_trims_trailing_blanks_and_preserves_ref() {
    use sheetcore::model::{Sheet, Workbook};
    use sheetcore::style::CellStyle;

    let mut wb = Workbook::new_blank();
    let date_sid = wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    let mut src = Sheet::new("Data");
    src.set(0, 0, c_text("Region"));
    src.set(0, 1, c_text("Date"));
    src.set(0, 2, c_text("Amount"));
    src.set(0, 3, c_text("Flag"));

    // Populate 120 data rows (rows 1..=120), leaving rows 10, 50, 100 completely blank inside extent.
    let regions = ["华东", "华北", "华南", "西南"];
    for r in 1u32..=120 {
        if matches!(r, 10 | 50 | 100) {
            continue;
        }
        src.set(r, 0, c_text(regions[(r as usize) % regions.len()]));
        src.set(r, 1, c_num(45000.0 + (r % 15) as f64));
        src.set_style(r, 1, date_sid);
        src.set(r, 2, c_num((r * 10) as f64));
        src.set(r, 3, c_val(Value::Bool(r % 2 == 0)));
    }
    wb.sheets[0] = src;
    wb.sheets.push(Sheet::new("Pivot"));

    let spec = PivotSpec2 {
        // Whole-column source A1:H1048576
        source: (0, 0, 1_048_575, 7),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: Some("SumAmt".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = pivot_engine::PivotTableModel::new(
        "WholeColPivot".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        1,
        (0, 0),
        spec,
    );
    let computed = pivot_engine::compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    let rect = pivot_engine::write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        (0, 0),
        &computed,
        &model,
    );
    model.rect = rect;
    model.last_meta = computed.meta;

    let (def_xml, rec_xml, tbl_xml) =
        pivot_parts2::build_model_wb(&wb, &model, 1, "WholeColPivot", "sheetcore")
            .expect("build_model_wb");

    // 1. worksheetSource ref MUST preserve the user's whole-column range A1:H1048576.
    assert!(
        def_xml.contains(r#"ref="A1:H1048576""#),
        "expected whole-col worksheetSource ref preserved, got: {}",
        &def_xml[..def_xml.len().min(600)]
    );
    // 2. Trailing empty rows beyond row 120 MUST be trimmed, while interior blank rows 10, 50, 100 remain.
    assert!(
        def_xml.contains(r#"recordCount="120""#),
        "expected trimmed recordCount=120, got: {}",
        &def_xml[..def_xml.len().min(600)]
    );
    assert!(
        rec_xml.contains(r#"count="120""#),
        "expected pivotCacheRecords count=120"
    );
    // All 120 records emitted (rows 10, 50, 100 are interior blanks within populated extent,
    // while the ~1,048,455 trailing blank rows beyond row 120 are trimmed).
    let recs: Vec<&str> = rec_xml.split("<r>").skip(1).collect();
    assert_eq!(recs.len(), 120, "expected exactly 120 <r> records");
    // Interior blank rows (1-indexed rows 10, 50, 100 -> 0-indexed records 9, 49, 99) match each other
    // and differ from populated records.
    assert_eq!(recs[9], recs[49]);
    assert_eq!(recs[9], recs[99]);
    assert_ne!(recs[9], recs[0]);

    // 3. Warm last_meta vs cold empty last_meta must produce byte-identical XML.
    let mut cold_model = model.clone();
    cold_model.last_meta.row_kinds.clear();
    let (def2, rec2, tbl2) =
        pivot_parts2::build_model_wb(&wb, &cold_model, 1, "WholeColPivot", "sheetcore")
            .expect("build_model_wb cold");
    assert_eq!(def_xml, def2);
    assert_eq!(rec_xml, rec2);
    assert_eq!(tbl_xml, tbl2);
}

#[test]
fn rank4_collate_ascii_fast_path_exact_ordering_and_specials() {
    use std::cmp::Ordering;

    // Basic ASCII + case + punctuation + digits + CJK ordering (matches Windows zh-CN / Excel).
    assert_eq!(collate::cmp_pinyin("a", "A"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("A", "b"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("ORD-000001", "ORD-000002"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("ORD-000002", "ORD-000010"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("ab", "a'b"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("a'b", "a-b"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("a-b", "ac"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("A", "张"), Ordering::Less);
    assert_eq!(collate::cmp_pinyin("李", "张"), Ordering::Less);

    // Long ASCII strings (>60 bytes stack path and >4096 bytes fallback path) must remain strictly ordered.
    let long_a = format!("{}-001", "A".repeat(80));
    let long_b = format!("{}-002", "A".repeat(80));
    assert_eq!(collate::cmp_pinyin(&long_a, &long_b), Ordering::Less);
    let huge_a = format!("{}a", "x".repeat(4200));
    let huge_b = format!("{}b", "x".repeat(4200));
    assert_eq!(collate::cmp_pinyin(&huge_a, &huge_b), Ordering::Less);

    // SortKeyCache must match `collate::sort_key` identically across repeated hits.
    let mut cache = collate::SortKeyCache::with_capacity(16);
    for s in ["ORD-000001", "aA-B", "A-bC", "a'-b", "华东", "华北", "ORD-000001", "华东"] {
        assert_eq!(cache.get_or_compute(s), collate::sort_key(s).as_slice());
    }
}

#[test]
fn rank4_sort_axis_and_multi_parity_including_noop_and_compact() {
    use sheetcore::model::{CellRef, Sheet};
    use sheetcore::notes::Note;

    // 2,500 rows x 10 cols = 25,000 cells (> 16,384 compact threshold for plan_large_sort_axis)
    let mut sh = Sheet::new("SortParity");
    let regions = ["华南", "华东", "华北", "西南"];
    for r in 0u32..2_500 {
        let key_num = ((r * 7919) % 2_500) as f64;
        sh.set(r, 0, c_text(regions[(r as usize) % regions.len()]));
        sh.set(r, 1, c_num(key_num));
        sh.set(r, 2, c_formula(format!("=B{}+1", r + 1), Value::Number(key_num + 1.0)));
        for c in 3u32..10 {
            sh.set(r, c, c_num((r * 10 + c) as f64));
        }
        sh.set_style(r, 1, ((r % 5) + 1) as u16);
        if r % 250 == 0 {
            sh.notes.insert(
                CellRef::new(r, 0),
                Note { r, c: 0, text: format!("note-{r}"), author: "qa".into() },
            );
        }
    }
    let range = (0, 0, 2_499, 9);

    // 1. plan_sort_axis + RowChanges::apply vs manual cell-by-cell delta application
    let ch = sort_filter::plan_sort_axis(&sh, 0, range, 1, true, false).unwrap();
    assert!(!ch.deltas.is_empty());
    let mut sh_fast = sh.clone();
    ch.apply(&mut sh_fast);

    let mut sh_manual = sh.clone();
    for d in &ch.deltas {
        sh_manual.set(d.row, d.col, d.after.clone());
        sh_manual.set_style(d.row, d.col, d.after_style);
    }
    ch.notes.apply_on_sheet(&mut sh_manual, true);

    for r in 0u32..2_500 {
        for c in 0u32..10 {
            assert_eq!(sh_fast.get(r, c), sh_manual.get(r, c), "cell ({r},{c})");
            assert_eq!(sh_fast.style_of(r, c), sh_manual.style_of(r, c), "style ({r},{c})");
            assert_eq!(
                sh_fast.notes.get(&CellRef::new(r, c)),
                sh_manual.notes.get(&CellRef::new(r, c)),
                "note ({r},{c})"
            );
        }
    }
    // Applying `before` deltas + note undo restores exact original sheet.
    for d in &ch.deltas {
        sh_fast.set(d.row, d.col, d.before.clone());
        sh_fast.set_style(d.row, d.col, d.before_style);
    }
    ch.notes.apply_on_sheet(&mut sh_fast, false);
    for r in [0u32, 1, 250, 1234, 2499] {
        for c in 0u32..10 {
            assert_eq!(sh_fast.get(r, c), sh.get(r, c), "revert ({r},{c})");
            assert_eq!(sh_fast.style_of(r, c), sh.style_of(r, c), "revert style ({r},{c})");
            assert_eq!(
                sh_fast.notes.get(&CellRef::new(r, c)),
                sh.notes.get(&CellRef::new(r, c)),
                "revert note ({r},{c})"
            );
        }
    }

    // 2. plan_large_sort_axis: Compact when unsorted, empty Cells (no-op) when already sorted!
    let mut sh_large = sh.clone();
    let plan = sort_filter::plan_large_sort_axis(&sh_large, 0, range, 1, true, false).unwrap();
    assert!(matches!(plan, MultiSortPlan::Compact(_)));
    if let MultiSortPlan::Compact(c) = plan {
        c.apply_to_sheet(&mut sh_large);
    }
    for r in [0u32, 1, 500, 1999, 2499] {
        assert_eq!(sh_large.value_ref(r, 1).as_ref(), &Value::Number(r as f64));
        assert_eq!(sh_large.get(r, 2), sh_manual.get(r, 2));
        assert_eq!(
            sh_large.notes.get(&CellRef::new(r, 0)),
            sh_manual.notes.get(&CellRef::new(r, 0))
        );
    }
    // Already sorted -> 0 moves -> empty Cells plan!
    let noop_plan = sort_filter::plan_large_sort_axis(&sh_large, 0, range, 1, true, false).unwrap();
    match noop_plan {
        MultiSortPlan::Cells(d) => assert!(d.deltas.is_empty(), "expected 0 deltas on already-sorted sheet"),
        MultiSortPlan::Compact(_) => panic!("expected empty Cells no-op on already-sorted sheet"),
    }

    // 3. plan_large_sort_multi_with_context Pinyin parity & no-op when already sorted
    let keys = vec![
        SortKey { col: 0, asc: true, ignore_case: true, mode: SortMode::Pinyin },
        SortKey { col: 1, asc: true, ignore_case: true, mode: SortMode::Default },
    ];
    let mut sh_m1 = sh.clone();
    let moved = sort_multi(&mut sh_m1, range, &keys, false);
    assert!(moved > 0);

    let mut sh_m2 = sh.clone();
    let mplan = plan_large_sort_multi_with_context(&sh_m2, None, None, 0, range, &keys, false, false)
        .unwrap();
    match mplan {
        MultiSortPlan::Compact(c) => {
            c.apply_to_sheet(&mut sh_m2);
        }
        MultiSortPlan::Cells(d) => d.apply(&mut sh_m2),
    }
    for r in [0u32, 1, 624, 625, 1250, 2499] {
        assert_eq!(sh_m1.value_ref(r, 0).as_ref(), sh_m2.value_ref(r, 0).as_ref());
        assert_eq!(sh_m1.value_ref(r, 1).as_ref(), sh_m2.value_ref(r, 1).as_ref());
    }
    // Re-running on already sorted `sh_m2` MUST short-circuit to empty Cells!
    let mplan_noop = plan_large_sort_multi_with_context(&sh_m2, None, None, 0, range, &keys, false, false)
        .unwrap();
    match mplan_noop {
        MultiSortPlan::Cells(d) => assert!(d.deltas.is_empty()),
        MultiSortPlan::Compact(_) => panic!("expected no-op empty Cells when already sorted"),
    }
}

#[test]
fn rank4_autofilter_choices_and_dates_colors_parity() {
    use sheetcore::formula::ErrKind;
    use sheetcore::model::{DateSystem, Sheet};
    use sheetcore::style::{CellStyle, StyleTable};

    let mut sh = Sheet::new("Filter");
    sh.set(0, 0, c_text("NumText"));
    sh.set(0, 1, c_text("Mixed"));
    sh.set(0, 2, c_text("Dates"));

    // Col 0: pure numeric strings (13-digit + negative + decimal)
    sh.set(1, 0, c_text("1000000000005"));
    sh.set(2, 0, c_text("-42"));
    sh.set(3, 0, c_text("1000000000001"));
    sh.set(4, 0, c_text("3.5"));
    sh.set(5, 0, c_text("1000000000001")); // dup

    let (choices0, is_num0) = FilterColumn::new(&sh, (0, 0, 5, 2), 0).choices();
    assert!(is_num0);
    assert_eq!(choices0, vec!["-42", "3.5", "1000000000001", "1000000000005"]);

    // Col 1: mixed numbers, text, bool, error, blank
    sh.set(1, 1, c_num(10.0));
    sh.set(2, 1, c_text("Alpha"));
    sh.set(3, 1, c_val(Value::Bool(true)));
    sh.set(4, 1, c_val(Value::Error(ErrKind::Div0)));
    // row 5 left blank
    let (choices1, is_num1) = FilterColumn::new(&sh, (0, 0, 5, 2), 1).choices();
    assert!(!is_num1);
    assert_eq!(choices1, vec!["", "10", "#DIV/0!", "Alpha", "TRUE"]);

    // Col 2: uniform date style on page 0 + mixed fill color
    let mut styles = StyleTable::new();
    let date_sid = styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        fill: Some([255, 240, 200]),
        ..CellStyle::default()
    });
    for r in 1u32..=5 {
        sh.set(r, 2, c_num(45658.0 + r as f64)); // 2025-01-02..06
        sh.set_style(r, 2, date_sid);
    }
    let meta = sort_filter::collect_column_dates_and_colors(
        &sh,
        &styles,
        DateSystem::D1900,
        (0, 0, 5, 2),
        2,
    );
    assert_eq!(meta.dates.get(&2025).and_then(|m| m.get(&1)).map(|d| d.len()), Some(5));
    assert!(meta.fill_colors.contains(&Some([255, 240, 200])));
}

#[test]
fn rank5_search_precompiled_wildcard_style_cache_and_multisheet_parallel() {
    use sheetcore::model::{Sheet, Workbook};
    use sheetcore::style::CellStyle;

    let mut wb = Workbook::new_blank();
    let custom_lit_sid = wb.styles.intern(CellStyle {
        format: "\"华东\"0".into(),
        ..CellStyle::default()
    });
    let date_sid = wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    let text_prefix_sid = wb.styles.intern(CellStyle {
        format: "\"前缀\"@".into(),
        ..CellStyle::default()
    });
    let plain_num_sid = wb.styles.intern(CellStyle {
        format: "0.00".into(),
        ..CellStyle::default()
    });

    // Build 6 sheets totaling > 10,000 cells to exercise multi-sheet parallel path!
    wb.sheets.clear();
    for si in 0..6u32 {
        let mut sh = Sheet::new(format!("S{si}"));
        for r in 0u32..400 {
            sh.set(r, 0, c_num((si * 1000 + r) as f64));
            sh.set_style(r, 0, plain_num_sid);
            sh.set(r, 1, c_text(if r % 2 == 0 { "East" } else { "West" }));
            sh.set(r, 2, c_text(&format!("202{}-Q{}", r % 6, (r % 4) + 1)));
            sh.set(r, 3, c_num(45658.0)); // 2025-01-01
            sh.set_style(r, 3, date_sid);
            sh.set(r, 4, c_text("Alpha*Beta?Tilde~End"));
        }
        // Special cells on each sheet
        sh.set(0, 5, c_num(42.0));
        sh.set_style(0, 5, custom_lit_sid); // renders as "华东42"
        sh.set(1, 5, c_text("项目"));
        sh.set_style(1, 5, text_prefix_sid); // renders as "前缀项目"
        sh.set(2, 5, c_text("Σigma"));
        wb.sheets.push(sh);
    }

    let cancel = AtomicBool::new(false);

    // 1. Custom literal numeric format `"华东"0` MUST still match "华东"
    let opts_plain = SearchOpts::default();
    let hits_huadong = search::scoped_hits(
        &wb,
        None,
        &[],
        &search::normalize_needle("华东", &opts_plain),
        &opts_plain,
        SearchOrder::RowMajor,
        &cancel,
    );
    assert_eq!(hits_huadong.len(), 6);
    for (i, h) in hits_huadong.iter().enumerate() {
        assert_eq!((h.sheet, h.row, h.col), (i, 0, 5));
    }

    // 2. Date-formatted number MUST match "2025-01-01"
    let hits_date = search::scoped_hits(
        &wb,
        None,
        &[],
        &search::normalize_needle("2025-01-01", &opts_plain),
        &opts_plain,
        SearchOrder::RowMajor,
        &cancel,
    );
    assert_eq!(hits_date.len(), 6 * 400);

    // 3. DictText with non-verbatim format `"前缀"@` MUST match "前缀"
    let hits_prefix = search::scoped_hits(
        &wb,
        None,
        &[],
        &search::normalize_needle("前缀", &opts_plain),
        &opts_plain,
        SearchOrder::RowMajor,
        &cancel,
    );
    assert_eq!(hits_prefix.len(), 6);

    // 4. Wildcard edge cases: `*`, `?`, escaped `~*`, `~?`, `~~`, Unicode case-folding `σ`
    let opts_wc = SearchOpts {
        use_wildcards: true,
        whole_cell: true,
        ..SearchOpts::default()
    };
    let hits_esc = search::scoped_hits(
        &wb,
        None,
        &[],
        &search::normalize_needle("alpha~*beta~?tilde~~*", &opts_wc),
        &opts_wc,
        SearchOrder::RowMajor,
        &cancel,
    );
    assert_eq!(hits_esc.len(), 6 * 400);

    let hits_greek = search::scoped_hits(
        &wb,
        None,
        &[],
        &search::normalize_needle("σ?gma", &opts_wc),
        &opts_wc,
        SearchOrder::RowMajor,
        &cancel,
    );
    assert_eq!(hits_greek.len(), 6);

    // 5. Exact RowMajor & ColumnMajor ordering parity across parallel multi-sheet scan vs per-sheet oracle
    let opts_wc_part = SearchOpts {
        use_wildcards: true,
        ..SearchOpts::default()
    };
    let needle_wc = search::normalize_needle("202?*", &opts_wc_part);
    let row_hits = search::scoped_hits(&wb, None, &[], &needle_wc, &opts_wc_part, SearchOrder::RowMajor, &cancel);
    let mut oracle_row = Vec::new();
    for si in 0..wb.sheets.len() {
        oracle_row.extend(search::hits_in_sheet(&wb, si, &needle_wc, &opts_wc_part, SearchOrder::RowMajor));
    }
    assert_eq!(row_hits, oracle_row, "parallel multi-sheet RowMajor must match per-sheet oracle");
    assert_eq!(row_hits.len(), 6 * 800 + 16); // col 2 + col 3 + numeric "202*" matches in col 0
    assert!(row_hits.windows(2).all(|w| (w[0].sheet, w[0].row, w[0].col) < (w[1].sheet, w[1].row, w[1].col)));

    let col_hits = search::scoped_hits(&wb, None, &[], &needle_wc, &opts_wc_part, SearchOrder::ColumnMajor, &cancel);
    let mut oracle_col = Vec::new();
    for si in 0..wb.sheets.len() {
        oracle_col.extend(search::hits_in_sheet(&wb, si, &needle_wc, &opts_wc_part, SearchOrder::ColumnMajor));
    }
    assert_eq!(col_hits, oracle_col, "parallel multi-sheet ColumnMajor must match per-sheet oracle");
    assert!(col_hits.windows(2).all(|w| (w[0].sheet, w[0].col, w[0].row) < (w[1].sheet, w[1].col, w[1].row)));
}

#[test]
fn rank6_pivot_engine_parallel_chunks_all_aggs_and_filters() {
    use sheetcore::model::Sheet;
    use sheetcore::pivot_engine::{AxisFieldExt, FieldSortMode};
    use sheetcore::style::{CellStyle, StyleTable};

    // 10,000 rows (~40 pages >= 32 parallel threshold!) to exercise parallel chunk aggregation & merge.
    let mut styles = StyleTable::new();
    let date_sid = styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default()
    });
    let mut sh = Sheet::new("BigSrc");
    sh.set(0, 0, c_text("Region"));
    sh.set(0, 1, c_text("Cat"));
    sh.set(0, 2, c_text("Date"));
    sh.set(0, 3, c_text("Val"));
    sh.set(0, 4, c_text("Qty"));

    // Deliberate non-alphabetical first appearance order to test FieldSortMode::Source across chunks!
    let regions = ["West", "East", "North", "South"];
    let cats = ["B", "A"];
    let mut expected_sum = 0.0f64;
    let mut expected_count = 0usize;
    let mut expected_vals = Vec::new();
    for r in 1u32..=10_000 {
        let reg = regions[((r - 1) as usize) % 4];
        let cat = cats[((r - 1) as usize) % 2];
        let v = ((r % 10) + 1) as f64;
        let q = 2.0f64;
        sh.set(r, 0, c_text(reg));
        sh.set(r, 1, c_text(cat));
        sh.set(r, 2, c_num(45658.0 + (r % 60) as f64)); // Jan-Mar 2025
        sh.set_style(r, 2, date_sid);
        sh.set(r, 3, c_num(v));
        sh.set(r, 4, c_num(q));
        if reg != "South" {
            expected_sum += v;
            expected_count += 1;
            expected_vals.push(v);
        }
    }
    expected_vals.sort_by(f64::total_cmp);
    let expected_median = if expected_vals.len() % 2 == 1 {
        expected_vals[expected_vals.len() / 2]
    } else {
        (expected_vals[expected_vals.len() / 2 - 1] + expected_vals[expected_vals.len() / 2]) * 0.5
    };

    let spec = PivotSpec2 {
        source: (0, 0, 10_000, 4),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![
            ValueField { col: 3, agg: Agg::Sum, label: Some("Sum".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Avg, label: Some("Avg".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Min, label: Some("Min".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Max, label: Some("Max".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Count, label: Some("Cnt".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::DistinctCount, label: Some("Dist".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Median, label: Some("Med".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::StdDev, label: Some("Std".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 4, agg: Agg::Product, label: Some("Prod".into()), show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = pivot_engine::PivotTableModel::new(
        "ParallelPivot".into(),
        "BigSrc".into(),
        None,
        1,
        (0, 0),
        spec,
    );
    let mut ext0 = AxisFieldExt::default();
    ext0.sort = FieldSortMode::Source;
    ext0.hidden_items = vec!["South".into()];
    model.options.row_ext = vec![ext0];
    model.options.calc_fields.push(("Ratio".into(), "Val / Qty".into()));

    let computed = pivot_engine::compute_table_with_styles(&sh, &styles, &model);
    // Source order must preserve exact first-appearance order: West, East, North (South hidden).
    let detail_labels: Vec<String> = computed
        .grid
        .rows
        .iter()
        .take(computed.grid.rows.len().saturating_sub(1))
        .map(|row| row[0].display())
        .collect();
    assert_eq!(detail_labels, vec!["West", "East", "North"]);

    // Verify grand total row values (Sum, Avg, Min, Max, Cnt, Dist, Med, Std, Prod, Ratio).
    let grand_row = computed.grid.rows.last().expect("grand total row");
    // Last 10 columns are the Grand Total columns for the 9 value fields + 1 calc field.
    let gt = &grand_row[grand_row.len() - 10..];
    match &gt[0] {
        Value::Number(n) => assert!((n - expected_sum).abs() < 1e-6, "sum {n} vs {expected_sum}"),
        other => panic!("expected Sum number, got {other:?}"),
    }
    match &gt[1] {
        Value::Number(n) => assert!((n - (expected_sum / expected_count as f64)).abs() < 1e-6),
        other => panic!("expected Avg number, got {other:?}"),
    }
    assert_eq!(gt[2], Value::Number(1.0)); // Min
    assert_eq!(gt[3], Value::Number(10.0)); // Max
    assert_eq!(gt[4], Value::Number(expected_count as f64)); // Count
    assert_eq!(gt[5], Value::Number(10.0)); // DistinctCount (1..=10)
    match &gt[6] {
        Value::Number(n) => assert!((n - expected_median).abs() < 1e-6, "median {n} vs {expected_median}"),
        other => panic!("expected Median, got {other:?}"),
    }
    match &gt[7] {
        Value::Number(n) => assert!(n.is_finite() && *n > 2.5 && *n < 3.2, "stddev {n}"),
        other => panic!("expected StdDev, got {other:?}"),
    }
    // Calc field `Val / Qty` = expected_sum / (expected_count * 2.0)
    match &gt[9] {
        Value::Number(n) => {
            let want = expected_sum / (expected_count as f64 * 2.0);
            assert!((n - want).abs() < 1e-6, "calc ratio {n} vs {want}");
        }
        other => panic!("expected calc ratio, got {other:?}"),
    }

    // Distinct items (plain + grouped by Month) & profile_source_fields
    let dist_reg = pivot_engine::distinct_field_items_with_styles(
        &sh,
        Some(&styles),
        (0, 0, 10_000, 4),
        0,
        &GroupBy::None,
    );
    assert_eq!(dist_reg.len(), 4);
    let dist_months = pivot_engine::distinct_field_items_with_styles(
        &sh,
        Some(&styles),
        (0, 0, 10_000, 4),
        2,
        &GroupBy::Month,
    );
    assert_eq!(dist_months.len(), 3); // 2025-01, 2025-02, 2025-03

    let prof = pivot_engine::profile_source_fields(&sh, &styles, (0, 0, 10_000, 4));
    assert_eq!(prof.len(), 5);
    assert_eq!(prof[0].kind, pivot_engine::FieldKind::Text);
    assert_eq!(prof[2].kind, pivot_engine::FieldKind::Date);
    assert_eq!(prof[3].kind, pivot_engine::FieldKind::Numeric);
    assert_eq!(prof[3].min_num, Some(1.0));
    assert_eq!(prof[3].max_num, Some(10.0));
}
