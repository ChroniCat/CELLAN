//! 没勾的标签不占行列，结果从目标格开始写。
#![cfg(test)]
use super::*;

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}
fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

/// 目标表 A1 起放 40，右下方已有数据和公式。源表 A1:B2 含行、列标签。
fn book() -> Workbook {
    let mut wb = Workbook::new_blank();
    let mut out = Sheet::new("结果");
    out.set(1, 1, number(7100.0));
    out.set(2, 1, number(900.0));
    out.set(1, 3, Cell { value: Value::Number(8000.0), formula: Some("=SUM(B2:B3)".into()) });
    let mut other = Sheet::new("Other");
    other.set(0, 0, text("地区"));
    other.set(0, 1, text("金额"));
    other.set(1, 0, text("北京"));
    other.set(1, 1, number(40.0));
    wb.sheets = vec![out, other];
    wb
}

fn run(rect: (u32, u32, u32, u32), row_labels: bool, col_labels: bool) -> Workbook {
    let mut wb = book();
    let src = [SheetSource { label: "Other".into(), sheet: wb.sheet(1), rect }];
    let plan = plan_consolidate_at((0, 0), &src, ConsFn::Sum, row_labels, col_labels).unwrap();
    validate_target_sheet(wb.sheet(0), &plan).unwrap();
    apply_plan(&mut wb, 0, plan);
    crate::formula::recalc_all_force(&mut wb);
    wb
}

#[test]
fn m5p1_1341_values_start_at_the_target_when_labels_are_off() {
    // 两个都不勾，40 写在 A1，原有 B2 和它的合计不变。
    let wb = run((1, 1, 1, 1), false, false);
    let out = wb.sheet(0);
    assert_eq!(out.value(0, 0), Value::Number(40.0));
    assert_eq!(out.value(1, 1), Value::Number(7100.0));
    assert_eq!(out.value(1, 3), Value::Number(8000.0));
    assert_eq!(out.used_bounds(), Some((0, 0, 2, 3)));
    // 只勾首行，标题在 A1，40 在 A2。
    let wb = run((0, 1, 1, 1), true, false);
    let out = wb.sheet(0);
    assert_eq!((out.value(0, 0).display(), out.value(1, 0)), ("金额".into(), Value::Number(40.0)));
    assert_eq!((out.value(0, 1), out.value(1, 1)), (Value::Empty, Value::Number(7100.0)));
    // 只勾最左列，标签在 A1，40 在 B1。
    let wb = run((1, 0, 1, 1), false, true);
    let out = wb.sheet(0);
    assert_eq!((out.value(0, 0).display(), out.value(0, 1)), ("北京".into(), Value::Number(40.0)));
    assert_eq!((out.value(1, 0), out.value(1, 1)), (Value::Empty, Value::Number(7100.0)));
    // 两个都勾，数据从 B2 开始。
    let wb = run((0, 0, 1, 1), true, true);
    let out = wb.sheet(0);
    assert_eq!((out.value(0, 1).display(), out.value(1, 0).display()), ("金额".into(), "北京".into()));
    assert_eq!(out.value(1, 1), Value::Number(40.0));
}

#[test]
fn m5p1_1341_the_last_cell_of_a_sheet_can_hold_an_unlabelled_result() {
    let last = (crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1);
    let mut source = Sheet::new("Other");
    source.set(0, 0, number(40.0));
    source.set(1, 1, number(2.0));
    let plan = |rect, rows, cols| {
        let sources = [SheetSource { label: "Other".into(), sheet: &source, rect }];
        plan_consolidate_at(last, &sources, ConsFn::Sum, rows, cols)
    };
    let one = plan((0, 0, 0, 0), false, false).unwrap();
    assert_eq!(one.writes.len(), 1);
    assert_eq!((one.writes[0].0, &one.writes[0].1.value), (last, &Value::Number(40.0)));
    // 多一行、多一列或要写标签时仍然拒绝。
    for (rect, rows, cols) in [
        ((0, 0, 1, 0), false, false),
        ((0, 0, 0, 1), false, false),
        ((0, 0, 1, 0), true, false),
        ((0, 0, 0, 1), false, true),
    ] {
        let Err(why) = plan(rect, rows, cols) else { panic!("{rect:?} 应当超出边界") };
        assert!(why.contains("超出工作表边界"), "{why}");
    }
}
