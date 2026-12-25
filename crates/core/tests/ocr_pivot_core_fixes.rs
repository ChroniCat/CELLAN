//! Regression suite covering all 23 OCR PivotTable core engine & XML defects (H1–H14, M1–M9).

use sheetcore::formula::{ErrKind, with_date_system};
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};
use sheetcore::pivot::{Agg, GroupBy, group_key, member_caption, parse_datetime_hms, typed_member_key};
use sheetcore::pivot_engine::*;
use sheetcore::pivot_field_filter::PivotPredicate;
use sheetcore::pivot_field_filter::date::{DateFilter, DateFilterKind};
use sheetcore::pivot_multi::*;
use sheetcore::pivot_xml;
use sheetcore::sort_filter::CmpOp;
use sheetcore::style::{CellStyle, StyleTable};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;

fn set(sh: &mut Sheet, r: u32, c: u32, v: Value) {
    sh.set(r, c, Cell { value: v, formula: None });
}

fn as_num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => *n,
        other => panic!("expected Value::Number, got {other:?}"),
    }
}

fn approx(a: f64, b: f64, eps: f64) {
    assert!((a - b).abs() <= eps, "expected {b}, got {a} (diff={})", (a - b).abs());
}

fn zip_read_str(path: &std::path::Path, name: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut s = String::new();
    z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
    s
}

fn write_zip_parts(path: &std::path::Path, parts: &[(&str, &str)]) {
    let f = std::fs::File::create(path).unwrap();
    let mut zw = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, body) in parts {
        zw.start_file(*name, opts).unwrap();
        zw.write_all(body.as_bytes()).unwrap();
    }
    zw.finish().unwrap();
}

// -------------------------------------------------------------------------
// H1: Agg::CountNums ignores errors rather than propagating them
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h1_count_nums_ignores_errors() {
    let mut sh = Sheet::new("Data");
    set(&mut sh, 0, 0, Value::text("Grp"));
    set(&mut sh, 0, 1, Value::text("Val"));
    let rows = [
        ("A", Value::Number(10.0)),
        ("A", Value::Number(20.0)),
        ("A", Value::Error(ErrKind::Div0)),
        ("B", Value::Error(ErrKind::Na)),
    ];
    for (i, (g, v)) in rows.into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, Value::text(g));
        set(&mut sh, (i + 1) as u32, 1, v);
    }
    let spec = PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![
            ValueField { col: 1, agg: Agg::CountNums, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::DistinctCount, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let model = PivotTableModel::new("H1".into(), "Data".into(), None, 0, (0, 4), spec);
    let comp = compute_table(&sh, &model);
    let row_a = comp.grid.rows.iter().find(|r| r[0] == Value::text("A")).unwrap();
    assert_eq!(row_a[1], Value::Number(2.0), "CountNums([10, 20, #DIV/0!]) must be 2");
    assert_eq!(row_a[2], Value::Number(3.0), "Count([10, 20, #DIV/0!]) must be 3");
    assert_eq!(row_a[3], Value::Number(3.0), "DistinctCount([10, 20, #DIV/0!]) must be 3");
    assert_eq!(row_a[4], Value::Error(ErrKind::Div0), "Sum must still propagate #DIV/0!");

    let row_b = comp.grid.rows.iter().find(|r| r[0] == Value::text("B")).unwrap();
    assert_eq!(row_b[1], Value::Number(0.0), "CountNums([#N/A]) must be 0, not #N/A");
    assert_eq!(row_b[2], Value::Number(1.0));
}

// -------------------------------------------------------------------------
// H2: TopNFilter negative sum Percent direction, zero threshold, negative Sum
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h2_topn_negative_percent_zero_and_negative_sum() {
    assert!(TopNMode::Sum.valid_threshold(-100.0));
    assert_eq!(TopNMode::Sum.parse_threshold("-100"), Some(-100.0));
    assert!(TopNMode::Items.valid_threshold(0.0));
    assert!(TopNMode::Percent.valid_threshold(0.0));

    let mut sh = Sheet::new("Loss");
    set(&mut sh, 0, 0, Value::text("Item"));
    set(&mut sh, 0, 1, Value::text("Amt"));
    for (i, (k, v)) in [("A", -10.0), ("B", -50.0), ("C", -100.0)].into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, Value::text(k));
        set(&mut sh, (i + 1) as u32, 1, Value::Number(v));
    }
    let make_model = |tn: TopNFilter| {
        let spec = PivotSpec2 {
            source: (0, 0, 3, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut m = PivotTableModel::new("H2".into(), "Loss".into(), None, 0, (0, 4), spec);
        m.ensure_ext_synced();
        m.options.row_ext[0].top_n = Some(tn);
        m
    };

    // Negative total (-160): Top 100% must retain all 3 items (sum -160), NOT just A (-10).
    let top100 = compute_table(&sh, &make_model(TopNFilter {
        kind: TopNKind::Top, mode: TopNMode::Percent, threshold: 100.0, value_idx: 0,
    }));
    let names: Vec<String> = top100.grid.rows.iter()
        .filter(|r| r[0] != Value::text("总计"))
        .map(|r| r[0].display())
        .collect();
    assert_eq!(names, vec!["A", "B", "C"]);
    assert_eq!(top100.grid.rows.last().unwrap()[1], Value::Number(-160.0));

    // Negative total (-160): Bottom 80% (target -128) keeps C (-100) and B (-50) -> sum -150.
    let bot80 = compute_table(&sh, &make_model(TopNFilter {
        kind: TopNKind::Bottom, mode: TopNMode::Percent, threshold: 80.0, value_idx: 0,
    }));
    let names_b80: Vec<String> = bot80.grid.rows.iter()
        .filter(|r| r[0] != Value::text("总计"))
        .map(|r| r[0].display())
        .collect();
    assert_eq!(names_b80, vec!["B", "C"]);

    // Negative Sum threshold: Bottom Sum -120 keeps C (-100) and B (-50) -> -150 <= -120.
    let bot_sum = compute_table(&sh, &make_model(TopNFilter {
        kind: TopNKind::Bottom, mode: TopNMode::Sum, threshold: -120.0, value_idx: 0,
    }));
    let names_bs: Vec<String> = bot_sum.grid.rows.iter()
        .filter(|r| r[0] != Value::text("总计"))
        .map(|r| r[0].display())
        .collect();
    assert_eq!(names_bs, vec!["B", "C"]);

    // Threshold == 0 retains 0 items (does not force `.max(1)`).
    for mode in [TopNMode::Items, TopNMode::Percent, TopNMode::Sum] {
        let zero = compute_table(&sh, &make_model(TopNFilter {
            kind: TopNKind::Top, mode, threshold: 0.0, value_idx: 0,
        }));
        let detail_count = zero.row_kinds_data.iter().filter(|k| **k == PivotRowKind::Detail).count();
        assert_eq!(detail_count, 0, "threshold=0 for {mode:?} must retain 0 items");
    }
}

// -------------------------------------------------------------------------
// H3: RichAcc::push treats formula-returned "" as non-empty
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h3_empty_string_text_counts_as_nonempty() {
    let mut sh = Sheet::new("EmptyStr");
    set(&mut sh, 0, 0, Value::text("Grp"));
    set(&mut sh, 0, 1, Value::text("Val"));
    set(&mut sh, 1, 0, Value::text("Mix"));
    set(&mut sh, 1, 1, Value::Number(10.0));
    set(&mut sh, 2, 0, Value::text("Mix"));
    set(&mut sh, 2, 1, Value::text(""));
    set(&mut sh, 3, 0, Value::text("OnlyEmptyStr"));
    set(&mut sh, 3, 1, Value::text(""));
    set(&mut sh, 4, 0, Value::text("OnlyBlank"));
    set(&mut sh, 4, 1, Value::Empty);

    let spec = PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![
            ValueField { col: 1, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::CountNums, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Avg, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::DistinctCount, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let model = PivotTableModel::new("H3".into(), "EmptyStr".into(), None, 0, (0, 4), spec);
    let comp = compute_table(&sh, &model);
    let find = |k: &str| comp.grid.rows.iter().find(|r| r[0] == Value::text(k)).unwrap();

    let mix = find("Mix");
    assert_eq!(mix[1], Value::Number(2.0), "Count([10, \"\"]) must be 2");
    assert_eq!(mix[2], Value::Number(10.0));
    assert_eq!(mix[3], Value::Number(1.0));
    assert_eq!(mix[4], Value::Number(10.0));
    assert_eq!(mix[5], Value::Number(2.0));

    let only_str = find("OnlyEmptyStr");
    assert_eq!(only_str[1], Value::Number(1.0), "Count([\"\"]) must be 1");
    assert_eq!(only_str[2], Value::Number(0.0), "Sum([\"\"]) must be 0, not Empty");
    assert_eq!(only_str[3], Value::Number(0.0), "CountNums([\"\"]) must be 0, not Empty");
    assert_eq!(only_str[4], Value::Error(ErrKind::Div0), "Avg([\"\"]) must be #DIV/0!, not Empty");
    assert_eq!(only_str[5], Value::Number(1.0), "DistinctCount([\"\"]) must be 1");

    let only_blank = find("OnlyBlank");
    assert_eq!(only_blank[1], Value::Empty, "Truly Empty cells remain Empty");
}

// -------------------------------------------------------------------------
// H4: RichAcc::merge overflow-safe mean & RichAcc::finish non-finite guard
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h4_rich_acc_large_merge_and_nonfinite_guard() {
    // >= 10,000 rows triggers parallel multi-worker chunk merging (`n_pages >= 32`).
    let mut sh = Sheet::new("BigNums");
    set(&mut sh, 0, 0, Value::text("Grp"));
    set(&mut sh, 0, 1, Value::text("Val"));
    for r in 1..=9000u32 {
        set(&mut sh, r, 0, Value::text("Huge"));
        set(&mut sh, r, 1, Value::Number(1e308));
    }
    set(&mut sh, 9001, 0, Value::text("ProdNan"));
    set(&mut sh, 9001, 1, Value::Number(1e200));
    set(&mut sh, 9002, 0, Value::text("ProdNan"));
    set(&mut sh, 9002, 1, Value::Number(1e200));
    set(&mut sh, 9003, 0, Value::text("ProdNan"));
    set(&mut sh, 9003, 1, Value::Number(0.0));

    let spec = PivotSpec2 {
        source: (0, 0, 9003, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![
            ValueField { col: 1, agg: Agg::StdDev, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Product, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Median, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("H4".into(), "BigNums".into(), None, 0, (0, 4), spec);
    let comp = compute_table(&sh, &model);
    let huge = comp.grid.rows.iter().find(|r| r[0] == Value::text("Huge")).unwrap();
    assert_eq!(huge[1], Value::Number(0.0), "Parallel merge of identical 1e308 must yield StdDev=0, not +inf");
    assert_eq!(huge[2], Value::Error(ErrKind::Num), "Sum overflow must emit #NUM!, not Inf");
    assert_eq!(huge[4], Value::Number(1e308), "Median of [1e308, 1e308] must not overflow");

    let prod = comp.grid.rows.iter().find(|r| r[0] == Value::text("ProdNan")).unwrap();
    assert_eq!(prod[3], Value::Error(ErrKind::Num), "Product([1e200, 1e200, 0]) must emit #NUM!, not NaN");

    model.options.error_cell_text = Some("OVERFLOW".into());
    let comp_err = compute_table(&sh, &model);
    let prod2 = comp_err.grid.rows.iter().find(|r| r[0] == Value::text("ProdNan")).unwrap();
    assert_eq!(prod2[3], Value::text("OVERFLOW"), "error_cell_text must apply to overflow #NUM!");
}

// -------------------------------------------------------------------------
// H5: 1904 date mode accepts serial 0.0 (1904-01-01) and [0, 1) times
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h5_date1904_serial_zero_and_fractional_time() {
    assert_eq!(format_date_serial_label_in(0.0, DateSystem::D1904), Some("1904/1/1".into()));
    assert_eq!(format_date_serial_label_in(0.5, DateSystem::D1904), Some("1904/1/1 12:00:00".into()));
    assert_eq!(format_date_serial_label_in(0.0, DateSystem::D1900), None);

    with_date_system(DateSystem::D1904, || {
        assert_eq!(format_date_serial_label(0.0), Some("1904/1/1".into()));
        assert_eq!(format_date_serial_label(0.5), Some("1904/1/1 12:00:00".into()));

        let mut sh = Sheet::new("D1904");
        let mut styles = StyleTable::new();
        let dsid = styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
        set(&mut sh, 0, 0, Value::text("Date"));
        set(&mut sh, 0, 1, Value::text("Amt"));
        set(&mut sh, 1, 0, Value::Number(0.0));
        sh.set_style(1, 0, dsid);
        set(&mut sh, 1, 1, Value::Number(10.0));
        set(&mut sh, 2, 0, Value::Number(0.5));
        sh.set_style(2, 0, dsid);
        set(&mut sh, 2, 1, Value::Number(20.0));

        assert!(is_date_formatted_col(&sh, &styles, (0, 0, 2, 1), 0));
        let summary = distinct_field_items_with_counts_and_date(&sh, Some(&styles), (0, 0, 2, 1), 0, &GroupBy::None, 100);
        assert!(summary.is_date_col, "1904 column with 0.0 and 0.5 must be detected as date col");
        let labels: Vec<&str> = summary.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["1904/1/1", "1904/1/1 12:00:00"]);

        let profiles = profile_source_fields(&sh, &styles, (0, 0, 2, 1));
        assert_eq!(profiles[0].kind, FieldKind::Date);

        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("D1904P".into(), "D1904".into(), None, 0, (0, 4), spec);
        let comp = compute_table_with_styles(&sh, &styles, &model);
        assert_eq!(comp.grid.rows[0][0], Value::text("1904/1/1"));
        assert_eq!(comp.grid.rows[1][0], Value::text("1904/1/1 12:00:00"));
    });
}

// -------------------------------------------------------------------------
// H6: PagePartitionEval resolves legacy numeric keys (\u{e000}pt:n42)
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h6_page_partition_eval_matches_legacy_numeric_keys() {
    let mut sh = Sheet::new("Pages");
    set(&mut sh, 0, 0, Value::text("Code"));
    set(&mut sh, 0, 1, Value::text("Dept"));
    set(&mut sh, 0, 2, Value::text("Amt"));
    for (i, (code, dept, amt)) in [
        (42.0, "A", 10.0),
        (42.0, "B", 20.0),
        (99.0, "A", 30.0),
        (99.0, "B", 40.0),
    ].into_iter().enumerate() {
        let r = (i + 1) as u32;
        set(&mut sh, r, 0, Value::Number(code));
        set(&mut sh, r, 1, Value::text(dept));
        set(&mut sh, r, 2, Value::Number(amt));
    }
    let styles = StyleTable::default();
    let spec = PivotSpec2 {
        source: (0, 0, 4, 2),
        rows: vec![AxisField::plain(1)],
        cols: vec![],
        filters: vec![FilterField { col: 0, keep: vec![] }],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        layout: PivotLayout::default(),
    };
    let base = PivotTableModel::new("P".into(), "Pages".into(), None, 0, (0, 5), spec);
    let mut m42 = base.clone();
    m42.spec.filters[0].keep = vec!["\u{e000}pt:n42".into()];
    let mut m99 = base.clone();
    m99.spec.filters[0].keep = vec!["\u{e000}pt:n99".into()];

    let batch = compute_filter_pages_with_styles(&sh, Some(&styles), &base, 0, &[m42.clone(), m99.clone()]);
    let single42 = compute_table_with_styles(&sh, &styles, &m42);
    let single99 = compute_table_with_styles(&sh, &styles, &m99);

    assert_eq!(batch[0].grid.rows, single42.grid.rows, "page 42 must match single compute (not empty)");
    assert_eq!(batch[1].grid.rows, single99.grid.rows, "page 99 must match single compute (not empty)");
    assert_eq!(batch[0].grid.rows.last().unwrap()[1], Value::Number(30.0));
    assert_eq!(batch[1].grid.rows.last().unwrap()[1], Value::Number(70.0));
}

// -------------------------------------------------------------------------
// H7: Mixed bucket + non-bucket text keys obey strict weak ordering
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h7_mixed_bucket_and_text_sort_strict_weak_order() {
    let mut sh = Sheet::new("MixBucket");
    set(&mut sh, 0, 0, Value::text("Val"));
    set(&mut sh, 0, 1, Value::text("Cnt"));
    // Deliberately construct many mixed bucket + non-bucket texts that triggered cycles B < A < C < B
    let inputs: Vec<Value> = vec![
        Value::text("15abc"),
        Value::Number(100.0),
        Value::Number(20.0),
        Value::text("25xyz"),
        Value::Number(0.0),
        Value::text("100abc"),
        Value::Number(-5.0),
        Value::text("5hello"),
        Value::Number(50.0),
        Value::text("300text"),
        Value::Number(200.0),
        Value::text("00alpha"),
    ];
    for (i, v) in inputs.into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, v);
        set(&mut sh, (i + 1) as u32, 1, Value::Number(1.0));
    }
    for mode in [FieldSortMode::PinyinAsc, FieldSortMode::PinyinDesc] {
        let spec = PivotSpec2 {
            source: (0, 0, 12, 1),
            rows: vec![AxisField { col: 0, group: GroupBy::Bucket(10.0) }],
            cols: vec![],
            values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("H7".into(), "MixBucket".into(), None, 0, (0, 4), spec);
        model.ensure_ext_synced();
        model.options.row_ext[0].sort = mode;
        let comp = compute_table(&sh, &model);
        let labels: Vec<String> = comp.grid.rows.iter()
            .filter(|r| r[0] != Value::text("总计"))
            .map(|r| r[0].display())
            .collect();
        assert_eq!(labels.len(), 12);
        if mode == FieldSortMode::PinyinAsc {
            // Buckets sorted numerically first, then non-bucket texts sorted by collation
            assert_eq!(&labels[..6], &["-10~0", "0~10", "20~30", "50~60", "100~110", "200~210"]);
            assert!(labels[6..].iter().all(|s| !s.contains('~')));
        } else {
            assert!(labels[..6].iter().all(|s| !s.contains('~')));
            assert_eq!(&labels[6..], &["200~210", "100~110", "50~60", "20~30", "0~10", "-10~0"]);
        }
    }
}

// -------------------------------------------------------------------------
// H8: ShowAs zero denom -> #DIV/0!, tiny denom preserved, missing explicit base -> #N/A,
//     negative base fallback sign, error denominator propagates instead of summing leaves
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h8_show_as_zero_div_missing_base_negative_base_and_error_denom() {
    // 1) Zero denominator -> #DIV/0! (and empty_cell_text="0" must not fake 0%), tiny denom 1e-17/2e-17 = 0.5
    {
        let mut sh = Sheet::new("ZeroDen");
        set(&mut sh, 0, 0, Value::text("Cat"));
        set(&mut sh, 0, 1, Value::text("Amt"));
        set(&mut sh, 1, 0, Value::text("A"));
        set(&mut sh, 1, 1, Value::Number(10.0));
        set(&mut sh, 2, 0, Value::text("B"));
        set(&mut sh, 2, 1, Value::Number(-10.0)); // total = 0.0

        let spec = PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::PercentOfTotal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("Z".into(), "ZeroDen".into(), None, 0, (0, 4), spec);
        model.options.empty_cell_text = "0".into();
        let comp = compute_table(&sh, &model);
        assert_eq!(comp.grid.rows[0][1], Value::Error(ErrKind::Div0));
        model.options.error_cell_text = Some("DIVZERO".into());
        let comp2 = compute_table(&sh, &model);
        assert_eq!(comp2.grid.rows[0][1], Value::text("DIVZERO"));

        // Tiny non-zero denominator: 1e-17 / (1e-17 + 1e-17) = 0.5
        set(&mut sh, 1, 1, Value::Number(1e-17));
        set(&mut sh, 2, 1, Value::Number(1e-17));
        model.options.error_cell_text = None;
        let comp3 = compute_table(&sh, &model);
        approx(as_num(&comp3.grid.rows[0][1]), 0.5, 1e-12);
    }

    // 2) Explicit base item hidden -> #N/A
    {
        let mut sh = Sheet::new("HiddenBase");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Amt"));
        for (i, (r, v)) in [("East", 100.0), ("West", 200.0), ("North", 50.0)].into_iter().enumerate() {
            set(&mut sh, (i + 1) as u32, 0, Value::text(r));
            set(&mut sh, (i + 1) as u32, 1, Value::Number(v));
        }
        for sa in [ShowAs::DifferencePrev, ShowAs::PercentDifferencePrev, ShowAs::PercentOfItem] {
            let spec = PivotSpec2 {
                source: (0, 0, 3, 1),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: sa, base: Some((0, "North".into())) }],
                filters: vec![],
                layout: PivotLayout::default(),
            };
            let mut model = PivotTableModel::new("HB".into(), "HiddenBase".into(), None, 0, (0, 4), spec);
            model.ensure_ext_synced();
            model.options.row_ext[0].hidden_items = vec!["North".into()];
            let comp = compute_table(&sh, &model);
            let east = comp.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
            assert_eq!(east[1], Value::Error(ErrKind::Na), "{sa:?} with hidden base item must emit #N/A");
        }
    }

    // 3) Fallback PercentDifferencePrev with negative base (-100 -> -80 = -20%, not +20%)
    {
        let mut sh = Sheet::new("NegBase");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Other"));
        set(&mut sh, 0, 2, Value::text("Amt"));
        set(&mut sh, 1, 0, Value::text("A"));
        set(&mut sh, 1, 1, Value::text("X"));
        set(&mut sh, 1, 2, Value::Number(-100.0));
        set(&mut sh, 2, 0, Value::text("B"));
        set(&mut sh, 2, 1, Value::text("Y"));
        set(&mut sh, 2, 2, Value::Number(-80.0));
        let spec = PivotSpec2 {
            source: (0, 0, 2, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::PercentDifferencePrev,
                // Base field col=1 is NOT on any axis -> triggers fallback in apply_rich_show_as
                base: Some((1, PREVIOUS_ITEM.into())),
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("NB".into(), "NegBase".into(), None, 0, (0, 4), spec);
        let comp = compute_table(&sh, &model);
        let row_b = comp.grid.rows.iter().find(|r| r[0] == Value::text("B")).unwrap();
        approx(as_num(&row_b[1]), -0.2, 1e-12);
    }

    // 4) Error denominator propagates instead of falling back to summing remaining leaves
    {
        let mut sh = Sheet::new("ErrDen");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Qtr"));
        set(&mut sh, 0, 2, Value::text("Amt"));
        set(&mut sh, 1, 0, Value::text("East"));
        set(&mut sh, 1, 1, Value::text("Q1"));
        set(&mut sh, 1, 2, Value::Number(50.0));
        set(&mut sh, 2, 0, Value::text("East"));
        set(&mut sh, 2, 1, Value::text("Q2"));
        set(&mut sh, 2, 2, Value::Error(ErrKind::Div0));

        let spec = PivotSpec2 {
            source: (0, 0, 2, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField::plain(1)],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::PercentOfRow, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("ED".into(), "ErrDen".into(), None, 0, (0, 5), spec);
        let comp = compute_table(&sh, &model);
        let east = comp.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
        assert_eq!(east[1], Value::Error(ErrKind::Div0), "PercentOfRow with #DIV/0! row total must propagate #DIV/0!, not 100%");
    }
}

// -------------------------------------------------------------------------
// H9: apply_base_field custom multi-agg subtotals, sparse outer axis, blank cross cell, multi-level date
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h9_apply_base_field_custom_subtotals_sparse_blank_and_multi_date() {
    // 1) Custom([Sum, Avg]) subtotals must not mix in RunningTotal / RankDesc
    {
        let mut sh = Sheet::new("CustSub");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Prod"));
        set(&mut sh, 0, 2, Value::text("Amt"));
        for (i, (r, p, v)) in [
            ("East", "A", 10.0), ("East", "B", 30.0), // Sum=40, Avg=20
            ("West", "A", 50.0), ("West", "B", 70.0), // Sum=120, Avg=60
        ].into_iter().enumerate() {
            set(&mut sh, (i + 1) as u32, 0, Value::text(r));
            set(&mut sh, (i + 1) as u32, 1, Value::text(p));
            set(&mut sh, (i + 1) as u32, 2, Value::Number(v));
        }
        let spec = PivotSpec2 {
            source: (0, 0, 4, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![
                ValueField { col: 2, agg: Agg::Sum, label: Some("Run".into()), show_as: ShowAs::RunningTotal, base: Some((0, String::new())) },
                ValueField { col: 2, agg: Agg::Sum, label: Some("Rank".into()), show_as: ShowAs::RankDesc, base: Some((0, String::new())) },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("CS".into(), "CustSub".into(), None, 0, (0, 5), spec);
        model.ensure_ext_synced();
        model.options.report_layout = ReportLayout::Tabular;
        model.options.row_ext[0].subtotal_mode = SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]);
        let comp = compute_table(&sh, &model);

        let west_sum = comp.grid.rows.iter().find(|r| r[0] == Value::text("West 求和")).unwrap();
        let west_avg = comp.grid.rows.iter().find(|r| r[0] == Value::text("West 平均值")).unwrap();
        approx(as_num(&west_sum[2]), 160.0, 1e-9); // 40 + 120 (NOT 40 + 20 + 120!)
        approx(as_num(&west_avg[2]), 80.0, 1e-9);  // 20 + 60
        assert_eq!(west_sum[3], Value::Number(1.0)); // Rank among Sum subtotals (120 > 40)
        assert_eq!(west_avg[3], Value::Number(1.0)); // Rank among Avg subtotals (60 > 20)
    }

    // 2) Sparse outer axis: East/Phone=10, North/Laptop=50, West/Phone=30 -> West/Phone diff vs prev Region (North) = 30, not 20
    {
        let mut sh = Sheet::new("Sparse");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Prod"));
        set(&mut sh, 0, 2, Value::text("Amt"));
        for (i, (r, p, v)) in [("East", "Phone", 10.0), ("North", "Laptop", 50.0), ("West", "Phone", 30.0)].into_iter().enumerate() {
            set(&mut sh, (i + 1) as u32, 0, Value::text(r));
            set(&mut sh, (i + 1) as u32, 1, Value::text(p));
            set(&mut sh, (i + 1) as u32, 2, Value::Number(v));
        }
        let spec = PivotSpec2 {
            source: (0, 0, 3, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::DifferencePrev, base: Some((0, PREVIOUS_ITEM.into())) }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("SP".into(), "Sparse".into(), None, 0, (0, 5), spec);
        model.options.report_layout = ReportLayout::Tabular;
        model.options.subtotal_pos = SubtotalPos::Off;
        let comp = compute_table(&sh, &model);
        let west_phone = comp.grid.rows.iter().find(|r| r[0] == Value::text("West") && r[1] == Value::text("Phone")).unwrap();
        assert_eq!(west_phone[2], Value::Number(30.0), "West/Phone previous region is North (empty=0), so diff=30, not 20");
    }

    // 3) Blank cross cell: East has Jan=10, Feb=Empty, Mar=30 -> RunningTotal=[10,10,40], DiffPrev=[Empty,-10,30]
    {
        let mut sh = Sheet::new("BlankCross");
        set(&mut sh, 0, 0, Value::text("Region"));
        set(&mut sh, 0, 1, Value::text("Month"));
        set(&mut sh, 0, 2, Value::text("Amt"));
        for (i, (r, m, v)) in [
            ("East", "M1", 10.0), ("East", "M3", 30.0),
            ("West", "M1", 5.0), ("West", "M2", 20.0), ("West", "M3", 40.0),
        ].into_iter().enumerate() {
            set(&mut sh, (i + 1) as u32, 0, Value::text(r));
            set(&mut sh, (i + 1) as u32, 1, Value::text(m));
            set(&mut sh, (i + 1) as u32, 2, Value::Number(v));
        }
        let run_spec = PivotSpec2 {
            source: (0, 0, 5, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField::plain(1)],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::RunningTotal, base: Some((1, String::new())) }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let comp_run = compute_table(&sh, &PivotTableModel::new("R".into(), "BlankCross".into(), None, 0, (0, 6), run_spec));
        let east_run = comp_run.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
        assert_eq!(east_run[1], Value::Number(10.0));
        assert_eq!(east_run[2], Value::Number(10.0), "RunningTotal must carry forward across blank M2");
        assert_eq!(east_run[3], Value::Number(40.0));

        let diff_spec = PivotSpec2 {
            source: (0, 0, 5, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField::plain(1)],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::DifferencePrev, base: Some((1, PREVIOUS_ITEM.into())) }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let comp_diff = compute_table(&sh, &PivotTableModel::new("D".into(), "BlankCross".into(), None, 0, (0, 6), diff_spec));
        let east_diff = comp_diff.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
        assert_eq!(east_diff[1], Value::Empty);
        assert_eq!(east_diff[2], Value::Number(-10.0), "Blank M2 - Jan(10) = -10");
        assert_eq!(east_diff[3], Value::Number(30.0), "Mar(30) - Blank M2(0) = 30");
    }

    // 4) Same column multi-level date [Date(Year), Date(Month)] with base=None operates on Month (inner), not Year (outer)
    {
        let mut sh = Sheet::new("MultiDate");
        set(&mut sh, 0, 0, Value::text("Date"));
        set(&mut sh, 0, 1, Value::text("Amt"));
        for (i, (d, v)) in [("2024-01-15", 10.0), ("2024-02-15", 20.0), ("2024-03-15", 30.0)].into_iter().enumerate() {
            set(&mut sh, (i + 1) as u32, 0, Value::text(d));
            set(&mut sh, (i + 1) as u32, 1, Value::Number(v));
        }
        let spec = PivotSpec2 {
            source: (0, 0, 3, 1),
            rows: vec![AxisField { col: 0, group: GroupBy::Year }, AxisField { col: 0, group: GroupBy::Month }],
            cols: vec![],
            values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::RunningTotal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new("MD".into(), "MultiDate".into(), None, 0, (0, 4), spec);
        model.options.report_layout = ReportLayout::Tabular;
        model.options.subtotal_pos = SubtotalPos::Off;
        let comp = compute_table(&sh, &model);
        let m1 = comp.grid.rows.iter().find(|r| r[1] == Value::text("2024-01")).unwrap();
        let m2 = comp.grid.rows.iter().find(|r| r[1] == Value::text("2024-02")).unwrap();
        let m3 = comp.grid.rows.iter().find(|r| r[1] == Value::text("2024-03")).unwrap();
        assert_eq!(m1[2], Value::Number(10.0));
        assert_eq!(m2[2], Value::Number(30.0), "RunningTotal must accumulate across inner Month, not outer Year");
        assert_eq!(m3[2], Value::Number(60.0));
    }
}

// -------------------------------------------------------------------------
// H10: subtotal_hidden_items=true consistency across detail row totals, PercentOfParentRow, drill-down
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h10_subtotal_hidden_items_detail_parent_and_drilldown() {
    // Part A: single-level detail row grand total & drill-down when col Q3=100 is hidden
    let mut sh = Sheet::new("HiddenCol");
    set(&mut sh, 0, 0, Value::text("Region"));
    set(&mut sh, 0, 1, Value::text("Qtr"));
    set(&mut sh, 0, 2, Value::text("Amt"));
    for (i, (r, q, v)) in [("East", "Q1", 10.0), ("East", "Q2", 20.0), ("East", "Q3", 100.0)].into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, Value::text(r));
        set(&mut sh, (i + 1) as u32, 1, Value::text(q));
        set(&mut sh, (i + 1) as u32, 2, Value::Number(v));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 3, 2),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("H10A".into(), "HiddenCol".into(), None, 0, (0, 5), spec);
    model.ensure_ext_synced();
    model.options.col_ext[0].hidden_items = vec!["Q3".into()];
    model.options.subtotal_hidden_items = true;
    let comp = compute_table(&sh, &model);
    model.last_meta = comp.meta.clone();

    let east = comp.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
    let grand = comp.grid.rows.last().unwrap();
    assert_eq!(east.last(), Some(&Value::Number(130.0)), "Detail row grand total must include hidden Q3 (130)");
    assert_eq!(grand.last(), Some(&Value::Number(130.0)));

    // Drill-down on grand total (130) and East row total (130) must include hidden Q3 row (row 3)
    let drill_gt = DrillFilter { row_path: vec![], col_path: vec![], is_grand_row: true, is_grand_col: true, label: "Total".into() };
    assert_eq!(drill_down_row_indices(&sh, &model, &drill_gt), vec![1, 2, 3]);
    let drill_east_tot = DrillFilter { row_path: vec!["East".into()], col_path: vec![], is_grand_row: false, is_grand_col: true, label: "East".into() };
    assert_eq!(drill_down_row_indices(&sh, &model, &drill_east_tot), vec![1, 2, 3]);

    // Part B: PercentOfParentRow uses unfiltered parent subtotal (50 / 150 = 1/3, not 100%)
    let mut sh2 = Sheet::new("HiddenParent");
    set(&mut sh2, 0, 0, Value::text("Region"));
    set(&mut sh2, 0, 1, Value::text("Prod"));
    set(&mut sh2, 0, 2, Value::text("Amt"));
    set(&mut sh2, 1, 0, Value::text("East"));
    set(&mut sh2, 1, 1, Value::text("Phone"));
    set(&mut sh2, 1, 2, Value::Number(50.0));
    set(&mut sh2, 2, 0, Value::text("East"));
    set(&mut sh2, 2, 1, Value::text("Laptop"));
    set(&mut sh2, 2, 2, Value::Number(100.0));
    let spec2 = PivotSpec2 {
        source: (0, 0, 2, 2),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::PercentOfParentRow, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut m2 = PivotTableModel::new("H10B".into(), "HiddenParent".into(), None, 0, (0, 5), spec2);
    m2.ensure_ext_synced();
    m2.options.report_layout = ReportLayout::Tabular;
    m2.options.row_ext[1].hidden_items = vec!["Laptop".into()];
    m2.options.subtotal_hidden_items = true;
    let comp2 = compute_table(&sh2, &m2);
    let phone = comp2.grid.rows.iter().find(|r| r[1] == Value::text("Phone")).unwrap();
    approx(as_num(&phone[2]), 50.0 / 150.0, 1e-12);
}

// -------------------------------------------------------------------------
// H11: Calc fields propagate source & chained errors, support forward refs without shifting vi
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h11_calc_field_error_propagation_and_forward_ref_topo() {
    let mut sh = Sheet::new("CalcErr");
    set(&mut sh, 0, 0, Value::text("Grp"));
    set(&mut sh, 0, 1, Value::text("Rev"));
    set(&mut sh, 0, 2, Value::text("Cost"));
    set(&mut sh, 1, 0, Value::text("Ok"));
    set(&mut sh, 1, 1, Value::Number(100.0));
    set(&mut sh, 1, 2, Value::Number(40.0));
    set(&mut sh, 2, 0, Value::text("BadSrc"));
    set(&mut sh, 2, 1, Value::Error(ErrKind::Na));
    set(&mut sh, 2, 2, Value::Number(10.0));

    let spec = PivotSpec2 {
        source: (0, 0, 2, 2),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Sum, label: Some("SumRev".into()), show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("H11".into(), "CalcErr".into(), None, 0, (0, 5), spec);
    model.ensure_ext_synced();
    model.options.calc_fields = vec![
        // Forward reference: DoubleMargin (slot 1) references Margin (slot 2) declared AFTER it!
        ("DoubleMargin".into(), "=Margin * 2".into()),
        ("Margin".into(), "=Rev - Cost".into()),
        ("BadDiv".into(), "=Rev / 0".into()),
        ("CatchBad".into(), "=IFERROR(BadDiv, -1)".into()),
        ("PropBad".into(), "=BadDiv + 7".into()),
        ("CatchSrc".into(), "=IFERROR(Rev, -5)".into()),
        // Formula-fallback function receiving error calc field
        ("FallbackErr".into(), "=IF(ISERROR(BadDiv), 42, 0)".into()),
        // Invalid formula must stay in-place without shifting downstream slot `AfterInvalid`!
        ("Broken".into(), "=NoSuchField + 1".into()),
        ("AfterInvalid".into(), "=Cost * 3".into()),
    ];
    // Sort rows descending by `AfterInvalid` (value index = 1 + 8 = 9)
    model.options.row_ext[0].sort = FieldSortMode::ValueDesc(9);
    let caps = model.all_value_captions(&sh);
    assert_eq!(
        caps,
        vec![
            "SumRev",
            "DoubleMargin",
            "Margin",
            "BadDiv",
            "CatchBad",
            "PropBad",
            "CatchSrc",
            "FallbackErr",
            "Broken",
            "AfterInvalid",
        ],
        "all_value_captions must keep all 10 measure slots aligned 1:1 with compute_table vi indices"
    );
    assert_eq!(caps[9], "AfterInvalid");
    let comp = compute_table(&sh, &model);

    // Row "Ok" (Cost*3 = 120) must sort before "BadSrc" (Cost*3 = 30) -> proves vi=9 did not shift!
    assert_eq!(comp.grid.rows[0][0], Value::text("Ok"));
    assert_eq!(comp.grid.rows[1][0], Value::text("BadSrc"));

    let ok = &comp.grid.rows[0];
    assert_eq!(ok[2], Value::Number(120.0), "Forward-ref DoubleMargin = (100-40)*2");
    assert_eq!(ok[3], Value::Number(60.0), "Margin = 100-40");
    assert_eq!(ok[4], Value::Error(ErrKind::Div0), "BadDiv");
    assert_eq!(ok[5], Value::Number(-1.0), "IFERROR(BadDiv, -1) must return -1");
    assert_eq!(ok[6], Value::Error(ErrKind::Div0), "BadDiv + 7 must propagate #DIV/0!");
    assert_eq!(ok[7], Value::Number(100.0));
    assert_eq!(ok[8], Value::Number(42.0), "Formula fallback ISERROR(BadDiv) must see #DIV/0!");
    assert_eq!(ok[9], Value::Error(ErrKind::Name), "Invalid calc field retains slot as #NAME?");
    assert_eq!(ok[10], Value::Number(120.0), "AfterInvalid = 40*3 stays at exact slot");

    let bad = &comp.grid.rows[1];
    assert_eq!(bad[2], Value::Error(ErrKind::Na), "Source #N/A propagates through forward ref");
    assert_eq!(bad[3], Value::Error(ErrKind::Na), "Source #N/A propagates into Margin");
    assert_eq!(bad[7], Value::Number(-5.0), "IFERROR(Rev, -5) catches source #N/A");
}

// -------------------------------------------------------------------------
// H12: Fallback Step-10 calc items run before ShowAs, honor error_cell_text,
//      support values_on_rows, and reject self-referencing duplicate names
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h12_fallback_calc_item_before_show_as_error_text_values_on_rows_and_self_ref() {
    let mut sh = Sheet::new("CalcItem");
    set(&mut sh, 0, 0, Value::text("Region"));
    set(&mut sh, 0, 1, Value::text("Amt"));
    for (i, (r, v)) in [("East", 10.0), ("East", 10.0), ("West", 20.0), ("West", 20.0)].into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, Value::text(r));
        set(&mut sh, (i + 1) as u32, 1, Value::Number(v));
    }

    // 1) Avg + ShowAs::RankDesc + Combined = East + West -> Combined(30)=Rank 1, West(20)=Rank 2, East(10)=Rank 3
    //    AND self-ref ("East", "East + 1") must be rejected (no duplicate East row).
    let spec = PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Avg, label: None, show_as: ShowAs::RankDesc, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("H12A".into(), "CalcItem".into(), None, 0, (0, 4), spec);
    model.options.calc_items = vec![
        ("Combined".into(), "East + West".into()),
        ("East".into(), "East + 1".into()), // self-reference duplicate -> must be rejected
    ];
    let comp = compute_table(&sh, &model);
    let east_rows: Vec<_> = comp.grid.rows.iter().filter(|r| r[0] == Value::text("East")).collect();
    assert_eq!(east_rows.len(), 1, "Self-referencing calc item must not append duplicate East row");
    assert_eq!(east_rows[0][1], Value::Number(3.0));
    let west = comp.grid.rows.iter().find(|r| r[0] == Value::text("West")).unwrap();
    assert_eq!(west[1], Value::Number(2.0));
    let combined = comp.grid.rows.iter().find(|r| r[0] == Value::text("Combined")).unwrap();
    assert_eq!(combined[1], Value::Number(1.0), "Combined=30 must be ranked #1, not sum of ranks 3+2=5");

    // 2) error_cell_text applies to CalcItem row (#DIV/0!)
    let spec_err = PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Avg, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut m_err = PivotTableModel::new("H12B".into(), "CalcItem".into(), None, 0, (0, 4), spec_err);
    m_err.options.calc_items = vec![("ZeroDiv".into(), "East / 0".into())];
    m_err.options.error_cell_text = Some("BAD".into());
    let comp_err = compute_table(&sh, &m_err);
    let zd = comp_err.grid.rows.iter().find(|r| r[0] == Value::text("ZeroDiv")).unwrap();
    assert_eq!(zd[1], Value::text("BAD"), "error_cell_text must apply to PivotRowKind::CalcItem");

    // 3) values_on_rows with Compact layout must not hit GroupHeader and emit empty values
    let spec_vor = PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![
            ValueField { col: 1, agg: Agg::Avg, label: Some("AvgAmt".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 1, agg: Agg::Count, label: Some("CntAmt".into()), show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut m_vor = PivotTableModel::new("H12C".into(), "CalcItem".into(), None, 0, (0, 4), spec_vor);
    m_vor.options.values_axis = ValuesAxis::Row;
    m_vor.options.report_layout = ReportLayout::Compact;
    m_vor.options.calc_items = vec![("Combined".into(), "East + West".into())];
    let comp_vor = compute_table(&sh, &m_vor);
    let calc_vals: Vec<&Value> = comp_vor
        .grid
        .rows
        .iter()
        .enumerate()
        .filter(|(ri, _)| comp_vor.row_kinds_data[*ri] == PivotRowKind::CalcItem)
        .map(|(_, row)| &row[1])
        .collect();
    assert_eq!(calc_vals, vec![&Value::Number(30.0), &Value::Number(4.0)], "values_on_rows CalcItem must evaluate both Avg (10+20) and Count (2+2)");
}

// -------------------------------------------------------------------------
// H13: add_calculated_fields_on updates ALL pivotTable*.xml sharing modified cache across sheets
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h13_add_calculated_fields_on_updates_all_tables_sharing_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared_cross_sheet.xlsx");
    write_zip_parts(
        &path,
        &[
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/><sheet name="Sheet2" sheetId="2" r:id="rId2"/><sheet name="Sheet3" sheetId="3" r:id="rId3"/></sheets><pivotCaches><pivotCache cacheId="1" r:id="rId10"/><pivotCache cacheId="2" r:id="rId20"/></pivotCaches></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/><Relationship Id="rId10" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition1.xml"/><Relationship Id="rId20" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition2.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/_rels/sheet1.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/_rels/sheet2.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable2.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/_rels/sheet3.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable3.xml"/></Relationships>"#,
            ),
            (
                "xl/pivotCache/pivotCacheDefinition1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cacheFields count="2"><cacheField name="Region" numFmtId="0"/><cacheField name="Sales" numFmtId="0"/></cacheFields></pivotCacheDefinition>"#,
            ),
            (
                "xl/pivotCache/pivotCacheDefinition2.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cacheFields count="2"><cacheField name="Region" numFmtId="0"/><cacheField name="Sales" numFmtId="0"/></cacheFields></pivotCacheDefinition>"#,
            ),
            (
                "xl/pivotTables/pivotTable1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="1"><pivotFields count="2"><pivotField showAll="0"/><pivotField dataField="1" showAll="0"/></pivotFields></pivotTableDefinition>"#,
            ),
            (
                "xl/pivotTables/_rels/pivotTable1.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition1.xml"/></Relationships>"#,
            ),
            (
                "xl/pivotTables/pivotTable2.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P2" cacheId="1"><pivotFields count="2"><pivotField showAll="0"/><pivotField dataField="1" showAll="0"/></pivotFields></pivotTableDefinition>"#,
            ),
            (
                "xl/pivotTables/_rels/pivotTable2.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition1.xml"/></Relationships>"#,
            ),
            (
                "xl/pivotTables/pivotTable3.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P3" cacheId="2"><pivotFields count="2"><pivotField showAll="0"/><pivotField dataField="1" showAll="0"/></pivotFields></pivotTableDefinition>"#,
            ),
            (
                "xl/pivotTables/_rels/pivotTable3.xml.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition2.xml"/></Relationships>"#,
            ),
        ],
    );

    let updated = pivot_xml::add_calculated_fields_on(&path, "Sheet1", &[("Bonus", "Sales*0.1")]).unwrap();
    assert_eq!(updated, 3, "Must update cache1 + pivotTable1 + peer pivotTable2 on Sheet2");

    let count_children = |xml: &str, parent: &str, child: &str| -> (Option<String>, usize) {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let node = doc.descendants().find(|n| n.is_element() && n.tag_name().name() == parent).unwrap();
        let cnt = node.attribute("count").map(str::to_owned);
        let actual = node.children().filter(|n| n.is_element() && n.tag_name().name() == child).count();
        (cnt, actual)
    };
    assert_eq!(count_children(&zip_read_str(&path, "xl/pivotCache/pivotCacheDefinition1.xml"), "cacheFields", "cacheField"), (Some("3".into()), 3));
    assert_eq!(count_children(&zip_read_str(&path, "xl/pivotTables/pivotTable1.xml"), "pivotFields", "pivotField"), (Some("3".into()), 3));
    assert_eq!(count_children(&zip_read_str(&path, "xl/pivotTables/pivotTable2.xml"), "pivotFields", "pivotField"), (Some("3".into()), 3));
    // Unrelated cache2 + pivotTable3 stay at 2
    assert_eq!(count_children(&zip_read_str(&path, "xl/pivotCache/pivotCacheDefinition2.xml"), "cacheFields", "cacheField"), (Some("2".into()), 2));
    assert_eq!(count_children(&zip_read_str(&path, "xl/pivotTables/pivotTable3.xml"), "pivotFields", "pivotField"), (Some("2".into()), 2));
}

// -------------------------------------------------------------------------
// H14: add_calculated_item emits cacheIndex="1", handles self-closing <pivotField/>,
//      merges into existing <calculatedItems>, and handles namespace prefixes
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_h14_add_calculated_item_schema_self_closing_merge_and_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h14_calc_item.xlsx");
    write_zip_parts(
        &path,
        &[
            (
                "xl/pivotCache/pivotCacheDefinition1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><x:pivotCacheDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cacheFields count="3"><x:cacheField name="Amount" numFmtId="0"/><x:cacheField name="Product" numFmtId="0"/><x:cacheField name="Region" numFmtId="0"><x:sharedItems count="2"><x:s v="East"/><x:s v="West"/></x:sharedItems></x:cacheField></x:cacheFields><x:extLst><x:ext uri="{X}"/></x:extLst></x:pivotCacheDefinition>"#,
            ),
            (
                "xl/pivotTables/pivotTable1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><x:pivotTableDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="1"><x:pivotFields count="3"><x:pivotField dataField="1" showAll="0"/><x:pivotField axis="axisRow"><x:items count="3"><x:item x="0"/><x:item x="1"/><x:item t="default"/></x:items></x:pivotField><x:pivotField axis="axisCol"><x:items count="2"><x:item x="0"/><x:item t="default"/></x:items></x:pivotField></x:pivotFields></x:pivotTableDefinition>"#,
            ),
        ],
    );

    // field_idx = 2 (>= 2 previously produced invalid cacheIndex="2"!), pivot_field_idx = 1 (after self-closing field 0!)
    assert_eq!(pivot_xml::add_calculated_item(&path, "Region", "Combo1", "East+West", 2, 2, 1).unwrap(), 2);
    assert_eq!(pivot_xml::add_calculated_item(&path, "Region", "Combo2", "East*2", 2, 3, 1).unwrap(), 2);

    let cache_xml = zip_read_str(&path, "xl/pivotCache/pivotCacheDefinition1.xml");
    let cdoc = roxmltree::Document::parse(&cache_xml).unwrap();
    let ci_containers: Vec<_> = cdoc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "calculatedItems")
        .collect();
    assert_eq!(ci_containers.len(), 1, "Second call must merge into single <calculatedItems>: {cache_xml}");
    assert_eq!(ci_containers[0].attribute("count"), Some("2"));
    let calc_items: Vec<_> = ci_containers[0]
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "calculatedItem")
        .collect();
    assert_eq!(calc_items.len(), 2);
    for ci in &calc_items {
        let pa = ci.descendants().find(|n| n.is_element() && n.tag_name().name() == "pivotArea").unwrap();
        assert_eq!(pa.attribute("cacheIndex"), Some("1"), "CT_PivotArea/@cacheIndex must be boolean \"1\"");
        let rf = ci.descendants().find(|n| n.is_element() && n.tag_name().name() == "reference").unwrap();
        assert_eq!(rf.attribute("field"), Some("2"));
    }

    let table_xml = zip_read_str(&path, "xl/pivotTables/pivotTable1.xml");
    let tdoc = roxmltree::Document::parse(&table_xml).unwrap();
    let pfs: Vec<_> = tdoc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "pivotFields")
        .unwrap()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "pivotField")
        .collect();
    assert_eq!(pfs.len(), 3);
    // Field 1 (after self-closing field 0) must receive both calculated items; field 2 must remain untouched!
    let f1_items = pfs[1].children().find(|n| n.is_element() && n.tag_name().name() == "items").unwrap();
    assert_eq!(f1_items.attribute("count"), Some("5"));
    let f1_calc: Vec<_> = f1_items
        .children()
        .filter(|n| n.is_element() && n.attribute("f") == Some("1"))
        .filter_map(|n| n.attribute("x"))
        .collect();
    assert_eq!(f1_calc, vec!["2", "3"]);
    let f2_items = pfs[2].children().find(|n| n.is_element() && n.tag_name().name() == "items").unwrap();
    assert_eq!(f2_items.attribute("count"), Some("2"), "Field 2 must not be corrupted by self-closing field 0");
}

// -------------------------------------------------------------------------
// M1: Calculated field unescapes doubled apostrophes ('Bob''s Sales')
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m1_calc_field_unescapes_double_apostrophe() {
    let headers = vec!["Region".to_string(), "Bob's Sales".to_string()];
    assert!(is_valid_calc_formula("'Bob''s Sales' * 2", &headers));

    let mut sh = Sheet::new("Quotes");
    set(&mut sh, 0, 0, Value::text("Region"));
    set(&mut sh, 0, 1, Value::text("Bob's Sales"));
    set(&mut sh, 1, 0, Value::text("East"));
    set(&mut sh, 1, 1, Value::Number(25.0));

    let spec = PivotSpec2 {
        source: (0, 0, 1, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("M1".into(), "Quotes".into(), None, 0, (0, 4), spec);
    model.options.calc_fields = vec![
        ("DoubleBob".into(), "='Bob''s Sales' * 2".into()),
        ("FallbackBob".into(), "=CEILING('Bob''s Sales' * 1.1, 1)".into()),
    ];
    let comp = compute_table(&sh, &model);
    let east = comp.grid.rows.iter().find(|r| r[0] == Value::text("East")).unwrap();
    assert_eq!(east[2], Value::Number(50.0));
    assert_eq!(east[3], Value::Number(28.0));
}

// -------------------------------------------------------------------------
// M2: Manual group mapping blank -> "Other" produces no duplicate ghost "(空白)"
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m2_distinct_items_manual_group_blank_no_ghost() {
    let mut sh = Sheet::new("ManBlank");
    set(&mut sh, 0, 0, Value::text("Cat"));
    set(&mut sh, 1, 0, Value::text("A"));
    set(&mut sh, 2, 0, Value::Empty);

    let mut map = BTreeMap::new();
    map.insert("(空白)".to_string(), "Other".to_string());
    map.insert("A".to_string(), "Other".to_string());
    let group = GroupBy::Manual(Arc::new(map));

    let items = distinct_field_items_with_styles(&sh, None, (0, 0, 2, 0), 0, &group);
    assert_eq!(items.len(), 1, "Must not emit duplicate ghost item: {items:?}");
    assert_eq!(items[0].key, "Other");
    assert_eq!(items[0].label, "Other");

    // All-blank column mapped to "Other"
    let mut sh_blank = Sheet::new("AllBlank");
    set(&mut sh_blank, 0, 0, Value::text("Cat"));
    let items2 = distinct_field_items_with_styles(&sh_blank, None, (0, 0, 3, 0), 0, &group);
    assert_eq!(items2.len(), 1);
    assert_eq!(items2[0].key, "Other");
    assert_eq!(items2[0].label, "Other");
}

// -------------------------------------------------------------------------
// M3: DistinctCount is case-insensitive on text and distinguishes types
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m3_distinct_count_case_insensitive_and_type_separated() {
    let mut sh = Sheet::new("Dist");
    set(&mut sh, 0, 0, Value::text("Grp"));
    set(&mut sh, 0, 1, Value::text("Val"));
    let rows = [
        ("Case", Value::text("Apple")),
        ("Case", Value::text("apple")),
        ("Case", Value::text("APPLE")),
        ("NumVsStr", Value::Number(123.0)),
        ("NumVsStr", Value::text("123")),
        ("BoolVsStr", Value::Bool(true)),
        ("BoolVsStr", Value::text("TRUE")),
        ("ErrVsStr", Value::Error(ErrKind::Div0)),
        ("ErrVsStr", Value::text("#DIV/0!")),
    ];
    for (i, (g, v)) in rows.into_iter().enumerate() {
        set(&mut sh, (i + 1) as u32, 0, Value::text(g));
        set(&mut sh, (i + 1) as u32, 1, v);
    }
    let spec = PivotSpec2 {
        source: (0, 0, 9, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::DistinctCount, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let comp = compute_table(&sh, &PivotTableModel::new("M3".into(), "Dist".into(), None, 0, (0, 4), spec));
    let get = |k: &str| comp.grid.rows.iter().find(|r| r[0] == Value::text(k)).unwrap()[1].clone();
    assert_eq!(get("Case"), Value::Number(1.0), "Apple/apple/APPLE must fold to 1");
    assert_eq!(get("NumVsStr"), Value::Number(2.0), "123 and \"123\" must remain distinct");
    assert_eq!(get("BoolVsStr"), Value::Number(2.0), "TRUE and \"TRUE\" must remain distinct");
    assert_eq!(get("ErrVsStr"), Value::Number(2.0), "#DIV/0! error and \"#DIV/0!\" text must remain distinct");
}

// -------------------------------------------------------------------------
// M4: DayInterval invalid serials, Bucket numeric text, parse_datetime_hms 23:59:59.9
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m4_group_key_day_interval_bucket_text_and_hms_rounding() {
    let day_int = GroupBy::DayInterval {
        start: 45292.0,
        end: 45322.0,
        step_days: 7,
        auto_start: true,
        auto_end: true,
    };
    assert_eq!(group_key(&Value::Number(-5.0), &day_int), "-5");
    assert_eq!(group_key(&Value::Number(3_000_000.0), &day_int), "3000000");

    // Numeric text "42" must NOT be coerced into numeric buckets (matches pivot_groups/pivot_source)
    assert_eq!(group_key(&Value::text("42"), &GroupBy::Bucket(10.0)), "42");
    assert_eq!(group_key(&Value::Number(42.0), &GroupBy::Bucket(10.0)), "40~50");
    let bounded = GroupBy::BoundedBucket { start: 0.0, end: 100.0, step: 10.0, auto_start: false, auto_end: false };
    assert_eq!(group_key(&Value::text("42"), &bounded), "42");
    assert_eq!(group_key(&Value::Number(42.0), &bounded), "40~50");

    // 2024-01-01 23:59:59.9 must stay 23:59:59 (not wrap to 00时 while Day stays 2024-01-01)
    let late = Value::Number(45292.0 + 86_399.9 / 86_400.0);
    assert_eq!(parse_datetime_hms(&late), Some((23, 59, 59)));
    assert_eq!(group_key(&late, &GroupBy::Hours), "23时");
    assert_eq!(group_key(&late, &GroupBy::Day), "2024-01-01");

    // Exact 01:00:00 despite binary float truncation of `45292 + 1/24`
    let one_am = Value::Number(45292.0 + 1.0 / 24.0);
    assert_eq!(parse_datetime_hms(&one_am), Some((1, 0, 0)));
    assert_eq!(group_key(&one_am, &GroupBy::Hours), "01时");
}

// -------------------------------------------------------------------------
// M5: Custom([Agg::Avg]) subtotal + ShowAs::PercentOfRow uses Avg denominator (15/25=60%)
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m5_custom_avg_subtotal_percent_of_row_denominator() {
    let mut sh = Sheet::new("SubAvgPct");
    set(&mut sh, 0, 0, Value::text("Region"));
    set(&mut sh, 0, 1, Value::text("Prod"));
    set(&mut sh, 0, 2, Value::text("Qtr"));
    set(&mut sh, 0, 3, Value::text("Amt"));
    for (i, (r, p, q, v)) in [
        ("East", "P1", "Q1", 10.0),
        ("East", "P2", "Q1", 20.0), // Q1 Avg = 15
        ("East", "P1", "Q2", 30.0),
        ("East", "P2", "Q2", 40.0), // Q2 Avg = 35; overall East Avg = 25 (Sum = 100)
    ].into_iter().enumerate() {
        let row = (i + 1) as u32;
        set(&mut sh, row, 0, Value::text(r));
        set(&mut sh, row, 1, Value::text(p));
        set(&mut sh, row, 2, Value::text(q));
        set(&mut sh, row, 3, Value::Number(v));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 4, 3),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![AxisField::plain(2)],
        values: vec![ValueField { col: 3, agg: Agg::Sum, label: None, show_as: ShowAs::PercentOfRow, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("M5".into(), "SubAvgPct".into(), None, 0, (0, 6), spec);
    model.ensure_ext_synced();
    model.options.report_layout = ReportLayout::Tabular;
    model.options.row_ext[0].subtotal_mode = SubtotalMode::Custom(vec![Agg::Avg]);
    let comp = compute_table(&sh, &model);
    let east_avg = comp.grid.rows.iter().find(|r| r[0] == Value::text("East 平均值")).unwrap();
    approx(as_num(&east_avg[2]), 15.0 / 25.0, 1e-12); // Q1 = 15 / 25 = 60%, NOT 15 / 100 = 15%
    approx(as_num(&east_avg[3]), 35.0 / 25.0, 1e-12); // Q2 = 35 / 25 = 140%
}

// -------------------------------------------------------------------------
// M6: drill_down_row_indices_with_styles & build_drill_down_sheet preserve DateStyles
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m6_drill_down_with_styles_preserves_date_styles_and_filters() {
    let mut sh = Sheet::new("DateDrill");
    let mut styles = StyleTable::new();
    let dsid = styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
    set(&mut sh, 0, 0, Value::text("DateOrNum"));
    set(&mut sh, 0, 1, Value::text("Amt"));
    // Row 1: true date 2024-01-15 (45306) with date style
    set(&mut sh, 1, 0, Value::Number(45306.0));
    sh.set_style(1, 0, dsid);
    set(&mut sh, 1, 1, Value::Number(100.0));
    // Row 2: plain number 45306 WITHOUT date style (must NOT match date filter!)
    set(&mut sh, 2, 0, Value::Number(45306.0));
    set(&mut sh, 2, 1, Value::Number(200.0));
    // Row 3: true date 2024-02-15 (45337) with date style
    set(&mut sh, 3, 0, Value::Number(45337.0));
    sh.set_style(3, 0, dsid);
    set(&mut sh, 3, 1, Value::Number(300.0));

    let spec = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new("M6".into(), "DateDrill".into(), None, 0, (0, 4), spec);
    model.ensure_ext_synced();
    // Leave `model.last_meta` EMPTY (simulates unrefreshed model) + activate date filter InMonth(1)
    model.options.row_ext[0].date_filter = Some(DateFilter { kind: DateFilterKind::InMonth(1), first: None, last: None });
    let drill_gt = DrillFilter { row_path: vec![], col_path: vec![], is_grand_row: true, is_grand_col: true, label: "Total".into() };
    let rows = drill_down_row_indices_with_styles(&sh, Some(&styles), &model, &drill_gt);
    assert_eq!(rows, vec![1], "Only date-styled Jan row 1 must match, not unstyled number row 2");

    // Also test label_filter on formatted date caption ("2024/1/15") with empty last_meta
    model.options.row_ext[0].date_filter = None;
    model.options.row_ext[0].label_filter = Some(PivotPredicate::new(CmpOp::Eq, "2024/1/15"));
    let rows_lbl = drill_down_row_indices_with_styles(&sh, Some(&styles), &model, &drill_gt);
    assert_eq!(rows_lbl, vec![1], "Date label filter must match row 1 via DateStyles/date_cols");

    let (_, detail_count) = build_drill_down_sheet(&sh, &mut styles, DateSystem::D1900, &model, &drill_gt, "Detail");
    assert_eq!(detail_count, 1);
}

// -------------------------------------------------------------------------
// M7: show_all_items = true respects active date_filter
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m7_show_all_items_respects_active_date_filter() {
    let mut sh = Sheet::new("DateAll");
    let mut styles = StyleTable::new();
    let dsid = styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
    set(&mut sh, 0, 0, Value::text("Date"));
    set(&mut sh, 0, 1, Value::text("Amt"));
    // 2024-01-15 (45306), 2024-02-15 (45337), 2024-03-15 (45366)
    for (i, (d, v)) in [(45306.0, 10.0), (45337.0, 20.0), (45366.0, 30.0)].into_iter().enumerate() {
        let r = (i + 1) as u32;
        set(&mut sh, r, 0, Value::Number(d));
        sh.set_style(r, 0, dsid);
        set(&mut sh, r, 1, Value::Number(v));
    }

    // 1) Plain date field + show_all_items + InMonth(1)
    let spec1 = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut m1 = PivotTableModel::new("M7A".into(), "DateAll".into(), None, 0, (0, 4), spec1);
    m1.ensure_ext_synced();
    m1.options.row_ext[0].show_all_items = true;
    m1.options.row_ext[0].date_filter = Some(DateFilter { kind: DateFilterKind::InMonth(1), first: None, last: None });
    let c1 = compute_table_with_styles(&sh, &styles, &m1);
    let labels1: Vec<String> = c1.grid.rows.iter().filter(|r| r[0] != Value::text("总计")).map(|r| r[0].display()).collect();
    assert_eq!(labels1, vec!["2024/1/15"], "show_all_items must not reinsert Feb/Mar excluded by date_filter");

    // 2) MonthOfYear grouping + show_all_items + InMonth(1) -> must show only 01月 (not 02月..12月)
    let spec2 = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField { col: 0, group: GroupBy::MonthOfYear }],
        cols: vec![],
        values: vec![ValueField { col: 1, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut m2 = PivotTableModel::new("M7B".into(), "DateAll".into(), None, 0, (0, 4), spec2);
    m2.ensure_ext_synced();
    m2.options.row_ext[0].show_all_items = true;
    m2.options.row_ext[0].date_filter = Some(DateFilter { kind: DateFilterKind::InMonth(1), first: None, last: None });
    let c2 = compute_table_with_styles(&sh, &styles, &m2);
    let labels2: Vec<String> = c2.grid.rows.iter().filter(|r| r[0] != Value::text("总计")).map(|r| r[0].display()).collect();
    assert_eq!(labels2, vec!["01月"]);
}

// -------------------------------------------------------------------------
// M8: add_calculated_fields handles namespace prefixes, omitted count, reordered attrs
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m8_add_calculated_fields_handles_prefixes_omitted_count_and_reordered_attrs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m8_prefixed.xlsx");
    write_zip_parts(
        &path,
        &[
            (
                "xl/pivotCache/pivotCacheDefinition1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><x:pivotCacheDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:cacheFields><x:cacheField numFmtId="0" name="Sales"/><x:cacheField numFmtId="0" name="Cost"/></x:cacheFields></x:pivotCacheDefinition>"#,
            ),
            (
                "xl/pivotTables/pivotTable1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><x:pivotTableDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="1"><x:pivotFields><x:pivotField showAll="0"/><x:pivotField dataField="1" showAll="0"/></x:pivotFields></x:pivotTableDefinition>"#,
            ),
        ],
    );

    // Passing existing "Sales" (reordered attrs!) + new "Profit" must only add "Profit" once.
    let updated = pivot_xml::add_calculated_fields(&path, &[("Sales", "Sales*1"), ("Profit", "Sales-Cost")]).unwrap();
    assert_eq!(updated, 2);

    let cxml = zip_read_str(&path, "xl/pivotCache/pivotCacheDefinition1.xml");
    let cdoc = roxmltree::Document::parse(&cxml).unwrap();
    let cfs = cdoc.descendants().find(|n| n.is_element() && n.tag_name().name() == "cacheFields").unwrap();
    assert_eq!(cfs.attribute("count"), Some("3"));
    let names: Vec<_> = cfs.children().filter(|n| n.is_element()).filter_map(|n| n.attribute("name")).collect();
    assert_eq!(names, vec!["Sales", "Cost", "Profit"]);

    let txml = zip_read_str(&path, "xl/pivotTables/pivotTable1.xml");
    let tdoc = roxmltree::Document::parse(&txml).unwrap();
    let pfs = tdoc.descendants().find(|n| n.is_element() && n.tag_name().name() == "pivotFields").unwrap();
    assert_eq!(pfs.attribute("count"), Some("3"));
    assert_eq!(pfs.children().filter(|n| n.is_element() && n.tag_name().name() == "pivotField").count(), 3);
}

// -------------------------------------------------------------------------
// M9: set_pivot_layout scopes attribute updates strictly to root element (never mutates pivotField)
// -------------------------------------------------------------------------
#[test]
fn ocr_pivot_m9_set_pivot_layout_scoped_to_root_element() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m9_layout.xlsx");
    write_zip_parts(
        &path,
        &[(
            "xl/pivotTables/pivotTable1.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?><x:pivotTableDefinition xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="P1" cacheId="1"><x:pivotFields count="1"><x:pivotField compact="0" outline="0" showAll="0"/></x:pivotFields></x:pivotTableDefinition>"#,
        )],
    );

    let changed = pivot_xml::set_pivot_layout(&path, true).unwrap();
    assert_eq!(changed, 1);

    let xml = zip_read_str(&path, "xl/pivotTables/pivotTable1.xml");
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let root = doc.root_element();
    assert_eq!(root.attribute("compact"), Some("1"));
    assert_eq!(root.attribute("compactData"), Some("1"));
    assert_eq!(root.attribute("outline"), Some("0"));
    assert_eq!(root.attribute("outlineData"), Some("0"));
    let pf = doc.descendants().find(|n| n.is_element() && n.tag_name().name() == "pivotField").unwrap();
    assert_eq!(pf.attribute("compact"), Some("0"), "Child <pivotField> compact must NOT be mutated");
    assert_eq!(pf.attribute("outline"), Some("0"), "Child <pivotField> outline must NOT be mutated");

    // Verify helper exports remain accessible
    let _ = (Workbook::new_blank(), typed_member_key(&Value::Empty, &GroupBy::None, false), member_caption("x"));
}
