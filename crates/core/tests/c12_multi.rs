//! C12.2 多字段透视：两层行、两个值、筛选、汇总、总计。

use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{compute_table, write_table_styled, ComputedPivot, PivotTableModel};
use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::style::StyleTable;

fn sheet() -> Sheet {
    let mut s = Sheet::new("数据");
    let head = ["地区", "城市", "产品", "销售额", "数量", "状态"];
    for (c, h) in head.iter().enumerate() {
        s.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
    }
    let rows: [(&str, &str, &str, Option<f64>, f64, &str); 6] = [
        ("华东", "上海", "甲", Some(100.0), 1.0, "有效"),
        ("华东", "上海", "乙", Some(50.0), 2.0, "有效"),
        ("华东", "杭州", "甲", Some(30.0), 3.0, "有效"),
        ("华北", "北京", "甲", Some(20.0), 4.0, "有效"),
        ("华北", "北京", "乙", None, 5.0, "有效"),
        ("华北", "天津", "甲", None, 6.0, "无效"),
    ];
    for (i, (region, city, prod, amount, qty, state)) in rows.iter().enumerate() {
        let r = i as u32 + 1;
        s.set(r, 0, Cell { value: Value::Text((*region).into()), formula: None });
        s.set(r, 1, Cell { value: Value::Text((*city).into()), formula: None });
        s.set(r, 2, Cell { value: Value::Text((*prod).into()), formula: None });
        if let Some(a) = amount {
            s.set(r, 3, Cell { value: Value::Number(*a), formula: None });
        }
        s.set(r, 4, Cell { value: Value::Number(*qty), formula: None });
        s.set(r, 5, Cell { value: Value::Text((*state).into()), formula: None });
    }
    // 天津的销售额写成文本 x，验证 Count 计非空、Sum 不计文本
    s.set(6, 3, Cell { value: Value::Text("x".into()), formula: None });
    // 天津保持「无效」，被筛选掉；清空筛选后它会带着文本 x 回来
    s
}

fn spec() -> PivotSpec2 {
    PivotSpec2 {
        source: (0, 0, 6, 5),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![AxisField::plain(2)],
        values: vec![
            ValueField { col: 3, agg: Agg::Sum, label: Some("销售额 求和".into()), show_as: ShowAs::Normal, base: None },
            ValueField { col: 4, agg: Agg::Count, label: Some("数量 计数".into()), show_as: ShowAs::Normal, base: None },
        ],
        filters: vec![FilterField { col: 5, keep: vec!["有效".into()] }],
        layout: PivotLayout { tabular: true, subtotals: true, grand_totals: true, ..Default::default() },
    }
}

fn run(s: &Sheet, sp: PivotSpec2) -> (PivotTableModel, ComputedPivot) {
    let mut model = PivotTableModel::new("PT".into(), s.name.clone(), Some(s.identity), 0, (3, 2), sp);
    model.options.repeat_labels = true;
    let computed = compute_table(s, &model);
    (model, computed)
}

#[test]
fn two_row_fields_two_values_and_a_filter() {
    let s = sheet();
    let (_, c) = run(&s, spec());
    let g = &c.grid;
    assert_eq!(g.headers.len(), 3, "一列字段 + 多值：字段名行/列标签行/值名行");
    assert_eq!(
        g.headers[2],
        vec!["地区", "城市", "销售额 求和", "数量 计数", "销售额 求和", "数量 计数", "", ""],
        "最下一行表头是行字段名 + 各列叶子的值名"
    );
    assert_eq!(
        g.headers[1],
        vec!["", "", "甲", "甲", "乙", "乙", "销售额 求和汇总", "数量 计数汇总"]
    );
    assert_eq!(
        g.rows[0][..2].iter().map(|v| v.display()).collect::<Vec<_>>(),
        vec!["华北", "北京"]
    );
    assert_eq!(g.rows[0][3], Value::Number(1.0), "北京 甲 只有一条记录，数量计数 1");
}

#[test]
fn subtotal_grand_total_and_filter_semantics() {
    let s = sheet();
    let (_, c) = run(&s, spec());
    let g = &c.grid;
    let labels: Vec<String> = g.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(
        labels,
        vec!["华北", "华北 汇总", "华东", "华东", "华东 汇总", "总计"],
        "拼音序：华北(bei) 在 华东(dong) 前"
    );
    assert_eq!(g.rows[0][2], Value::Number(20.0));
    assert_eq!(g.rows[0][4], Value::Empty, "北京乙销售额为空，无数值单元格");
    assert_eq!(g.rows[0][5], Value::Number(1.0), "北京乙只有一条记录，数量计数 1");
    assert_eq!(g.rows[2][2], Value::Number(30.0), "杭州(hangzhou) 排在 上海 前");
    assert_eq!(g.rows[3][2], Value::Number(100.0));
    assert_eq!(g.rows[4][2], Value::Number(130.0), "华东 甲 销售额汇总");
    assert_eq!(g.rows[4][3], Value::Number(2.0), "华东 甲 计数 2");
    let total = g.grand_total_row.expect("应有总计行");
    assert_eq!(g.rows[total][2], Value::Number(150.0), "总计 甲 销售额");
    assert_eq!(g.rows[total][3], Value::Number(3.0), "总计 甲 计数 1+1+1");
    assert_eq!(g.rows[total][4], Value::Number(50.0), "总计 乙 销售额");
}

#[test]
fn clearing_the_filter_keeps_all_rows_and_recomputes() {
    let s = sheet();
    let mut sp = spec();
    sp.filters.clear();
    let (_, c) = run(&s, sp);
    let g = &c.grid;
    assert_eq!(
        g.rows.iter().filter(|r| r[0].display().starts_with("华北")).count(),
        3,
        "去掉筛选后天津那一行要回来（北京 + 天津 + 汇总）"
    );
    let total = g.grand_total_row.unwrap();
    assert_eq!(g.rows[total][2], Value::Number(150.0), "全部销售额 100+30+20+0（文本 x 不计）");
    assert_eq!(g.rows[total][3], Value::Number(4.0), "甲计数含文本 x");
}

#[test]
fn no_row_field_degrades_to_grand_total_only() {
    let s = sheet();
    let mut sp = spec();
    sp.rows.clear();
    let (_, c) = run(&s, sp);
    let g = &c.grid;
    assert_eq!(g.headers[0].len(), 6, "两个产品各占两列，右侧两列为各值总计");
    assert_eq!(g.rows.len(), 1, "无行字段时只输出一次汇总");
    let last = &g.rows[0];
    assert_eq!(last, &[Value::Number(150.), Value::Number(3.), Value::Number(50.),
        Value::Number(2.), Value::Number(200.), Value::Number(5.)]);
}

#[test]
fn write_grid_lands_values_at_the_target_anchor() {
    let s = sheet();
    let (model, c) = run(&s, spec());
    let g = &c.grid;
    let mut out = Sheet::new("透视");
    let mut styles = StyleTable::default();
    let rect = write_table_styled(&mut out, &mut styles, (3, 2), &c, &model);
    assert_eq!(rect.0, 3);
    assert_eq!(rect.1, 2);
    let mut hdr0 = None;
    for r in 3..=rect.2 {
        if out.get(r, 2).map(|c| c.value.display()).as_deref() == Some("地区") {
            hdr0 = Some(r);
            break;
        }
    }
    assert!(hdr0.is_some(), "应能找到表头首行");
    let mut hdr_row = None;
    let mut row_bj = None;
    for r in 3..=rect.2 {
        if out.get(r, 4).map(|c| c.value.display()).as_deref() == Some("销售额 求和") {
            hdr_row = Some(r);
        }
        if out.get(r, 2).map(|c| c.value.display()).as_deref() == Some("华北") {
            row_bj = Some(r);
        }
    }
    assert!(hdr_row.is_some(), "应能找到值名表头行");
    let rb = row_bj.expect("应能找到华北行");
    assert_eq!(out.get(rb, 4).map(|c| c.value.display()).unwrap_or_default(), "20");
    let expect_last =
        3 + g.page_filters.len() as u32 + 1 + g.headers.len() as u32 + g.rows.len() as u32 - 1;
    assert_eq!(rect.2, expect_last);
}
