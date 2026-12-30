//! 考勤模板的空行不算员工。
#![cfg(test)]
use super::*;

const IDX: usize = 6;

fn shown(book: &Workbook, r: u32, c: u32) -> String {
    book.display_cell(0, r, c)
}

/// 清掉第 4–6 行（工号、姓名、部门、应出勤、请假、加班），计算列 E、H、I 留着。
fn clear_inputs(book: &mut Workbook, rows: std::ops::RangeInclusive<u32>) {
    for r in rows {
        for c in [0, 1, 2, 3, 5, 6] {
            book.sheets[0].remove(r, c);
        }
    }
    sheetcore::formula::recalc_all_force(book);
}

#[test]
fn m5p1_769_rows_without_an_employee_do_not_count_as_full_attendance() {
    let env = crate::test_env::TestEnv::new("m5p1-769-attendance");
    let mut book = build(IDX);
    assert_eq!(shown(&book, 6, 8), "全勤 2 人");
    clear_inputs(&mut book, 3..=5);

    let path = env.path("attendance.xlsx");
    sheetcore::xlsx::save_atomic(&path, &book).unwrap();
    let mut back = sheetcore::xlsx::load(&path).unwrap();
    sheetcore::formula::recalc_all_force(&mut back);
    for book in [&book, &back] {
        assert_eq!(shown(book, 6, 7), "100.0%", "平均出勤率只算有人的行");
        assert_eq!(shown(book, 6, 8), "全勤 1 人");
        assert_eq!(shown(book, 2, 7), "100.0%");
        assert_eq!(shown(book, 2, 8), "全勤");
        for r in 3..=5 {
            assert_eq!(shown(book, r, 7), "", "第 {} 行没有员工", r + 1);
            assert_eq!(shown(book, r, 8), "");
        }
    }
}

#[test]
fn m5p1_769_zero_shifts_and_an_empty_sheet_never_add_full_attendance() {
    let mut book = build(IDX);
    let style = book.sheets[0].style_of(3, 3);
    // 李强本月没有排班，也没有请假。
    set_num(&mut book, 3, 3, 0.0, style);
    set_num(&mut book, 3, 5, 0.0, style);
    sheetcore::formula::recalc_all_force(&mut book);
    assert_eq!(shown(&book, 3, 8), "", "没有排班谈不上全勤");
    assert_eq!(shown(&book, 6, 8), "全勤 2 人");
    // 张敏、王芳 100%，陈浩 20/22。
    assert_eq!(shown(&book, 6, 7), "97.0%");

    clear_inputs(&mut book, 2..=5);
    assert_eq!(shown(&book, 6, 8), "全勤 0 人");
    assert_eq!(shown(&book, 6, 7), "");

    // 重新填上一名员工后照常统计。
    set_txt(&mut book, 4, 0, "E009", style);
    set_num(&mut book, 4, 3, 20.0, style);
    set_num(&mut book, 4, 5, 5.0, style);
    sheetcore::formula::recalc_all_force(&mut book);
    assert_eq!(shown(&book, 4, 7), "75.0%");
    assert_eq!(shown(&book, 4, 8), "有请假");
    assert_eq!(shown(&book, 6, 7), "75.0%");
}
