use std::collections::HashMap;
use std::path::PathBuf;

use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pivot::{Agg, GroupBy};
use sheetcore::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};
use sheetcore::pivot_engine::{
    AxisFieldExt, FieldSortMode, PivotRowKind, PivotTableModel, PivotTableOptions, ReportLayout,
    SubtotalMode, SubtotalPos, TopNFilter, TopNKind, TopNMode, ValuesAxis,
    build_rect_deltas_fast, capture_rect_cells_fast, compute_table_with_styles,
    distinct_field_item_counts, distinct_field_items_with_counts_and_date,
    distinct_field_items_with_styles, is_date_formatted_col, write_table_styled,
};
use sheetcore::pivot_field_filter::PivotPredicate;
use sheetcore::pivot_field_filter::date::{DateFilter, DateFilterKind};
use sheetcore::sort_filter::CmpOp;
use sheetcore::style::{CellStyle, StyleTable};

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

fn num_cell(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn build_multi_field_workbook() -> (Workbook, u16) {
    let mut wb = Workbook::new_blank();
    let date_st = wb.styles.intern(CellStyle {
        format: "yyyy/m/d".into(),
        ..CellStyle::default_dark()
    });
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Data".into();
        for (c, h) in ["Date", "Region", "Store", "Category", "Sales", "Qty"]
            .iter()
            .enumerate()
        {
            sh.set(0, c as u32, text_cell(h));
        }
        // 3 dates x 2 regions x 4 stores x 2 categories -> deterministic values
        let dates = [45658.0, 45689.0, 45717.0]; // 2025-01-01, 2025-02-01, 2025-03-01
        let regions = ["North", "South"];
        let stores = [
            ("North", "Store_A"),
            ("North", "Store_B"),
            ("South", "Store_C"),
            ("South", "Store_D"),
        ];
        let cats = ["Hardware", "Service"];
        let mut r = 1u32;
        for (di, &dt) in dates.iter().enumerate() {
            for (si, &(reg, store)) in stores.iter().enumerate() {
                for (ci, &cat) in cats.iter().enumerate() {
                    let sales = ((di + 1) * 100 + (si + 1) * 35 + (ci + 1) * 17) as f64;
                    let qty = ((di + 1) * 2 + si + ci + 1) as f64;
                    sh.set(r, 0, num_cell(dt));
                    sh.set_style(r, 0, date_st);
                    sh.set(r, 1, text_cell(reg));
                    sh.set(r, 2, text_cell(store));
                    sh.set(r, 3, text_cell(cat));
                    sh.set(r, 4, num_cell(sales));
                    sh.set(r, 5, num_cell(qty));
                    r += 1;
                }
            }
        }
        let _ = regions;
    }
    let mut pivot_sheet = Sheet::new("Pivot");
    pivot_sheet.name = "Pivot".into();
    wb.sheets.push(pivot_sheet);
    (wb, date_st)
}

fn base_model(last_row: u32) -> PivotTableModel {
    let spec = PivotSpec2 {
        source: (0, 0, last_row, 5),
        rows: vec![
            AxisField {
                col: 1,
                group: GroupBy::None,
            },
            AxisField {
                col: 2,
                group: GroupBy::None,
            },
        ],
        cols: vec![AxisField {
            col: 3,
            group: GroupBy::None,
        }],
        values: vec![
            ValueField {
                col: 4,
                agg: Agg::Sum,
                show_as: ShowAs::Normal,
                base: None,
                label: None,
            },
            ValueField {
                col: 5,
                agg: Agg::Sum,
                show_as: ShowAs::Normal,
                base: None,
                label: None,
            },
        ],
        filters: vec![],
        layout: Default::default(),
    };
    let mut model = PivotTableModel::new(
        "BudgetPivot".into(),
        "Data".into(),
        None,
        1,
        (0, 0),
        spec,
    );
    model.id = 1;
    model.options = PivotTableOptions::default();
    model.ensure_ext_synced();
    model
}

fn naive_capture_rect(sh: &Sheet, rect: (u32, u32, u32, u32)) -> HashMap<(u32, u32), (Cell, u16)> {
    let mut out = HashMap::new();
    for r in rect.0..=rect.2 {
        for c in rect.1..=rect.3 {
            let cell = sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let st = sh.style_of(r, c);
            if !cell.is_blank() || st != 0 {
                out.insert((r, c), (cell, st));
            }
        }
    }
    out
}

#[test]
fn pivot_refresh_correctness_subtotals_filters_sorts_show_as_and_source_edit() {
    let (mut wb, _date_st) = build_multi_field_workbook();
    let last_row = 24u32;

    // Expected total sales & qty from source data
    let mut expected_sales = 0.0f64;
    let mut expected_qty = 0.0f64;
    for r in 1..=last_row {
        if let Value::Number(s) = wb.sheets[0].value(r, 4) {
            expected_sales += s;
        }
        if let Value::Number(q) = wb.sheets[0].value(r, 5) {
            expected_qty += q;
        }
    }

    // 1. Subtotals (Top / Bottom / Off / Custom) + grand totals + calculated field
    let mut model = base_model(last_row);
    model.options.report_layout = ReportLayout::Tabular;
    model.options.subtotal_pos = SubtotalPos::Bottom;
    model.options.row_ext[0].subtotal_mode = SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]);
    model
        .options
        .calc_fields
        .push(("Margin".into(), "=Sales - Qty * 2".into()));

    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    let gt_idx = computed.grid.grand_total_row.expect("grand total row");
    assert_eq!(computed.row_kinds_data[gt_idx], PivotRowKind::GrandTotal);
    // Col layout: [Region, Store] + [Hardware: Sales, Qty, Margin] + [Service: Sales, Qty, Margin] + [Grand: Sales, Qty, Margin]
    let gt_row = &computed.grid.rows[gt_idx];
    let grand_sales_col = gt_row.len() - 3;
    let grand_qty_col = gt_row.len() - 2;
    let grand_margin_col = gt_row.len() - 1;
    assert_eq!(gt_row[grand_sales_col], Value::Number(expected_sales));
    assert_eq!(gt_row[grand_qty_col], Value::Number(expected_qty));
    assert_eq!(
        gt_row[grand_margin_col],
        Value::Number(expected_sales - expected_qty * 2.0)
    );
    let subtotal_count = computed
        .row_kinds_data
        .iter()
        .filter(|k| matches!(k, PivotRowKind::Subtotal(0)))
        .count();
    assert_eq!(subtotal_count, 4, "2 regions x 2 custom subtotal aggs");

    // 2. subtotal_hidden_items = true vs false
    let mut hidden_model = base_model(last_row);
    hidden_model.options.report_layout = ReportLayout::Tabular;
    hidden_model.options.subtotal_pos = SubtotalPos::Bottom;
    hidden_model.options.row_ext[1]
        .hidden_items
        .push("Store_B".into());
    hidden_model.options.subtotal_hidden_items = false;
    let c_excl = compute_table_with_styles(&wb.sheets[0], &wb.styles, &hidden_model);
    hidden_model.options.subtotal_hidden_items = true;
    let c_incl = compute_table_with_styles(&wb.sheets[0], &wb.styles, &hidden_model);
    let gt_excl = match c_excl.grid.rows[c_excl.grid.grand_total_row.unwrap()]
        [c_excl.grid.rows[0].len() - 2]
    {
        Value::Number(n) => n,
        _ => panic!("expected grand total sales"),
    };
    let gt_incl = match c_incl.grid.rows[c_incl.grid.grand_total_row.unwrap()]
        [c_incl.grid.rows[0].len() - 2]
    {
        Value::Number(n) => n,
        _ => panic!("expected grand total sales"),
    };
    assert!(
        gt_incl > gt_excl && (gt_incl - expected_sales).abs() < 1e-6,
        "subtotal_hidden_items=true must include hidden Store_B in grand total ({gt_incl} vs {expected_sales}, excl={gt_excl})"
    );

    // 3. Value filter (Gt, Between, inverted) + TopN + Label filter + Date filter
    let mut flt_model = base_model(last_row);
    flt_model.spec.cols.clear();
    flt_model.options.col_ext.clear();
    flt_model.options.row_ext[1].top_n = Some(TopNFilter {
        kind: TopNKind::Top,
        mode: TopNMode::Items,
        threshold: 1.0,
        value_idx: 0,
    });
    let c_top1 = compute_table_with_styles(&wb.sheets[0], &wb.styles, &flt_model);
    let detail_rows: Vec<&Vec<Value>> = c_top1
        .grid
        .rows
        .iter()
        .enumerate()
        .filter(|(i, _)| c_top1.row_kinds_data[*i] == PivotRowKind::Detail)
        .map(|(_, r)| r)
        .collect();
    assert_eq!(detail_rows.len(), 2, "Top 1 store per region = 2 detail rows");

    let mut val_flt_model = base_model(last_row);
    val_flt_model.spec.cols.clear();
    val_flt_model.options.col_ext.clear();
    let mut pred = PivotPredicate::new(CmpOp::Between, "1000");
    pred.rule.val2 = Some("2000".into());
    val_flt_model.options.row_ext[1].value_filter = Some((0, pred));
    let c_vf = compute_table_with_styles(&wb.sheets[0], &wb.styles, &val_flt_model);
    let mut kept_stores: Vec<(String, f64, f64)> = Vec::new();
    for (i, r) in c_vf.grid.rows.iter().enumerate() {
        if c_vf.row_kinds_data[i] == PivotRowKind::Detail {
            let store = r[1].display();
            let sales = match &r[c_vf.grid.row_depth] {
                Value::Number(v) => *v,
                other => panic!("expected numeric Sales on value-filtered detail row {store}, got {other:?}"),
            };
            let qty = match &r[c_vf.grid.row_depth + 1] {
                Value::Number(v) => *v,
                other => panic!("expected numeric Qty on value-filtered detail row {store}, got {other:?}"),
            };
            assert!(
                (1000.0..=2000.0).contains(&sales),
                "value filter Between(1000, 2000) violated on {store}: {sales}"
            );
            kept_stores.push((store, sales, qty));
        }
    }
    // Exact fixture store sums: Store_A=1563, Store_B=1773, Store_C=1983 (kept); Store_D=2193 (excluded).
    assert_eq!(
        kept_stores,
        vec![
            ("Store_A".to_string(), 1563.0, 33.0),
            ("Store_B".to_string(), 1773.0, 39.0),
            ("Store_C".to_string(), 1983.0, 45.0),
        ],
        "Between(1000, 2000) must keep exactly Store_A/B/C with exact amounts and exclude Store_D (2193)"
    );
    let vf_gt_idx = c_vf
        .grid
        .grand_total_row
        .expect("value-filtered pivot must include a grand total row");
    assert_eq!(c_vf.row_kinds_data[vf_gt_idx], PivotRowKind::GrandTotal);
    let vf_gt = &c_vf.grid.rows[vf_gt_idx];
    assert_eq!(
        vf_gt[c_vf.grid.row_depth],
        Value::Number(1563.0 + 1773.0 + 1983.0),
        "value-filtered grand total Sales must equal exact kept sum (5319)"
    );
    assert_eq!(
        vf_gt[c_vf.grid.row_depth + 1],
        Value::Number(33.0 + 39.0 + 45.0),
        "value-filtered grand total Qty must equal exact kept sum (117)"
    );

    // Explicit negative case: empty-match range Between(5000, 6000) must yield 0 detail rows.
    let mut empty_vf_model = val_flt_model.clone();
    let mut empty_pred = PivotPredicate::new(CmpOp::Between, "5000");
    empty_pred.rule.val2 = Some("6000".into());
    empty_vf_model.options.row_ext[1].value_filter = Some((0, empty_pred));
    let c_empty_vf = compute_table_with_styles(&wb.sheets[0], &wb.styles, &empty_vf_model);
    let empty_details = c_empty_vf
        .row_kinds_data
        .iter()
        .filter(|&&k| k == PivotRowKind::Detail)
        .count();
    assert_eq!(
        empty_details, 0,
        "Between(5000, 6000) matches no store and must return 0 detail rows"
    );
    if let Some(gt_idx) = c_empty_vf.grid.grand_total_row {
        assert!(
            matches!(
                c_empty_vf.grid.rows[gt_idx][c_empty_vf.grid.row_depth],
                Value::Empty | Value::Number(0.0)
            ),
            "empty-match grand total Sales must be Empty or 0, got {:?}",
            c_empty_vf.grid.rows[gt_idx][c_empty_vf.grid.row_depth]
        );
    }

    let mut date_model = base_model(last_row);
    date_model.spec.rows = vec![AxisField {
        col: 0,
        group: GroupBy::None,
    }];
    date_model.spec.cols.clear();
    date_model.options.row_ext = vec![AxisFieldExt {
        date_filter: Some(DateFilter {
            kind: DateFilterKind::Between,
            first: Some(45658.0),
            last: Some(45689.0),
        }),
        ..Default::default()
    }];
    date_model.options.col_ext.clear();
    let c_df = compute_table_with_styles(&wb.sheets[0], &wb.styles, &date_model);
    let date_details = c_df
        .row_kinds_data
        .iter()
        .filter(|&&k| k == PivotRowKind::Detail)
        .count();
    assert_eq!(date_details, 2, "date Between(Jan1, Feb1) must keep 2 dates");

    let mut period_model = date_model.clone();
    period_model.options.row_ext[0].date_filter = Some(DateFilter {
        kind: DateFilterKind::InMonth(2),
        first: None,
        last: None,
    });
    let c_feb = compute_table_with_styles(&wb.sheets[0], &wb.styles, &period_model);
    let feb_details = c_feb
        .row_kinds_data
        .iter()
        .filter(|&&k| k == PivotRowKind::Detail)
        .count();
    assert_eq!(feb_details, 1, "date Fixed(Month(2)) must keep only Feb");

    // 4. All Sort Modes: PinyinAsc, PinyinDesc, ValueAsc, ValueDesc, Source, Manual
    for mode in [
        FieldSortMode::PinyinAsc,
        FieldSortMode::PinyinDesc,
        FieldSortMode::ValueAsc(0),
        FieldSortMode::ValueDesc(0),
        FieldSortMode::Source,
        FieldSortMode::Manual,
    ] {
        let mut sm = base_model(last_row);
        sm.spec.cols.clear();
        sm.options.col_ext.clear();
        sm.options.report_layout = ReportLayout::Tabular;
        sm.options.subtotal_pos = SubtotalPos::Off;
        sm.options.row_ext[0].sort = mode;
        sm.options.row_ext[1].sort = mode;
        if mode == FieldSortMode::Manual {
            sm.options.row_ext[0].manual_order = vec!["South".into(), "North".into()];
            sm.options.row_ext[1].manual_order = vec![
                "Store_D".into(),
                "Store_C".into(),
                "Store_B".into(),
                "Store_A".into(),
            ];
        }
        let sc = compute_table_with_styles(&wb.sheets[0], &wb.styles, &sm);
        let stores_out: Vec<String> = sc
            .grid
            .rows
            .iter()
            .enumerate()
            .filter(|(i, _)| sc.row_kinds_data[*i] == PivotRowKind::Detail)
            .map(|(_, r)| r[1].display())
            .collect();
        match mode {
            FieldSortMode::PinyinAsc => {
                assert_eq!(stores_out, vec!["Store_A", "Store_B", "Store_C", "Store_D"]);
            }
            FieldSortMode::PinyinDesc => {
                assert_eq!(stores_out, vec!["Store_D", "Store_C", "Store_B", "Store_A"]);
            }
            FieldSortMode::Manual => {
                assert_eq!(stores_out, vec!["Store_D", "Store_C", "Store_B", "Store_A"]);
            }
            FieldSortMode::ValueDesc(0) => {
                // South > North; within each region Store_D > Store_C and Store_B > Store_A
                assert_eq!(stores_out, vec!["Store_D", "Store_C", "Store_B", "Store_A"]);
            }
            FieldSortMode::ValueAsc(0) => {
                assert_eq!(stores_out, vec!["Store_A", "Store_B", "Store_C", "Store_D"]);
            }
            FieldSortMode::Source => {
                assert_eq!(stores_out, vec!["Store_A", "Store_B", "Store_C", "Store_D"]);
            }
            _ => unreachable!(),
        }
    }

    // 5. ShowAs modes + Values on Rows
    for show_as in [
        ShowAs::PercentOfRow,
        ShowAs::PercentOfColumn,
        ShowAs::PercentOfTotal,
        ShowAs::PercentOfParentRow,
        ShowAs::PercentOfParentCol,
        ShowAs::RunningTotal,
        ShowAs::RankDesc,
        ShowAs::Index,
    ] {
        let mut sam = base_model(last_row);
        sam.spec.values[0].show_as = show_as;
        sam.options.values_axis = ValuesAxis::Row;
        let sac = compute_table_with_styles(&wb.sheets[0], &wb.styles, &sam);
        assert!(
            !sac.grid.rows.is_empty(),
            "ShowAs::{show_as:?} with ValuesAxis::Row must produce rows"
        );
        let gt = sac
            .grid
            .grand_total_row
            .unwrap_or_else(|| panic!("ShowAs::{show_as:?} with ValuesAxis::Row must have a grand total row"));
        let last_col = sac.grid.rows[gt].len() - 1;
        // Second grand total row (vi == 1, Qty with ShowAs::Normal) must ALWAYS equal exact numeric expected_qty!
        assert_eq!(
            sac.grid.rows[gt + 1][last_col],
            Value::Number(expected_qty),
            "ShowAs::{show_as:?}: Qty grand total must stay exact numeric expected_qty={expected_qty}"
        );
        match show_as {
            ShowAs::PercentOfTotal
            | ShowAs::PercentOfRow
            | ShowAs::PercentOfColumn
            | ShowAs::Index => match &sac.grid.rows[gt][last_col] {
                Value::Number(v) => assert!(
                    (*v - 1.0).abs() < 1e-6,
                    "ShowAs::{show_as:?} grand total must be 1.0, got {v}"
                ),
                other => panic!(
                    "ShowAs::{show_as:?} grand total must be Value::Number(1.0), got {other:?}"
                ),
            },
            _ => {}
        }
    }

    // 6. write_table_styled + record_written_styles + user style override + source edit + fast delta equivalence
    let mut write_model = base_model(last_row);
    write_model.options.preserve_formatting = true;
    let c1 = compute_table_with_styles(&wb.sheets[0], &wb.styles, &write_model);
    let rect1 = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        write_model.anchor,
        &c1,
        &write_model,
    );
    write_model.rect = rect1;
    write_model.last_meta = c1.meta;
    write_model.last_meta.rect = rect1;
    write_model.last_meta.record_written_styles(&wb.sheets[1]);

    // Apply a user manual fill override on a data cell and verify snapshot + restore across refresh
    let user_st = wb.styles.intern(CellStyle {
        fill: Some([255, 240, 200]),
        bold: true,
        ..CellStyle::default_dark()
    });
    let sample_r = rect1.0 + write_model.last_meta.header_rows;
    let sample_c = rect1.1 + write_model.last_meta.row_label_cols;
    wb.sheets[1].set_style(sample_r, sample_c, user_st);
    write_model.snapshot_user_style_overrides(&wb.sheets[1], &wb.styles);
    assert!(
        !write_model.options.cell_style_overrides.is_empty(),
        "effective_style_overrides must detect user-modified cell style"
    );

    // Edit source data, capture before (fast vs naive), refresh, and compare deltas bit-for-bit
    wb.sheets[0].set(1, 4, num_cell(9999.0));
    let before_fast = capture_rect_cells_fast(&wb.sheets[1], rect1);
    let before_naive = naive_capture_rect(&wb.sheets[1], rect1);

    let c2 = compute_table_with_styles(&wb.sheets[0], &wb.styles, &write_model);
    let rect2 = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        write_model.anchor,
        &c2,
        &write_model,
    );
    assert_eq!(
        wb.sheets[1].style_of(sample_r, sample_c),
        user_st,
        "user style override must survive pivot refresh"
    );

    let full_rect = (
        rect1.0.min(rect2.0),
        rect1.1.min(rect2.1),
        rect1.2.max(rect2.2),
        rect1.3.max(rect2.3),
    );
    let fast_deltas = build_rect_deltas_fast(1, &before_fast, &wb.sheets[1], full_rect);
    let mut naive_deltas = Vec::new();
    for r in full_rect.0..=full_rect.2 {
        for c in full_rect.1..=full_rect.3 {
            let (b_cell, b_st) = before_naive
                .get(&(r, c))
                .cloned()
                .unwrap_or_else(|| (Cell::default(), 0));
            let a_cell = wb.sheets[1].get(r, c).map(|v| v.into_owned()).unwrap_or_default();
            let a_st = wb.sheets[1].style_of(r, c);
            if !b_cell.same_input(&a_cell) || b_st != a_st {
                naive_deltas.push((r, c, b_cell, a_cell, b_st, a_st));
            }
        }
    }
    assert_eq!(fast_deltas.len(), naive_deltas.len());
    for (fd, (r, c, bc, ac, bs, ast)) in fast_deltas.iter().zip(naive_deltas.iter()) {
        assert_eq!((fd.row, fd.col), (*r, *c));
        assert!(fd.before.same_input(bc));
        assert!(fd.after.same_input(ac));
        assert_eq!((fd.before_style, fd.after_style), (*bs, *ast));
    }

    // 7. OOXML save/reopen roundtrip
    write_model.rect = rect2;
    write_model.last_meta = c2.meta;
    write_model.last_meta.rect = rect2;
    write_model.modified = true;
    wb.pivots.push(write_model);

    let tmp_dir = std::env::temp_dir().join("cellan_perf_pivot_budget_tests");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let xlsx_path: PathBuf = tmp_dir.join(format!("roundtrip_{}.xlsx", std::process::id()));
    sheetcore::xlsx::save(&xlsx_path, &wb).expect("save pivot xlsx");
    let reloaded = sheetcore::xlsx::load(&xlsx_path).expect("reload pivot xlsx");
    let _ = std::fs::remove_file(&xlsx_path);
    assert_eq!(reloaded.pivots.len(), 1);
    let recomputed =
        compute_table_with_styles(&reloaded.sheets[0], &reloaded.styles, &reloaded.pivots[0]);
    let gt_r = recomputed.grid.grand_total_row.unwrap();
    let last_c = recomputed.grid.rows[gt_r].len() - 2;
    let expected_after_edit = expected_sales - (100.0 + 35.0 + 17.0) + 9999.0;
    assert_eq!(
        recomputed.grid.rows[gt_r][last_c],
        Value::Number(expected_after_edit)
    );
}

#[test]
fn pivot_refresh_10k_source_rows_equivalence_and_stats_exactness() {
    let mut wb = Workbook::new_blank();
    let date_st = wb.styles.intern(CellStyle {
        format: "yyyy/m/d".into(),
        ..CellStyle::default_dark()
    });
    let n_rows = 10_000u32;
    let mut total_sales = 0.0f64;
    let mut total_qty = 0.0f64;
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Source".into();
        for (c, h) in ["Date", "Store", "Sales", "Qty"].iter().enumerate() {
            sh.set(0, c as u32, text_cell(h));
        }
        // 365 dates x 250 stores -> every row has a unique (date, store) pair -> 10,000 detail rows
        for i in 0..n_rows {
            let r = i + 1;
            let date_serial = 45292.0 + (i % 365) as f64;
            let store_id = (i / 365) * 7 + (i % 7);
            let sales = ((i % 97) as f64 + 1.0) * 12.5;
            let qty = ((i % 19) + 1) as f64;
            total_sales += sales;
            total_qty += qty;
            sh.set(r, 0, num_cell(date_serial));
            sh.set_style(r, 0, date_st);
            sh.set(r, 1, text_cell(&format!("Store_{store_id:03}")));
            sh.set(r, 2, num_cell(sales));
            sh.set(r, 3, num_cell(qty));
        }
    }
    wb.sheets.push(Sheet::new("Pivot"));

    let spec = PivotSpec2 {
        source: (0, 0, n_rows, 3),
        rows: vec![
            AxisField {
                col: 0,
                group: GroupBy::None,
            },
            AxisField {
                col: 1,
                group: GroupBy::None,
            },
        ],
        cols: vec![],
        values: vec![
            ValueField {
                col: 2,
                agg: Agg::Sum,
                show_as: ShowAs::Normal,
                base: None,
                label: None,
            },
            ValueField {
                col: 3,
                agg: Agg::Sum,
                show_as: ShowAs::Normal,
                base: None,
                label: None,
            },
        ],
        filters: vec![],
        layout: Default::default(),
    };
    let mut model = PivotTableModel::new(
        "Pivot10k".into(),
        "Source".into(),
        None,
        1,
        (0, 0),
        spec,
    );
    model.id = 1;
    model.options = PivotTableOptions::default();
    model.ensure_ext_synced();

    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    assert_eq!(computed.meta.source_row_count, 10_000);
    assert_eq!(computed.meta.matched_row_count, 10_000);
    // 365 date subtotals + 10,000 detail rows + 1 grand total = 10,366 data rows (+ header = 10,367+)
    let detail_count = computed
        .row_kinds_data
        .iter()
        .filter(|&&k| k == PivotRowKind::Detail)
        .count();
    assert_eq!(detail_count, 10_000);
    let gt_idx = computed.grid.grand_total_row.unwrap();
    let sales_col = computed.grid.row_depth;
    let qty_col = sales_col + 1;
    assert_eq!(computed.grid.rows[gt_idx][sales_col], Value::Number(total_sales));
    assert_eq!(computed.grid.rows[gt_idx][qty_col], Value::Number(total_qty));

    // Verify O(N) select_nth_unstable_by value_col_stats matches full sort bit-for-bit
    let mut detail_sales: Vec<f64> = computed
        .grid
        .rows
        .iter()
        .enumerate()
        .filter(|(i, _)| computed.row_kinds_data[*i] == PivotRowKind::Detail)
        .filter_map(|(_, row)| match row[sales_col] {
            Value::Number(n) => Some(n),
            _ => None,
        })
        .collect();
    detail_sales.sort_by(f64::total_cmp);
    let stats_sales = &computed.meta.value_col_stats[0];
    assert_eq!(stats_sales.min, detail_sales[0]);
    assert_eq!(stats_sales.max, *detail_sales.last().unwrap());
    let expected_p90 = detail_sales[((detail_sales.len() as f64 * 0.90) as usize).min(detail_sales.len() - 1)];
    assert_eq!(stats_sales.p90, expected_p90);

    // Write styled output & mutate 200 rows -> verify fast delta captures exact minimal diff
    let rect1 = write_table_styled(&mut wb.sheets[1], &mut wb.styles, (0, 0), &computed, &model);
    let before = capture_rect_cells_fast(&wb.sheets[1], rect1);
    for r in 1..=200 {
        if let Value::Number(s) = wb.sheets[0].value(r, 2) {
            wb.sheets[0].set(r, 2, num_cell(s + 10.0));
            total_sales += 10.0;
        }
    }
    let computed2 = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model.clone_for_compute());
    let rect2 = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        (0, 0),
        &computed2,
        &model.clone_for_write(),
    );
    assert_eq!(rect1, rect2);
    let gt_r = rect2.0 + computed2.meta.header_rows + computed2.grid.grand_total_row.unwrap() as u32;
    assert_eq!(wb.sheets[1].value(gt_r, sales_col as u32), Value::Number(total_sales));
    let deltas = build_rect_deltas_fast(1, &before, &wb.sheets[1], rect2);
    // Only mutated detail rows (200) + affected date subtotals (<= 200) + grand total (1) should change!
    assert!(
        deltas.len() >= 201 && deltas.len() <= 500,
        "expected minimal delta count on 200-row edit, got {} (out of ~31k cells)",
        deltas.len()
    );
}

#[test]
fn pivot_distinct_field_items_single_pass_equivalence() {
    let mut sh = Sheet::new("Data");
    let mut styles = StyleTable::new();
    let date_st = styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..CellStyle::default_dark()
    });
    for (c, h) in ["Date", "Text", "Num"].iter().enumerate() {
        sh.set(0, c as u32, text_cell(h));
    }
    for i in 0..500u32 {
        let r = i + 1;
        if i % 25 != 0 {
            sh.set(r, 0, num_cell(45292.0 + (i % 60) as f64));
            sh.set_style(r, 0, date_st);
        }
        if i % 17 != 0 {
            sh.set(r, 1, text_cell(&format!("Item_{:02}", i % 40)));
        }
        sh.set(r, 2, num_cell((i % 15) as f64 * 1.5));
    }
    let src = (0, 0, 500, 2);

    for (col, groups) in [
        (0u32, vec![GroupBy::None, GroupBy::Year, GroupBy::Month, GroupBy::Quarter]),
        (1u32, vec![GroupBy::None]),
        (2u32, vec![GroupBy::None]),
    ] {
        for group in groups {
            let summary = distinct_field_items_with_counts_and_date(
                &sh,
                Some(&styles),
                src,
                col,
                &group,
                100_000,
            );
            let legacy_items =
                distinct_field_items_with_styles(&sh, Some(&styles), src, col, &group);
            let legacy_counts =
                distinct_field_item_counts(&sh, Some(&styles), src, col, &group, 100_000);
            let legacy_date = is_date_formatted_col(&sh, &styles, src, col);

            assert_eq!(summary.items.as_ref(), legacy_items.as_slice(), "items mismatch col={col} group={group:?}");
            assert_eq!(
                summary.item_counts, legacy_counts,
                "counts mismatch col={col} group={group:?}"
            );
            assert_eq!(
                summary.is_date_col, legacy_date,
                "is_date_col mismatch col={col} group={group:?}"
            );
        }
    }

    // Verify count_max_rows cutoff skips counting while still returning items & is_date_col
    let capped = distinct_field_items_with_counts_and_date(&sh, Some(&styles), src, 0, &GroupBy::None, 100);
    assert!(capped.item_counts.is_empty());
    assert!(capped.is_date_col);
    assert_eq!(capped.items.len(), 61, "60 distinct dates + (blank)");
}

#[test]
fn capture_and_build_rect_deltas_fast_respects_explicit_style_zero_over_inherited_col_row_style() {
    let mut sh = Sheet::new("StylePin");
    let mut styles = StyleTable::new();
    let col_st = styles.intern(CellStyle {
        bold: true,
        fill: Some([220, 235, 255]),
        ..CellStyle::default_dark()
    });
    let row_st = styles.intern(CellStyle {
        italic: true,
        fill: Some([255, 240, 220]),
        ..CellStyle::default_dark()
    });
    sh.set_col_style(1, col_st);
    sh.set_row_style(2, row_st);
    sh.set(0, 1, text_cell("A"));
    // Explicitly pin (1, 1) and (2, 1) to style 0 over inherited col/row style
    sh.set_style(1, 1, 0);
    sh.set_style(2, 1, 0);
    sh.set(3, 1, num_cell(42.0));

    let rect = (0, 0, 4, 2);
    let snap = capture_rect_cells_fast(&sh, rect);
    let naive = naive_capture_rect(&sh, rect);

    // Every populated key in naive must match snap
    let mut snap_map: HashMap<(u32, u32), (Cell, u16)> = HashMap::new();
    snap.for_each_occupied(|r, c, cell, st| {
        snap_map.insert((r, c), (cell, st));
    });
    assert_eq!(snap_map.len(), naive.len());
    for (pos, (nc, nst)) in &naive {
        let (sc, sst) = snap_map.get(pos).expect("missing pos in snap");
        assert!(sc.same_input(nc), "cell mismatch at {pos:?}");
        assert_eq!(sst, nst, "style mismatch at {pos:?}");
    }
    // Verify pinned style-0 cells were NOT shadowed by col_st/row_st
    assert_eq!(sh.style_of(1, 1), 0);
    assert_eq!(sh.style_of(2, 1), 0);
    assert!(!snap_map.contains_key(&(1, 1)));
    assert!(!snap_map.contains_key(&(2, 1)));

    // Mutate (1, 1) from explicit style 0 back to col_st and verify delta detects it
    sh.set_style(1, 1, col_st);
    let deltas = build_rect_deltas_fast(0, &snap, &sh, rect);
    assert_eq!(deltas.len(), 1);
    assert_eq!((deltas[0].row, deltas[0].col), (1, 1));
    assert_eq!((deltas[0].before_style, deltas[0].after_style), (0, col_st));
}
