use super::*;
use crate::model::Cell;
use crate::pivot_multi::FilterField;
use crate::sync::{MAX_COLS, MAX_ROWS};
use PivotCapacityError::{MemoryBudget, SheetBoundary};

thread_local! {
    // Distinct column maps, entries in those maps, real and fallback row entries.
    static DENOMINATORS: std::cell::Cell<Option<[usize; 4]>> = const { std::cell::Cell::new(None) };
}

pub(super) fn observe_parent_totals(cols: &[ParentColumnTotals], rows: usize, fallback: usize) {
    DENOMINATORS.with(|sample| {
        if sample.get().is_none() { return }
        let mut seen = std::collections::HashSet::new();
        let entries = cols.iter().flatten().filter(|m| seen.insert(Arc::as_ptr(m)))
            .map(|m| m.len()).sum();
        sample.set(Some([seen.len(), entries, rows, fallback]));
    });
}

#[test]
fn parent_percentages_share_value_rows_and_skip_empty_denominators() {
    let measure = |sheet: &Sheet, model: &PivotTableModel| {
        DENOMINATORS.with(|d| d.set(Some([usize::MAX; 4])));
        let result = compute_table(sheet, model);
        let counts = DENOMINATORS.with(|d| d.take().unwrap());
        result.check_capacity().unwrap();
        (result.grid.rows, counts)
    };
    let (mut sheet, mut model) = diagonal(3, &[], &[0, 1]);
    model.ensure_ext_synced();
    model.options.subtotal_pos = SubtotalPos::Off;
    model.options.row_grand_totals = false;
    model.options.col_grand_totals = false;
    model.options.values_axis = ValuesAxis::Row;
    let mut normal = model.spec.values[0].clone();
    normal.label = Some("Raw".into());
    model.spec.values[0].show_as = ShowAs::PercentOfParentCol;
    model.spec.values.push(normal);
    model.ensure_ext_synced();
    let (grid, cost) = measure(&sheet, &model);
    assert_eq!(cost, [1, 3, 0, 0], "one shared map and only one value field needs ratios");
    assert_eq!(grid.len(), 2);
    assert_eq!(grid[0].iter().filter(|v| **v == Value::Number(1.0)).count(), 3);
    assert!(grid[1].contains(&Value::Number(3.0)));
    sheet.set(2, 2, Cell { value: Value::Number(0.0), formula: None });
    let (grid, _) = measure(&sheet, &model);
    assert!(grid[0].contains(&Value::Error(crate::formula::ErrKind::Div0)));
    assert!(grid[1].contains(&Value::Number(0.0)));

    let (mut sheet, mut model) = diagonal(3, &[0, 1], &[3]);
    sheet.set(0, 3, Cell { value: Value::text("Report"), formula: None });
    for i in 1..=3 {
        sheet.set(i, 3, Cell { value: Value::text(format!("C{i}")), formula: None });
    }
    model.spec.source.3 = 3;
    model.spec.values[0].show_as = ShowAs::PercentOfParentRow;
    model.ensure_ext_synced();
    model.options.report_layout = ReportLayout::Tabular;
    model.options.subtotal_pos = SubtotalPos::Off;
    model.options.row_grand_totals = false;
    model.options.col_grand_totals = false;
    let (grid, cost) = measure(&sheet, &model);
    assert_eq!(cost, [0, 0, 3, 0], "no duplicate true denominators or keys for six holes");
    assert_eq!(grid.len(), 3);
    assert_eq!(grid.iter().flatten().filter(|v| **v == Value::Number(1.0)).count(), 3);
    assert_eq!(grid.iter().flatten().filter(|v| **v == Value::Empty).count(), 6);
}

fn diagonal(n: u32, rows: &[u32], cols: &[u32]) -> (Sheet, PivotTableModel) {
    let mut sheet = Sheet::new("Data");
    for (col, name) in ["Account", "Reference", "Amount"].into_iter().enumerate() {
        sheet.set(0, col as u32, Cell { value: Value::text(name), formula: None });
    }
    for i in 1..=n {
        let account = match i {
            1 => "East".to_owned(),
            2 => "West".to_owned(),
            _ => format!("A{i}"),
        };
        sheet.set(i, 0, Cell { value: Value::text(account), formula: None });
        sheet.set(i, 1, Cell { value: Value::text(format!("B{i}")), formula: None });
        sheet.set(i, 2, Cell { value: Value::Number(i as f64), formula: None });
    }
    let fields = |cols: &[u32]| cols.iter().copied().map(AxisField::plain).collect();
    let model = PivotTableModel::new(
        "Summary".into(), sheet.name.clone(), Some(sheet.identity), 1, (0, 0),
        PivotSpec2 {
            source: (0, 0, n, 2),
            rows: fields(rows),
            cols: fields(cols),
            values: vec![ValueField {
                col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    (sheet, model)
}

fn rejected(result: &ComputedPivot, model: &PivotTableModel, why: PivotCapacityError) {
    assert_eq!(result.check_capacity(), Err(why));
    assert_eq!(result.meta.anchor, model.anchor);
    assert_eq!(result.meta.rect, model.rect);
    assert!(result.meta.row_kinds.is_empty() && result.row_kinds_data.is_empty());
    assert!(result.grid.headers.is_empty() && result.grid.rows.is_empty());
}

#[test]
fn diagonal_1200_fits_but_sheet_edge_and_dense_bytes_fail_without_writing() {
    use std::mem::size_of;
    let header_bytes = size_of::<Vec<String>>() + 512 * size_of::<String>();
    let row_bytes = size_of::<Vec<Value>>() + 512 * size_of::<Value>();
    let at_limit = (PIVOT_LAYOUT_BYTES - header_bytes) / row_bytes;
    check_layout_bytes(512, 1, 0, at_limit, false, 0, 0).unwrap();
    assert_eq!(check_layout_bytes(512, 1, 0, at_limit + 1, false, 0, 0), Err(MemoryBudget));
    let (sheet, mut model) = diagonal(1200, &[0], &[1]);
    let table = compute_table(&sheet, &model);
    table.check_capacity().unwrap();
    assert_eq!(table.grid.rows.iter().map(Vec::len).sum::<usize>(), 1_443_602);
    assert_eq!(table.grid.rows.iter().flatten().filter(|v| matches!(v, Value::Empty)).count(), 1_438_800);
    assert_eq!(table.grid.rows.last().unwrap().last(), Some(&Value::Number(720_600.0)));
    assert_eq!(table.meta.rect, (0, 0, 1202, 1201));
    drop(table);

    model.anchor = (MAX_ROWS - 1202, MAX_COLS - 1202);
    model.rect = (3, 4, 4, 5);
    model.last_meta.anchor = (3, 4);
    model.last_meta.label_merges.push((0, 0, 0, 1));
    let failed = compute_table(&sheet, &model);
    rejected(&failed, &model, SheetBoundary);
    let mut out = Sheet::new("Report");
    out.set(3, 4, Cell { value: Value::Number(99.0), formula: None });
    out.merges = vec![(3, 4, 3, 5)].into();
    let old_merges = out.merges.clone();
    let old_dirty = out.merges_dirty;
    let mut styles = StyleTable::new();
    let old_styles = styles.len();
    assert_eq!(write_table_styled(&mut out, &mut styles, model.anchor, &failed, &model), model.rect);
    assert!(old_merges.ptr_eq(&out.merges));
    assert_eq!(out.merges_dirty, old_dirty);
    assert_eq!(out.value(3, 4), Value::Number(99.0));
    assert_eq!(styles.len(), old_styles);

    let (sheet, mut model) = diagonal(1700, &[0], &[1]);
    check_layout_bytes(1702, 2, 0, 1701, false, 0, 0).unwrap();
    model.spec.values[0].show_as = ShowAs::PercentOfRow;
    rejected(&compute_table(&sheet, &model), &model, MemoryBudget);
    let (sheet, model) = diagonal(2400, &[0], &[1]);
    rejected(&compute_table(&sheet, &model), &model, MemoryBudget);
}

#[test]
fn empty_paths_and_grid_must_fit_one_layout_before_expansion() {
    use std::mem::size_of;
    let header = size_of::<Vec<String>>() + 4 * size_of::<String>();
    let row = size_of::<Vec<Value>>() + 4 * size_of::<Value>();
    let available = PIVOT_LAYOUT_BYTES - header - 2 * row;
    check_layout_bytes(4, 1, 0, 2, false, 0, available).unwrap();
    assert_eq!(check_layout_bytes(4, 1, 0, 2, false, 0, available + 1), Err(MemoryBudget));

    // 仅 92 条源记录。补齐三层后，路径和网格分别都能放下，但二者同时存活。
    let (sheet, mut model) = diagonal(92, &[0, 1, 2], &[]);
    model.options.report_layout = ReportLayout::Tabular;
    model.options.subtotal_pos = SubtotalPos::Off;
    model.options.row_ext[1].show_all_items = true;
    model.options.row_ext[2].show_all_items = true;
    let leaves = 92_usize.pow(3);
    let paths = (leaves - 92) * (size_of::<Vec<String>>() + 3 * size_of::<String>());
    assert!(paths < PIVOT_LAYOUT_BYTES);
    check_layout_bytes(4, 1, 0, leaves + 1, false, 0, 0).unwrap();
    assert_eq!(check_layout_bytes(4, 1, 0, leaves + 1, false, 0, paths), Err(MemoryBudget));
    rejected(&compute_table(&sheet, &model), &model, MemoryBudget);
}

#[test]
fn grouped_empty_columns_above_ten_thousand_are_complete_or_rejected() {
    use crate::pivot_field_filter::PivotPredicate;
    use crate::sort_filter::CmpOp;
    let (mut sheet, mut model) = diagonal(2, &[], &[1]);
    sheet.set(1, 1, Cell { value: Value::Number(0.5), formula: None });
    sheet.set(2, 1, Cell { value: Value::Number(10_000.5), formula: None });
    let buckets = |end| GroupBy::BoundedBucket {
        start: 0.0, end, step: 1.0, auto_start: false, auto_end: false,
    };
    model.spec.cols[0].group = buckets(10_001.0);
    model.options.col_ext[0].show_all_items = true;
    model.anchor.1 = MAX_COLS - 10_003;
    let exact = compute_table(&sheet, &model);
    exact.check_capacity().unwrap();
    assert_eq!(exact.meta.body_cols, 10_003);
    assert_eq!(exact.meta.rect.3, MAX_COLS - 1);
    assert!(exact.meta.col_paths_by_grid_col.iter().flatten().any(|path| path[0] == "9999~10000"));
    assert_eq!(exact.grid.rows[0].last(), Some(&Value::Number(3.0)));
    drop(exact);
    model.anchor.1 += 1;
    rejected(&compute_table(&sheet, &model), &model, SheetBoundary);
    model.options.col_ext[0].show_all_items = false;
    assert_eq!(compute_table(&sheet, &model).meta.body_cols, 4);

    // 原始区间数超列界，但只有一个分组满足标签筛选。
    model.options.col_ext[0].show_all_items = true;
    model.spec.cols[0].group = buckets(16_500.0);
    model.options.col_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Eq, "0*"));
    let filtered = compute_table(&sheet, &model);
    filtered.check_capacity().unwrap();
    assert_eq!(filtered.meta.body_cols, 3);
}

#[test]
fn unrepresentable_groups_reject_each_filter_page_without_dropping_empty_items() {
    let (sheet, mut base) = diagonal(2, &[], &[2]);
    base.spec.cols[0].group = GroupBy::BoundedBucket {
        start: 0.0, end: 4_000_000.0, step: 1.0, auto_start: false, auto_end: false,
    };
    base.options.col_ext[0].show_all_items = true;
    base.spec.filters = vec![FilterField { col: 0, keep: vec![] }];
    let pages: Vec<_> = ["East", "West"].into_iter().enumerate().map(|(i, name)| {
        let mut page = base.clone();
        page.spec.filters[0].keep.push(name.to_owned());
        page.anchor = (2, i as u32);
        page
    }).collect();
    let batch = compute_filter_pages_with_styles(&sheet, None, &base, 0, &pages);
    assert_eq!(batch.len(), pages.len());
    for (computed, page) in batch.iter().zip(&pages) {
        rejected(computed, page, SheetBoundary);
        rejected(&compute_table(&sheet, page), page, SheetBoundary);
    }

    // 筛选后无法仅按列数拒绝的场景仍要限制候选分组开销；排名层不需要枚举空项。
    base.options.col_ext[0].hidden_items.push("4~5".into());
    rejected(&compute_table(&sheet, &base), &base, MemoryBudget);
    base.options.col_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 1, 0));
    assert_eq!(compute_table(&sheet, &base).meta.body_cols, 3);
}

#[test]
fn empty_columns_charge_leaves_custom_subtotals_value_slots_and_grand_total() {
    let (sheet, mut model) = diagonal(800, &[], &[0, 1]);
    model.options.subtotal_pos = SubtotalPos::Off;
    let plain = compute_table(&sheet, &model);
    plain.check_capacity().unwrap();
    assert_eq!(plain.meta.body_cols, 802);
    model.options.col_ext[1].show_all_items = true;
    rejected(&compute_table(&sheet, &model), &model, SheetBoundary);
    model.options.col_ext[1].show_all_items = false;
    assert_eq!(compute_table(&sheet, &model).grid, plain.grid);

    let (sheet, mut model) = diagonal(2, &[], &[0, 1]);
    model.spec.values.push(ValueField { agg: Agg::Count, ..model.spec.values[0].clone() });
    model.ensure_ext_synced();
    model.options.col_ext[1].show_all_items = true;
    model.options.col_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Count]));
    // 2×2 叶子、每个父项 2 个分类汇总、总计 1 个，每个槽放 2 个值。
    model.anchor = (MAX_ROWS - 5, MAX_COLS - 18);
    let exact = compute_table(&sheet, &model);
    exact.check_capacity().unwrap();
    assert_eq!(exact.meta.body_cols, 18);
    assert_eq!((exact.meta.rect.2, exact.meta.rect.3), (MAX_ROWS - 1, MAX_COLS - 1));
    model.anchor.1 += 1;
    rejected(&compute_table(&sheet, &model), &model, SheetBoundary);
    model.options.row_grand_totals = false;
    assert_eq!(compute_table(&sheet, &model).meta.body_cols, 16);
    model.options.row_grand_totals = true;
    model.options.collapsed_cols = vec![vec!["East".to_owned()]];
    let folded = compute_table(&sheet, &model);
    folded.check_capacity().unwrap();
    assert_eq!(folded.meta.body_cols, 12);
}

fn exact_edge(sheet: &Sheet, model: &PivotTableModel) {
    let plain = compute_table(sheet, model);
    plain.check_capacity().unwrap();
    let mut at = model.clone();
    at.anchor = (MAX_ROWS - 1 - plain.meta.rect.2, MAX_COLS - 1 - plain.meta.rect.3);
    let exact = compute_table(sheet, &at);
    exact.check_capacity().unwrap();
    assert_eq!((exact.meta.rect.2, exact.meta.rect.3), (MAX_ROWS - 1, MAX_COLS - 1));
    assert_eq!(exact.grid, plain.grid);
    at.anchor.0 += 1;
    rejected(&compute_table(sheet, &at), &at, SheetBoundary);
    at.anchor.0 -= 1;
    at.anchor.1 += 1;
    rejected(&compute_table(sheet, &at), &at, SheetBoundary);
}

#[test]
fn row_projection_counts_empty_items_page_width_value_positions_and_calculated_items() {
    let (sheet, mut model) = diagonal(2, &[0, 1], &[]);
    model.spec.values.push(ValueField { agg: Agg::Count, ..model.spec.values[0].clone() });
    model.spec.filters = vec![FilterField { col: 0, keep: vec![] }, FilterField { col: 1, keep: vec![] }];
    model.ensure_ext_synced();
    model.options.page_over_then_down = true;
    model.options.row_ext[1].show_all_items = true;
    model.options.row_ext[0].blank_line = true;
    model.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Count]));
    model.options.values_axis = ValuesAxis::Row;
    for layout in [ReportLayout::Tabular, ReportLayout::Outline, ReportLayout::Compact] {
        model.options.report_layout = layout;
        for pos in [0, 1, 2] {
            model.options.values_pos = Some(pos);
            exact_edge(&sheet, &model);
        }
    }
    let (sheet, mut model) = diagonal(2, &[0], &[]);
    model.options.calc_items = vec![("Combined".to_owned(), "East + West".to_owned())];
    // SUM expands a referenced item as a regular member before aggregation.
    // AVG computes it from the two aggregated rows during layout instead.
    let expanded = compute_table(&sheet, &model);
    assert_eq!(expanded.row_kinds_data[2], PivotRowKind::Detail);
    assert_eq!(expanded.grid.rows[2], vec![Value::text("Combined"), Value::Number(3.0)]);
    assert_eq!(expanded.grid.rows[3][1], Value::Number(6.0));
    exact_edge(&sheet, &model);
    model.spec.values[0].agg = Agg::Avg;
    let late = compute_table(&sheet, &model);
    assert!(late.row_kinds_data.contains(&PivotRowKind::CalcItem));
    assert_eq!(late.row_kinds_data[2], PivotRowKind::CalcItem);
    assert_eq!(late.grid.rows[2], expanded.grid.rows[2]);
    assert_eq!(late.grid.rows[3][1], Value::Number(1.5));
    exact_edge(&sheet, &model);
    model.spec.values.push(ValueField { agg: Agg::Count, ..model.spec.values[0].clone() });
    model.ensure_ext_synced();
    model.options.values_axis = ValuesAxis::Row;
    model.options.report_layout = ReportLayout::Compact;
    let values = compute_table(&sheet, &model);
    assert_eq!(values.row_kinds_data.iter().filter(|&&k| k == PivotRowKind::CalcItem).count(), 2);
    exact_edge(&sheet, &model);
    model.spec.values[0].agg = Agg::Sum;
    exact_edge(&sheet, &model);
}

#[test]
fn filter_pages_preserve_rejected_page_identity_and_other_page_results() {
    let (sheet, mut base) = diagonal(4, &[], &[1]);
    base.spec.filters = vec![FilterField { col: 0, keep: vec![] }];
    let pages: Vec<_> = ["East", "West", "A3", "A4"].into_iter().enumerate().map(|(i, name)| {
        let mut page = base.clone();
        page.spec.filters[0].keep.push(name.to_owned());
        page.anchor = if i == 1 { (MAX_ROWS - 1, 2) } else { (3, i as u32) };
        page
    }).collect();
    let styles = StyleTable::new();
    for n in [2, 4] {
        let batch = compute_filter_pages_with_styles(&sheet, Some(&styles), &base, 0, &pages[..n]);
        assert_eq!(batch.len(), n);
        for (i, computed) in batch.iter().enumerate() {
            let single = compute_table_with_styles(&sheet, &styles, &pages[i]);
            if i == 1 {
                rejected(computed, &pages[i], SheetBoundary);
                rejected(&single, &pages[i], SheetBoundary);
            } else {
                computed.check_capacity().unwrap();
                assert_eq!(computed.meta.anchor, pages[i].anchor);
                assert_eq!(computed.grid, single.grid);
            }
        }
    }
}

fn measured_layout(sheet: &Sheet, model: &PivotTableModel, passes: (usize, usize)) -> ComputedPivot {
    use crate::pivot_row_layout::LAYOUT_PASSES;
    LAYOUT_PASSES.with(|p| p.set((0, 0)));
    let computed = compute_table(sheet, model);
    assert_eq!(LAYOUT_PASSES.with(|p| p.get()), passes);
    computed
}

#[test]
fn visible_row_layout_checks_weighted_subtotals_and_blanks_before_allocating() {
    let (sheet, mut model) = diagonal(2, &[0, 1], &[]);
    model.spec.values.push(ValueField { agg: Agg::Count, ..model.spec.values[0].clone() });
    model.ensure_ext_synced();
    model.options.report_layout = ReportLayout::Outline;
    model.options.values_axis = ValuesAxis::Row;
    model.options.values_pos = Some(2);
    model.options.row_ext[0].blank_line = true;
    model.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Count]));
    // 每组 1 标题 + 3 明细行 + 2×2 小计 + 1 空行，另有 2 行总计。
    let open = measured_layout(&sheet, &model, (0, 1));
    open.check_capacity().unwrap();
    assert_eq!(open.grid.rows.len(), 20);

    model.options.collapsed_rows = vec![vec!["East".into()]];
    model.anchor.0 = MAX_ROWS - 15;
    let folded = measured_layout(&sheet, &model, (1, 1));
    folded.check_capacity().unwrap();
    assert_eq!(folded.grid.rows.len(), 14);
    assert_eq!(folded.meta.rect.2, MAX_ROWS - 1);
    assert_eq!(folded.row_kinds_data.iter().filter(|&&k| k == PivotRowKind::Blank).count(), 2);
    model.anchor.0 += 1;
    rejected(&measured_layout(&sheet, &model, (1, 0)), &model, SheetBoundary);
}

#[test]
fn visible_column_layout_counts_value_slots_and_rejects_before_materialization() {
    let (sheet, mut model) = diagonal(2, &[], &[0, 1]);
    model.spec.values.push(ValueField { agg: Agg::Count, ..model.spec.values[0].clone() });
    model.ensure_ext_synced();
    model.options.col_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Count]));
    model.anchor.1 = MAX_COLS - 14;
    let exact = measured_layout(&sheet, &model, (0, 1));
    exact.check_capacity().unwrap();
    assert_eq!(exact.meta.body_cols, 14);
    assert_eq!(exact.meta.rect.3, MAX_COLS - 1);
    model.anchor.1 += 1;
    rejected(&measured_layout(&sheet, &model, (1, 0)), &model, SheetBoundary);

    model.options.col_ext[0].collapsed_items.push("East".into());
    model.anchor.1 = MAX_COLS - 10;
    let folded = measured_layout(&sheet, &model, (1, 1));
    folded.check_capacity().unwrap();
    assert_eq!(folded.meta.body_cols, 10);
    assert_eq!(folded.meta.rect.3, MAX_COLS - 1);
    model.anchor.1 += 1;
    rejected(&measured_layout(&sheet, &model, (1, 0)), &model, SheetBoundary);
}

#[test]
fn axis_memory_preflight_accepts_folded_fit_and_preserves_sheet_error_priority() {
    use crate::pivot_row_layout::{LAYOUT_PASSES, axis_layout};
    use std::mem::size_of;
    let (_, mut model) = diagonal(2, &[0, 1], &[]);
    model.options.report_layout = ReportLayout::Tabular;
    model.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Count]));
    let paths = [vec!["East".into(), "B1".into()], vec!["West".into(), "B2".into()]];
    let reserved = PIVOT_LAYOUT_BYTES - 4 * (size_of::<Vec<Value>>() + size_of::<Value>());
    let plan = |model: &PivotTableModel, limit| {
        LAYOUT_PASSES.with(|p| p.set((0, 0)));
        axis_layout(&paths, model, false, 1, limit, |rows| {
            check_layout_bytes(1, 0, 0, rows, false, 0, reserved)
        })
    };
    assert!(matches!(plan(&model, 6), Err(MemoryBudget)));
    assert_eq!(LAYOUT_PASSES.with(|p| p.get()), (1, 0));
    assert!(matches!(plan(&model, 5), Err(SheetBoundary)));
    assert_eq!(LAYOUT_PASSES.with(|p| p.get()), (1, 0));
    model.options.collapsed_rows = vec![vec!["East".into()]];
    let exact = plan(&model, 4).unwrap();
    assert_eq!(LAYOUT_PASSES.with(|p| p.get()), (1, 1));
    assert_eq!((exact.visible, exact.rows.len(), exact.buttons.len()), (4, 4, 2));
    assert_eq!(exact.rows[0].subtotal_agg, Some(Agg::Sum));
    assert_eq!(exact.rows[3].subtotal_agg, Some(Agg::Count));
}
