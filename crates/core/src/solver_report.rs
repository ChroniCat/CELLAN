//! Pure spreadsheet sheet builder for Solver Answer Reports (`"答案报告 N"`).

use crate::model::{Cell, Sheet, Value, cell_name};
use crate::style::{CellStyle, StyleTable};

#[derive(Clone, Debug)]
pub struct SolverVarRow {
    pub row: u32,
    pub col: u32,
    pub orig: f64,
    pub final_val: f64,
    pub kind_label: &'static str,
}

#[derive(Clone, Debug)]
pub struct SolverConstraintRow {
    pub lhs_label: String,
    pub final_lhs: f64,
    pub formula_text: String,
    pub binding: bool,
    pub slack: f64,
}

#[derive(Clone, Debug)]
pub struct SolverAnswerReport {
    pub source_sheet: String,
    pub method_title: String,
    pub optimal: bool,
    pub target_row: u32,
    pub target_col: u32,
    pub mode_label: String,
    pub target_orig: f64,
    pub target_final: f64,
    pub nonnegative: bool,
    pub vars: Vec<SolverVarRow>,
    pub constraints: Vec<SolverConstraintRow>,
}

/// Build a formatted Solver Answer Report worksheet ready for `SheetTabIntent::Append`.
pub fn build_answer_report_sheet(
    styles: &mut StyleTable,
    sheet_name: String,
    report: &SolverAnswerReport,
) -> Sheet {
    let mut title_st = CellStyle::default();
    title_st.bold = true;
    title_st.size = 13.0;
    let title_sid = styles.intern(title_st);

    let mut sec_st = CellStyle::default();
    sec_st.bold = true;
    sec_st.fill = Some([0xEB, 0xF1, 0xFA]);
    let sec_sid = styles.intern(sec_st);

    let mut hdr_st = CellStyle::default();
    hdr_st.bold = true;
    hdr_st.fill = Some([0xF3, 0xF4, 0xF6]);
    let hdr_sid = styles.intern(hdr_st);

    let mut sh = Sheet::new_blank(sheet_name);
    let txt = |s: String| Cell {
        value: Value::Text(s.into()),
        formula: None,
    };
    let num = |v: f64| Cell {
        value: Value::Number(v),
        formula: None,
    };

    sh.set(0, 0, txt("规划求解答案报告".into()));
    sh.set_style(0, 0, title_sid);
    sh.set(0, 1, txt(format!("源工作表：{}", report.source_sheet)));
    sh.set(0, 2, txt(format!("求解方法：{}", report.method_title)));
    sh.set(
        0,
        3,
        txt(if report.optimal {
            "求解状态：最优解"
        } else {
            "求解状态：可行解"
        }
        .into()),
    );

    // 1. Objective cell section
    sh.set(2, 0, txt("目标单元格".into()));
    for c in 0..4u32 {
        sh.set_style(2, c, sec_sid);
    }
    for (c, h) in ["单元格", "目标类型", "原始值", "最终值"].iter().enumerate() {
        sh.set(3, c as u32, txt((*h).into()));
        sh.set_style(3, c as u32, hdr_sid);
    }
    sh.set(4, 0, txt(cell_name(report.target_row, report.target_col)));
    sh.set(4, 1, txt(report.mode_label.clone()));
    sh.set(4, 2, num(report.target_orig));
    sh.set(4, 3, num(report.target_final));

    // 2. Variable cells section
    let mut row = 6u32;
    sh.set(row, 0, txt("可变单元格".into()));
    for c in 0..4u32 {
        sh.set_style(row, c, sec_sid);
    }
    row += 1;
    for (c, h) in ["单元格", "原始值", "最终值", "变量类型"].iter().enumerate() {
        sh.set(row, c as u32, txt((*h).into()));
        sh.set_style(row, c as u32, hdr_sid);
    }
    row += 1;
    for v in &report.vars {
        sh.set(row, 0, txt(cell_name(v.row, v.col)));
        sh.set(row, 1, num(v.orig));
        sh.set(row, 2, num(v.final_val));
        sh.set(row, 3, txt(v.kind_label.into()));
        row += 1;
    }

    // 3. Constraints section
    row += 1;
    sh.set(row, 0, txt("约束条件".into()));
    for c in 0..5u32 {
        sh.set_style(row, c, sec_sid);
    }
    row += 1;
    for (c, h) in ["单元格", "单元格值", "公式", "状态", "松弛量"]
        .iter()
        .enumerate()
    {
        sh.set(row, c as u32, txt((*h).into()));
        sh.set_style(row, c as u32, hdr_sid);
    }
    row += 1;
    if report.constraints.is_empty() {
        sh.set(
            row,
            0,
            txt(if report.nonnegative {
                "无额外公式约束（仅可变单元格非负）"
            } else {
                "无额外公式约束"
            }
            .into()),
        );
    } else {
        for con in &report.constraints {
            sh.set(row, 0, txt(con.lhs_label.clone()));
            sh.set(row, 1, num(con.final_lhs));
            sh.set(row, 2, txt(con.formula_text.clone()));
            sh.set(
                row,
                3,
                txt(if con.binding { "紧约束" } else { "非紧约束" }.into()),
            );
            sh.set(row, 4, num(con.slack));
            row += 1;
        }
    }

    for (c, w) in [(0u32, 120.0_f32), (1, 130.0), (2, 170.0), (3, 130.0), (4, 100.0)] {
        sh.cols.set(c, w);
    }
    sh.layout_dirty = true;
    sh
}
