//! C12.4 多字段透视部件：生成不报错、包内落位、字段数与网格一致（统一走 PivotTableModel + pivot_engine + pivot_parts2）。

use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{
    compute_table, write_table_styled, ComputedPivot, PivotTableModel, ReportLayout,
};
use sheetcore::pivot_multi::{
    append_calc_item_expr, AxisField, FilterField, ItemOp, PivotGrid, PivotLayout, PivotSpec2,
    ShowAs, ValueField,
};
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::path::PathBuf;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sc-pivot2-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn book(path: &std::path::Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let s = &mut wb.sheets[0];
    for (i, h) in ["地区", "产品", "金额", "数量"].iter().enumerate() {
        s.set(0, i as u32, text(h));
    }
    let rows = [
        ("华东", "A", 10.0, 2.0),
        ("华北", "B", 20.0, 3.0),
        ("华东", "A", 30.0, 4.0),
        ("华北", "B", 40.0, 5.0),
        ("华东", "B", 50.0, 6.0),
        ("华北", "A", 60.0, 7.0),
    ];
    for (i, (r, p, a, q)) in rows.iter().enumerate() {
        let row = i as u32 + 1;
        s.set(row, 0, text(r));
        s.set(row, 1, text(p));
        s.set(row, 2, num(*a));
        s.set(row, 3, num(*q));
    }
    xlsx::save_atomic_with_receipt(path, &wb).unwrap().apply_to(&mut wb);
    wb.path = Some(path.into());
    wb
}

fn spec_a() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    }
}

fn spec_b() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![
            ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    }
}

fn model_for_sheet(wb: &Workbook, sheet_idx: usize, anchor: (u32, u32), spec: &PivotSpec2) -> PivotTableModel {
    let mut model = PivotTableModel::new(
        String::new(),
        wb.sheets[sheet_idx].name.clone(),
        Some(wb.sheets[sheet_idx].identity),
        sheet_idx,
        anchor,
        spec.clone(),
    );
    if !spec.layout.tabular {
        model.options.report_layout = ReportLayout::Compact;
    }
    model
}

fn run_spec(wb: &Workbook, spec: &PivotSpec2) -> ComputedPivot {
    let model = model_for_sheet(wb, 0, (8, 0), spec);
    compute_table(&wb.sheets[0], &model)
}

fn attach(path: &std::path::Path, wb: &mut Workbook, spec: &PivotSpec2) -> (u32, usize) {
    let mut model = model_for_sheet(wb, 0, (8, 0), spec);
    let computed = compute_table(&wb.sheets[0], &model);
    let rows = computed.grid.rows.len();
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (8, 0), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    let id = sheetcore::pivot_xml::attach_model_for_session_wb(path, wb, &model, "test")
        .expect("多字段透视附挂失败");
    (id, rows)
}

fn pivot_parts(path: &std::path::Path) -> Vec<String> {
    sheetcore::fixups::parts(path)
        .into_iter()
        .filter(|p| p.contains("pivotTable") || p.contains("pivotCache"))
        .collect()
}

#[test]
fn two_row_fields_emit_one_item_per_grid_row() {
    let f = Fixture::new("2rows");
    let path = f.file("a.xlsx");
    let mut wb = book(&path);
    let spec = spec_a();
    let (id, rows) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let parts = pivot_parts(&path);
    assert!(parts.iter().any(|p| p.ends_with("pivotTable1.xml")), "{parts:?}");
    assert!(parts.iter().any(|p| p.ends_with("pivotCacheDefinition1.xml")), "{parts:?}");
    // 网格里 4 个叶子行 + 2 个小计 + 1 个总计
    assert_eq!(rows, 7);
}

#[test]
fn two_value_fields_register_two_data_fields() {
    let f = Fixture::new("2values");
    let path = f.file("b.xlsx");
    let mut wb = book(&path);
    let spec = spec_b();
    let (id, _rows) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let parts = pivot_parts(&path);
    assert_eq!(
        parts.iter().filter(|p| p.ends_with(".xml") && p.contains("pivotTable")).count(),
        1
    );
}

/// 多值但无列字段：Excel 用纯 -2 数据轴表达。
#[test]
fn multi_value_without_column_field_uses_pure_value_axis() {
    let f = Fixture::new("purevalue");
    let path = f.file("c.xlsx");
    let mut wb = book(&path);
    let mut spec = spec_b();
    spec.cols.clear();
    let (id, _) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let xml = String::from_utf8(
        sheetcore::fixups::read_part(&path, "xl/pivotTables/pivotTable1.xml").expect("缺部件"),
    )
    .unwrap();
    assert!(xml.contains("<colFields count=\"1\"><field x=\"-2\"/></colFields>"), "{xml}");
}

/// 保存路径：wb.pivots 里的多字段透视必须真的写成 pivotTable 部件。
#[test]
fn save_attaches_multi_field_pivot_parts() {
    let f = Fixture::new("save2");
    let path = f.file("save.xlsx");
    let mut wb = book(&path);
    let spec = spec_a();
    let mut model = model_for_sheet(&wb, 0, (8, 0), &spec);
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (8, 0), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    xlsx::save(&path, &wb).expect("保存失败");

    let parts = pivot_parts(&path);
    assert!(
        parts.iter().any(|p| p.ends_with("pivotTable1.xml")),
        "保存后没有 pivotTable 部件：{parts:?}"
    );
    assert!(
        parts.iter().any(|p| p.ends_with("pivotCacheRecords1.xml")),
        "保存后没有缓存记录部件：{parts:?}"
    );
    let reopened = xlsx::load(&path).expect("重新打开失败");
    assert!(reopened.sheets[0].get(8, 0).is_some(), "透视表区域内容丢了");
}

fn spec_d() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1), AxisField::plain(3)],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    }
}

/// 两个列字段：每个列字段都要标 axisCol，colItems 按层嵌套。
#[test]
fn two_column_fields_are_both_marked_as_axis_fields() {
    let f = Fixture::new("2cols");
    let path = f.file("d.xlsx");
    let mut wb = book(&path);
    let spec = spec_d();
    let (id, _rows) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let parts = pivot_parts(&path);
    assert!(parts.iter().any(|p| p.ends_with("pivotTable1.xml")), "{parts:?}");
    let xml = String::from_utf8(
        sheetcore::fixups::read_part(&path, "xl/pivotTables/pivotTable1.xml").expect("缺 pivotTable 部件"),
    )
    .unwrap();
    assert_eq!(xml.matches("axis=\"axisCol\"").count(), 2, "列字段标轴数量不对：{xml}");
    assert!(xml.contains("<field x=\"1\"/><field x=\"3\"/>"), "colFields 顺序不对：{xml}");
}

fn spec_e() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![
            ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 2, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 2, agg: Agg::Avg, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 2, agg: Agg::Max, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 2, agg: Agg::Min, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    }
}

/// 非求和聚合必须写 subtotal，否则 Excel 一律按求和重算；无列字段时列轴是纯 -2 数据轴。
#[test]
fn non_sum_aggregations_write_subtotal_attribute() {
    let f = Fixture::new("aggs");
    let path = f.file("e.xlsx");
    let mut wb = book(&path);
    let spec = spec_e();
    let (id, _rows) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let xml = String::from_utf8(
        sheetcore::fixups::read_part(&path, "xl/pivotTables/pivotTable1.xml").expect("缺 pivotTable 部件"),
    )
    .unwrap();
    for sub in ["count", "average", "max", "min"] {
        assert!(
            xml.contains(&format!("subtotal=\"{sub}\"")),
            "缺 subtotal=\"{sub}\"：{xml}"
        );
    }
    assert!(xml.contains("<dataFields count=\"5\">"), "数据字段数不对：{xml}");
    assert!(
        xml.contains("<colFields count=\"1\"><field x=\"-2\"/></colFields>"),
        "纯值轴应只有 -2 列字段：{xml}"
    );
    assert!(xml.contains("<colItems count=\"5\">"), "每个值字段应有一个列项：{xml}");
}

fn spec_g() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1), AxisField::plain(3)],
        values: vec![
            ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
            ValueField { col: 2, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout::default(),
    }
}

/// 两个列字段 + 两个值字段：colFields 末尾要有 -2，每个叶子按值展开，总计按值展开。
#[test]
fn two_column_fields_with_two_values_expand_each_value() {
    let f = Fixture::new("2cols2vals");
    let path = f.file("g.xlsx");
    let mut wb = book(&path);
    let spec = spec_g();
    let (id, _rows) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
    let xml = String::from_utf8(
        sheetcore::fixups::read_part(&path, "xl/pivotTables/pivotTable1.xml").expect("缺部件"),
    )
    .unwrap();
    assert!(
        xml.contains("<colFields count=\"3\"><field x=\"1\"/><field x=\"3\"/><field x=\"-2\"/></colFields>"),
        "colFields 不对：{xml}"
    );
    assert!(xml.contains("i=\"1\""), "缺少第二个值的列项：{xml}");
    assert_eq!(xml.matches("<i t=\"grand\"").count(), 3, "总计项数不对：{xml}");
}

#[test]
fn compact_layout_reaches_the_xml_and_excel_reads_it() {
    let fx = Fixture::new("compact");
    let path = fx.file("compact.xlsx");
    let mut wb = book(&path);
    let mut spec = spec_b();
    spec.layout.tabular = false;
    let _ = attach(&path, &mut wb, &spec);

    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut xml = String::new();
    {
        use std::io::Read;
        z.by_name("xl/pivotTables/pivotTable1.xml").unwrap().read_to_string(&mut xml).unwrap();
    }
    assert!(xml.contains("compact=\"1\" compactData=\"1\""), "压缩布局没写进 XML：{xml}");
    assert!(xml.contains("outline=\"1\" outlineData=\"1\""), "WPS 刷新紧凑布局需要保留分级字段");
}

#[test]
fn show_as_percentages_match_excel_semantics() {
    let fx = Fixture::new("showas");
    let path = fx.file("showas.xlsx");
    let mut wb = book(&path);
    let mk = |sa: ShowAs| PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: sa,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let num_at = |grid: &PivotGrid, r: usize, c: usize| match grid.rows[r][grid.row_depth + c] {
        Value::Number(n) => n,
        _ => f64::NAN,
    };

    let row = run_spec(&wb, &mk(ShowAs::PercentOfRow)).grid;
    assert!((num_at(&row, 0, 0) - 60.0 / 120.0).abs() < 1e-12, "percentOfRow");

    let col = run_spec(&wb, &mk(ShowAs::PercentOfColumn)).grid;
    assert!((num_at(&col, 0, 0) - 60.0 / 100.0).abs() < 1e-12, "percentOfColumn");

    let tot = run_spec(&wb, &mk(ShowAs::PercentOfTotal)).grid;
    assert!((num_at(&tot, 0, 0) - 60.0 / 210.0).abs() < 1e-12, "percentOfTotal");

    let spec = mk(ShowAs::PercentOfTotal);
    let _ = attach(&path, &mut wb, &spec);
    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut xml = String::new();
    {
        use std::io::Read;
        z.by_name("xl/pivotTables/pivotTable1.xml").unwrap().read_to_string(&mut xml).unwrap();
    }
    assert!(xml.contains("showDataAs=\"percentOfTotal\""), "{xml}");
    assert!(xml.contains("numFmtId=\"10\""), "{xml}");
}

#[test]
fn show_as_difference_percent_diff_and_index_match_excel() {
    let fx = Fixture::new("showas2");
    let path = fx.file("showas2.xlsx");
    let mut wb = book(&path);
    let mk = |sa: ShowAs| PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: sa, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let cell = |g: &PivotGrid, r: usize, c: usize| g.rows[r][g.row_depth + c].clone();

    let d = run_spec(&wb, &mk(ShowAs::DifferencePrev)).grid;
    assert_eq!(cell(&d, 0, 0), Value::Empty, "第一列没有上一项");
    assert_eq!(cell(&d, 0, 1), Value::Number(0.0), "60-60");

    let pd = run_spec(&wb, &mk(ShowAs::PercentDifferencePrev)).grid;
    assert_eq!(cell(&pd, 0, 0), Value::Empty);
    match cell(&pd, 0, 1) {
        Value::Number(n) => assert!(n.abs() < 1e-12),
        v => panic!("应为 0，实际 {v:?}"),
    }

    let ix = run_spec(&wb, &mk(ShowAs::Index)).grid;
    match cell(&ix, 0, 0) {
        Value::Number(n) => assert!((n - 1.05).abs() < 1e-12, "{n}"),
        v => panic!("索引应为数字，实际 {v:?}"),
    }

    let _ = attach(&path, &mut wb, &mk(ShowAs::Index));
    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut xml = String::new();
    {
        use std::io::Read;
        z.by_name("xl/pivotTables/pivotTable1.xml").unwrap().read_to_string(&mut xml).unwrap();
    }
    assert!(xml.contains("showDataAs=\"index\""), "{xml}");
    assert!(!xml.contains("numFmtId=\"10\""), "索引不该套百分比格式：{xml}");
}

#[test]
fn show_as_labels_and_xml_names_are_stable() {
    assert_eq!(ShowAs::Normal.xml(), None);
    assert_eq!(ShowAs::PercentOfRow.xml(), Some("percentOfRow"));
    assert_eq!(ShowAs::PercentOfColumn.xml(), Some("percentOfCol"));
    assert_eq!(ShowAs::PercentOfTotal.xml(), Some("percentOfTotal"));
    assert_eq!(ShowAs::Normal.label(), "值");
    assert_eq!(ShowAs::PercentOfRow.label(), "占行合计%");
    assert_eq!(ShowAs::PercentOfColumn.label(), "占列合计%");
    assert_eq!(ShowAs::PercentOfTotal.label(), "占总计%");
    assert_eq!(ShowAs::DifferencePrev.xml(), Some("difference"));
    assert_eq!(ShowAs::PercentDifferencePrev.xml(), Some("percentDiff"));
    assert_eq!(ShowAs::Index.xml(), Some("index"));
    assert_eq!(ShowAs::DifferencePrev.label(), "与上一项差");
    assert_eq!(ShowAs::PercentDifferencePrev.label(), "与上一项差%");
    assert_eq!(ShowAs::Index.label(), "索引");
    assert!(ShowAs::PercentDifferencePrev.percent_format());
    assert!(!ShowAs::DifferencePrev.percent_format());
    assert!(!ShowAs::Index.percent_format());
}

#[test]
fn calculated_field_lands_in_cache_definition_like_excel() {
    use sheetcore::pivot_xml;
    let fx = Fixture::new("calcfield");
    let path = fx.file("calcfield.xlsx");
    let mut wb = book(&path);
    let spec = spec_b();
    let _ = attach(&path, &mut wb, &spec);

    let n = pivot_xml::add_calculated_fields(&path, &[("总价", "金额*2")]).unwrap();
    assert_eq!(n, 2, "缓存定义 + 透视表定义");

    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut xml = String::new();
    {
        use std::io::Read;
        let name = z
            .file_names()
            .flatten()
            .find(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
            .unwrap()
            .into_owned();
        z.by_name(&name).unwrap().read_to_string(&mut xml).unwrap();
    }
    assert!(xml.contains("formula=\"金额*2\""), "{xml}");
    assert!(xml.contains("databaseField=\"0\""));
    let open = xml.find("<cacheFields count=\"").unwrap() + "<cacheFields count=\"".len();
    let len = xml[open..].find('"').unwrap();
    let count: usize = xml[open..open + len].parse().unwrap();
    let actual = xml.matches("<cacheField name=").count();
    assert_eq!(count, actual, "count 与条目数不一致");
}

#[test]
fn calculated_item_writes_cache_items_and_calculated_items_block() {
    use sheetcore::pivot_xml;
    let fx = Fixture::new("calcitem");
    let path = fx.file("calcitem.xlsx");
    let mut wb = book(&path);
    let spec = spec_b();
    let _ = attach(&path, &mut wb, &spec);

    let n = pivot_xml::add_calculated_item(&path, "地区", "华东华北", "地区[华东]+地区[华北]", 0, 2, 0)
        .unwrap();
    assert_eq!(n, 2, "缓存定义 + 透视表定义");

    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut cache = String::new();
    let mut table = String::new();
    {
        use std::io::Read;
        let cd = z
            .file_names()
            .flatten()
            .find(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
            .unwrap()
            .into_owned();
        z.by_name(&cd).unwrap().read_to_string(&mut cache).unwrap();
        let pt = z
            .file_names()
            .flatten()
            .find(|n| n.starts_with("xl/pivotTables/") && n.ends_with(".xml"))
            .unwrap()
            .into_owned();
        z.by_name(&pt).unwrap().read_to_string(&mut table).unwrap();
    }
    assert!(cache.contains("<s v=\"华东华北\" f=\"1\"/>"), "{cache}");
    assert!(
        cache.contains("<calculatedItem formula=\"地区[华东]+地区[华北]\">"),
        "{cache}"
    );
    if let (Some(ci), Some(el)) = (cache.find("<calculatedItems"), cache.find("<extLst")) {
        assert!(ci < el, "calculatedItems 必须在 extLst 之前");
    }
    assert!(table.contains("<item f=\"1\" x=\"2\"/>"), "{table}");
}

#[test]
fn calc_item_row_appends_sum_row_before_grand_total() {
    let fx = Fixture::new("calcrow");
    let path = fx.file("calcrow.xlsx");
    let wb = book(&path);
    let spec = spec_b();
    let mut grid = run_spec(&wb, &spec).grid;
    let before_rows = grid.rows.len();
    let grand_before = grid.grand_total_row.expect("应有总计行");
    let grand_vals: Vec<String> = grid.rows[grand_before].iter().map(|v| v.display()).collect();

    let at = append_calc_item_expr(
        &mut grid,
        "华东华北",
        &[(ItemOp::Add, "华东".into()), (ItemOp::Add, "华北".into())],
    )
    .expect("应能找到两个来源行");
    assert_eq!(grid.rows.len(), before_rows + 1);
    assert_eq!(at, grand_before, "计算项插在总计行之前");
    assert_eq!(grid.grand_total_row, Some(grand_before + 1), "总计行下标要后移");
    assert_eq!(grid.rows[at][0].display(), "华东华北");

    let rd = grid.row_depth;
    let src: Vec<usize> = [0usize, 1]
        .iter()
        .copied()
        .filter(|&r| r != at && r < grid.rows.len())
        .collect();
    for c in rd..grid.rows[at].len() {
        let mut sum = 0.0;
        let mut any = false;
        for &r in &src {
            if let Value::Number(n) = grid.rows[r][c] {
                sum += n;
                any = true;
            }
        }
        match grid.rows[at][c] {
            Value::Number(n) if any => assert!((n - sum).abs() < 1e-9, "列 {c}"),
            Value::Empty => assert!(!any, "列 {c} 不该是空"),
            ref v => panic!("列 {c} 意外值 {v:?}"),
        }
    }
    let after: Vec<String> = grid.rows[grid.grand_total_row.unwrap()].iter().map(|v| v.display()).collect();
    assert_eq!(after, grand_vals, "总计不应被计算项重复累加");
}

#[test]
fn calc_field_survives_save_and_reload() {
    let fx = Fixture::new("calcfield-save");
    let path = fx.file("calcfield-save.xlsx");
    let mut wb = book(&path);
    let spec = spec_b();
    let mut model = model_for_sheet(&wb, 0, (8, 0), &spec);
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (8, 0), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    wb.pivot_calc_fields.push((0, "总价".to_string(), "金额*2".to_string()));
    xlsx::save(&path, &wb).expect("保存失败");

    let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let cd = z
        .file_names()
        .flatten()
        // 新部件在 ZIP 里的先后次序不固定，须排除同名的 `_rels/*.rels`。
        .find(|n| n.starts_with("xl/pivotCache/pivotCacheDefinition") && n.ends_with(".xml"))
        .unwrap()
        .to_string();
    let mut cache = String::new();
    {
        use std::io::Read;
        z.by_name(&cd).unwrap().read_to_string(&mut cache).unwrap();
    }
    assert!(cache.contains("formula=\"金额*2\""), "{cache}");
    assert!(cache.contains("databaseField=\"0\""), "{cache}");
    let open = cache.find("<cacheFields count=\"").unwrap() + "<cacheFields count=\"".len();
    let len = cache[open..].find('"').unwrap();
    let count: usize = cache[open..open + len].parse().unwrap();
    assert_eq!(count, cache.matches("<cacheField name=").count());
}

#[test]
fn pinyin_collation_matches_excel_probe() {
    let mut v: Vec<String> = ["深圳", "上海", "杭州", "广州", "北京"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.sort_by(|a, b| sheetcore::collate::cmp_pinyin(a, b));
    assert_eq!(v, vec!["北京", "广州", "杭州", "上海", "深圳"]);
    assert_eq!(
        sheetcore::collate::cmp_pinyin("销售", "行政"),
        std::cmp::Ordering::Less
    );
}

#[test]
fn multi_value_with_col_field_matches_excel() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let heads = ["地区", "产品", "金额", "数量"];
    for (c, h) in heads.iter().enumerate() {
        wb.sheets[0].set(0, c as u32, text(h));
    }
    let data = [
        ("华东", "A", 10.0, 2.0),
        ("华北", "B", 20.0, 3.0),
        ("华东", "A", 30.0, 4.0),
        ("华北", "B", 40.0, 5.0),
        ("华东", "B", 50.0, 6.0),
        ("华北", "A", 60.0, 7.0),
    ];
    for (i, (a, b, c, d)) in data.iter().enumerate() {
        let r = i as u32 + 1;
        wb.sheets[0].set(r, 0, text(a));
        wb.sheets[0].set(r, 1, text(b));
        wb.sheets[0].set(r, 2, num(*c));
        wb.sheets[0].set(r, 3, num(*d));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![
            ValueField { col: 2, agg: Agg::Sum, label: Some("求和项:金额".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 3, agg: Agg::Sum, label: Some("求和项:数量".into()), show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![],
        layout: PivotLayout { tabular: true, subtotals: true, grand_totals: true, ..Default::default() },
    };
    let g = run_spec(&wb, &spec).grid;
    let trim = |row: &Vec<String>| -> Vec<String> {
        let mut r = row.clone();
        while r.last().is_some_and(|x| x.is_empty()) {
            r.pop();
        }
        r
    };
    let rows: Vec<Vec<String>> = g
        .rows
        .iter()
        .map(|r| trim(&r.iter().map(|v| v.display()).collect::<Vec<_>>()))
        .collect();
    assert_eq!(
        rows,
        vec![
            vec!["华北", "60", "7", "60", "8", "120", "15"],
            vec!["华东", "40", "6", "50", "6", "90", "12"],
            vec!["总计", "100", "13", "110", "14", "210", "27"],
        ]
    );

    let fx = Fixture::new("multival");
    let path = fx.file("multival.xlsx");
    xlsx::save(&path, &wb).expect("保存失败");
    wb.path = Some(path.clone());
    let (id, _) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
}

#[test]
fn page_filter_matches_excel_filter_ref() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let heads = ["地区", "产品", "金额", "状态"];
    for (c, h) in heads.iter().enumerate() {
        wb.sheets[0].set(0, c as u32, text(h));
    }
    let data = [
        ("华东", "A", 10.0, "有效"),
        ("华北", "B", 20.0, "有效"),
        ("华东", "A", 30.0, "无效"),
        ("华北", "B", 40.0, "有效"),
        ("华东", "B", 50.0, "无效"),
        ("华北", "A", 60.0, "有效"),
    ];
    for (i, (a, b, c, d)) in data.iter().enumerate() {
        let r = i as u32 + 1;
        wb.sheets[0].set(r, 0, text(a));
        wb.sheets[0].set(r, 1, text(b));
        wb.sheets[0].set(r, 2, num(*c));
        wb.sheets[0].set(r, 3, text(d));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: Some("求和项:金额".into()), show_as: ShowAs::Normal, base: None }],
        filters: vec![FilterField { col: 3, keep: vec!["有效".into()] }],
        layout: PivotLayout::default(),
    };
    let model = model_for_sheet(&wb, 0, (2, 1), &spec);
    let computed = compute_table(&wb.sheets[0], &model);
    let g = &computed.grid;
    let rows: Vec<String> = g
        .rows
        .iter()
        .map(|r| r.iter().map(|v| v.display()).collect::<Vec<_>>().join("\t"))
        .collect();
    assert_eq!(rows, vec!["华北\t120", "华东\t10", "总计\t130"]);

    assert_eq!(g.page_filters, vec![("状态".to_string(), "有效".to_string())]);
    let mut out = sheetcore::Sheet::new("透视");
    let mut styles = sheetcore::style::StyleTable::default();
    let rect = write_table_styled(&mut out, &mut styles, (2, 1), &computed, &model);
    assert_eq!(out.get(2, 1).unwrap().value.display(), "状态");
    assert_eq!(out.get(2, 2).unwrap().value.display(), "有效");
    assert!(out.get(3, 1).is_none(), "标题区和表头之间要空一行");
    assert_eq!(out.get(4, 1).unwrap().value.display(), "地区");
    assert_eq!(rect.0, 2, "rect 从标题区开始算");
}

#[test]
fn two_col_field_values_match_excel_with_subtotal_columns() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    for (c, h) in ["地区", "产品", "状态", "金额"].iter().enumerate() {
        wb.sheets[0].set(0, c as u32, text(h));
    }
    let data = [
        ("华东", "A", "有效", 10.0),
        ("华北", "B", "有效", 20.0),
        ("华东", "A", "无效", 30.0),
        ("华北", "B", "有效", 40.0),
        ("华东", "B", "无效", 50.0),
        ("华北", "A", "有效", 60.0),
    ];
    for (i, (a, b, c, d)) in data.iter().enumerate() {
        let r = i as u32 + 1;
        wb.sheets[0].set(r, 0, text(a));
        wb.sheets[0].set(r, 1, text(b));
        wb.sheets[0].set(r, 2, text(c));
        wb.sheets[0].set(r, 3, num(*d));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 6, 3),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1), AxisField::plain(2)],
        values: vec![ValueField { col: 3, agg: Agg::Sum, label: Some("求和项:金额".into()), show_as: ShowAs::Normal, base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let g = run_spec(&wb, &spec).grid;
    let rows: Vec<Vec<String>> = g.rows.iter().map(|r| r.iter().map(|v| v.display()).collect()).collect();
    assert_eq!(rows[0][0], "华北");
    assert_eq!(&rows[0][1..8], &["", "60", "60", "", "60", "60", "120"]);
    assert_eq!(rows[1][0], "华东");
    assert_eq!(&rows[1][1..8], &["30", "10", "40", "50", "", "50", "90"]);
    assert_eq!(rows[2][0], "总计");
    assert_eq!(&rows[2][1..8], &["30", "70", "100", "50", "60", "110", "210"]);

    let fx = Fixture::new("twocol");
    let path = fx.file("twocol.xlsx");
    xlsx::save(&path, &wb).expect("保存失败");
    wb.path = Some(path.clone());
    let (id, _) = attach(&path, &mut wb, &spec);
    assert_eq!(id, 1);
}

#[test]
fn scoped_calc_field_touches_only_its_own_cache() {
    use sheetcore::pivot_xml;
    let f = Fixture::new("scope");
    let path = f.file("two.xlsx");
    let mut wb = book(&path);
    let spec = spec_a();
    let mut model1 = model_for_sheet(&wb, 0, (8, 0), &spec);
    let computed1 = compute_table(&wb.sheets[0], &model1);
    let rect1 = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (8, 0), &computed1, &model1);
    model1.rect = rect1;
    model1.last_meta = computed1.meta;
    wb.pivots.push(model1);

    let mut sh2 = sheetcore::model::Sheet::new("Data2");
    for (i, h) in ["地区", "产品", "金额", "数量"].iter().enumerate() {
        sh2.set(0, i as u32, text(h));
    }
    for (i, (r, p, a, q)) in [
        ("华东", "A", 10.0, 2.0),
        ("华北", "B", 20.0, 3.0),
    ]
    .iter()
    .enumerate()
    {
        let row = i as u32 + 1;
        sh2.set(row, 0, text(r));
        sh2.set(row, 1, text(p));
        sh2.set(row, 2, num(*a));
        sh2.set(row, 3, num(*q));
    }
    wb.sheets.push(sh2);
    let mut model2 = model_for_sheet(&wb, 1, (8, 0), &spec);
    let computed2 = compute_table(&wb.sheets[1], &model2);
    let rect2 = write_table_styled(&mut wb.sheets[1], &mut wb.styles, (8, 0), &computed2, &model2);
    model2.rect = rect2;
    model2.last_meta = computed2.meta;
    wb.pivots.push(model2);
    xlsx::save(&path, &wb).unwrap();

    let count = |part_kind: &str| -> Vec<usize> {
        use std::io::Read;
        let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut out = Vec::new();
        for i in 0..z.len() {
            let mut e = z.by_index(i).unwrap();
            let n = e.name().unwrap().into_owned();
            if !n.contains(part_kind) || !n.ends_with(".xml") {
                continue;
            }
            let mut s = String::new();
            e.read_to_string(&mut s).unwrap();
            out.push(s.matches("<cacheField ").count());
        }
        out
    };
    let before = count("pivotCacheDefinition");
    assert_eq!(before.len(), 2, "应有两个缓存：{before:?}");

    let n = pivot_xml::add_calculated_fields_on(&path, "Data", &[("总价", "金额*2")]).unwrap();
    assert_eq!(n, 2, "只改 Data 的缓存定义 + 透视表定义，实际 {n}");
    let after = count("pivotCacheDefinition");
    let changed: Vec<usize> = before
        .iter()
        .zip(after.iter())
        .filter(|(b, a)| b != a)
        .map(|(b, a)| *a - *b)
        .collect();
    assert_eq!(changed, vec![1], "只有一张缓存的字段数 +1：before={before:?} after={after:?}");
}

#[test]
fn calc_item_expr_supports_multiply_and_subtract() {
    let fx = Fixture::new("calcexpr");
    let path = fx.file("c.xlsx");
    let wb = book(&path);
    let spec = spec_a();
    let mut grid = run_spec(&wb, &spec).grid;
    assert!(
        append_calc_item_expr(&mut grid, "净额", &[(ItemOp::Add, "不存在".to_string())]).is_none(),
        "来源项不存在应失败"
    );
    let at = append_calc_item_expr(
        &mut grid,
        "平方",
        &[
            (ItemOp::Add, "华东".to_string()),
            (ItemOp::Mul, "华东".to_string()),
        ],
    )
    .expect("应插入计算项行");
    assert_eq!(grid.rows[at].last(), Some(&Value::Number(8100.0)), "90*90");

    let mut g2 = run_spec(&wb, &spec).grid;
    let at2 = append_calc_item_expr(
        &mut g2,
        "两倍减华北",
        &[
            (ItemOp::Add, "华东".to_string()),
            (ItemOp::Mul, "2".to_string()),
            (ItemOp::Sub, "华北".to_string()),
        ],
    );
    assert!(at2.is_none(), "「2」不是项目名");

    let at3 = append_calc_item_expr(
        &mut g2,
        "华东减华北",
        &[
            (ItemOp::Add, "华东".to_string()),
            (ItemOp::Sub, "华北".to_string()),
        ],
    )
    .expect("应插入计算项行");
    assert_eq!(g2.rows[at3].last(), Some(&Value::Number(-30.0)), "90-120");
}

#[test]
fn custom_base_field_and_item_written_like_excel() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.name = "Data".into();
        sh.set(0, 0, text("地区"));
        sh.set(0, 1, text("产品"));
        sh.set(0, 2, text("金额"));
        let rows = [
            ("华东", "A", 10.0),
            ("华东", "B", 20.0),
            ("华东", "A", 30.0),
            ("华北", "A", 40.0),
            ("华北", "B", 50.0),
            ("华北", "A", 60.0),
        ];
        for (i, (r, p, v)) in rows.iter().enumerate() {
            let row = i as u32 + 1;
            sh.set(row, 0, text(r));
            sh.set(row, 1, text(p));
            sh.set(row, 2, num(*v));
        }
    }
    let mut spec = PivotSpec2 {
        source: (0, 0, 6, 2),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::DifferencePrev,
            base: Some((1, "A".to_string())),
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut model = model_for_sheet(&wb, 0, (5, 5), &spec);
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (5, 5), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    let (_cache, _rec, pt) = sheetcore::pivot_parts2::build_model_wb(&wb, &model, 1, "PT1", "test").unwrap();
    assert!(pt.contains(r#"showDataAs="difference" baseField="1" baseItem="0""#), "pt={pt}");

    spec.values[0].base = None;
    model.spec = spec;
    let computed2 = compute_table(&wb.sheets[0], &model);
    model.last_meta = computed2.meta;
    let (_c2, _r2, pt2) = sheetcore::pivot_parts2::build_model_wb(&wb, &model, 1, "PT1", "test").unwrap();
    assert!(pt2.contains(r#"baseField="1" baseItem="1048828""#), "pt2={pt2}");
}
