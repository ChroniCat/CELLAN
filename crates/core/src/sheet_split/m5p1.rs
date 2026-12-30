//! 合计下方的完整明细不是落款。
#![cfg(test)]
use super::*;

fn put(sh: &mut Sheet, row: u32, values: &[&str]) {
    for (c, v) in values.iter().enumerate().filter(|(_, v)| !v.is_empty()) {
        let value =
            v.parse::<f64>().map_or_else(|_| Value::Text((*v).into()), Value::Number);
        sh.set(row, c as u32, Cell { value, formula: None });
    }
}
fn book(rows: &[&[&str]]) -> Workbook {
    let mut wb = Workbook::new_blank();
    for (r, row) in rows.iter().enumerate() {
        put(&mut wb.sheets[0], r as u32, row);
    }
    wb
}
fn split(wb: &Workbook) -> (SplitPlan, Vec<Sheet>) {
    let sh = &wb.sheets[0];
    let req = SplitRequest {
        layout: detect_layout(sh, (0, 0)).unwrap(),
        by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
        blanks: BlankKeys::Separate,
        skip_totals: true,
        visible_only: false,
        keep_titles: true,
        keep_formulas: false,
        keep_footer: true,
    };
    let ctl = SplitControl::default();
    let plan = plan_split(sh, &wb.styles, wb.date_system, &req, &ctl).unwrap();
    let all: Vec<usize> = (0..plan.groups.len()).collect();
    let parts = name_parts(&plan, &all, "{组名}", &sh.name, &mut Default::default());
    let sheets = build_sheets(sh, &plan, &parts, &ctl).unwrap();
    (plan, sheets)
}
fn groups(plan: &SplitPlan) -> Vec<(&str, usize)> {
    plan.groups.iter().map(|g| (g.label.as_str(), g.rows())).collect()
}
fn copies(sheets: &[Sheet], want: &str) -> usize {
    sheets.iter().flat_map(|s| s.iter()).filter(|(_, c)| c.value.display() == want).count()
}

#[test]
fn m5p1_1303_a_complete_record_below_the_total_joins_one_group_only() {
    for (header, rows) in [
        // 金额在最后一列，或者姓名在金额之后。
        (["部门", "姓名", "金额"], [["市场", "甲", "1"], ["研发", "乙", "2"], ["会计部", "丙", "99"]]),
        (["部门", "金额", "姓名"], [["市场", "1", "甲"], ["研发", "2", "乙"], ["会计部", "99", "丙"]]),
        (["岗位", "姓名", "金额"], [["销售", "甲", "1"], ["采购", "乙", "2"], ["会计", "丙", "99"]]),
    ] {
        let amount = header.iter().position(|h| *h == "金额").unwrap();
        let mut total = ["合计", "", ""];
        total[amount] = "3";
        let mut wb = book(&[&header, &rows[0], &rows[1], &total, &rows[2]]);
        let (plan, sheets) = split(&wb);
        assert_eq!(groups(&plan), rows.map(|r| (r[0], 1)), "{header:?}");
        assert_eq!((plan.footer_rows, copies(&sheets, "99")), (0, 1), "{header:?}");

        // 另一张表只改这一笔，按部门核对必须报差。
        let mut other = wb.sheets[0].clone();
        other.name = "B".into();
        other.set(4, amount as u32, Cell { value: Value::Number(77.0), formula: None });
        wb.sheets.push(other);
        let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
        let request = crate::reconcile::ReconcileRequest {
            layouts: [layout, layout],
            keys: vec![(0, 0)],
            columns: vec![(amount as u32, amount as u32)],
            tolerance: 0.0,
        };
        let found = crate::reconcile::plan_reconcile(&wb, [0, 1], &request, &|| false).unwrap();
        assert_eq!(found.issues(), 1, "{header:?} 的 99 对 77 没有报差");
    }
}

#[test]
fn m5p1_1303_text_only_records_below_the_total_are_kept_as_records() {
    let wb = book(&[
        &["部门", "姓名", "状态"],
        &["市场", "甲", "在职"],
        &["研发", "乙", "在职"],
        &["合计", "2", ""],
        &["会计部", "丙", "离职"],
    ]);
    let (plan, sheets) = split(&wb);
    assert_eq!(groups(&plan), [("市场", 1), ("研发", 1), ("会计部", 1)]);
    assert_eq!(copies(&sheets, "离职"), 1);
}

#[test]
fn m5p1_1303_real_signatures_stay_in_the_footer() {
    let head: [&[&str]; 4] =
        [&["部门", "姓名", "金额"], &["市场", "甲", "1"], &["研发", "乙", "2"], &["合计", "", "3"]];
    for sign in [
        &["制表人：甲"][..],
        &["制表", "张三"],
        &["会计", "张三", "出纳"],
        &["制表人", "日期", "46022"],
        &["审核：", "", "20260101"],
        &["备注：以上金额不含税"],
        &["会计主管"],
    ] {
        let mut rows = head.to_vec();
        rows.push(sign);
        let wb = book(&rows);
        let (plan, sheets) = split(&wb);
        assert_eq!(groups(&plan), [("市场", 1), ("研发", 1)], "{sign:?}");
        assert_eq!((plan.footer_rows, copies(&sheets, sign[0])), (2, 2), "{sign:?}");
    }

    // 合计后又补了一笔明细，末尾的制表人仍随每份带走，不单独成组。
    let mut rows = head.to_vec();
    rows.push(&["会计部", "丙", "99"]);
    rows.push(&["制表人：甲"]);
    let wb = book(&rows);
    let (plan, sheets) = split(&wb);
    assert_eq!(groups(&plan), [("市场", 1), ("研发", 1), ("会计部", 1)]);
    assert_eq!((copies(&sheets, "99"), copies(&sheets, "制表人：甲")), (1, 3));
}

#[test]
fn m5p1_1303_ambiguous_units_at_the_tail_scan_boundary_are_details() {
    for n in [61, 62, 125] {
        let mut rows: Vec<&[&str]> = vec![&["部门", "姓名", "金额"], &["市场", "甲", "1"]];
        rows.extend(std::iter::repeat_n(&["审核组", "甲", "1"][..], n));
        rows.push(&["合计", "", "63"]);
        rows.push(&["会计部", "丙", "99"]);
        let (plan, sheets) = split(&book(&rows));
        assert_eq!(groups(&plan), [("市场", 1), ("审核组", n), ("会计部", 1)]);
        assert_eq!((plan.footer_rows, copies(&sheets, "99")), (0, 1));
    }
}
