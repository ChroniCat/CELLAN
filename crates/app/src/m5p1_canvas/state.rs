#![cfg(test)]
//! 单元格的原始输入、公式、分段格式和图片身份。

use super::native::{BLUE, GREEN, RED, picture_color, png, save_with_pictures};
use super::*;
use crate::DataDlg;
use sheetcore::formula::recalc_all_force;

/// B1、B2 是 100、200，A1、A2 分别引用它们，并切到手动计算。
fn manual_book(a2: &str) -> Ui {
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for (r, v) in [(0, 100.0), (1, 200.0), (2, 300.0)] {
            sh.set(r, 1, num(v));
        }
        sh.set(0, 0, formula("=B1"));
        sh.set(1, 0, formula(a2));
    });
    t.a.doc.calc.manual_calc = true;
    t.a.wb.calc_manual = true;
    t
}

#[test]
fn m5p1_503_manual_fill_of_the_same_formula_keeps_the_target_result() {
    let env = TestEnv::new("m5p1-503");
    // 整列首行向下、只选目标格从上一格取、填充柄。
    for (way, from, to) in [("range", (0, 0), (1, 0)), ("single", (1, 0), (1, 0)), ("handle", (0, 0), (0, 0))] {
        let mut t = manual_book("=B2");
        t.select(from, to);
        if way == "handle" {
            crate::fill_ops::fill_to(&mut *t.a, 1, true);
            t.idle(2);
        } else {
            t.key(Key::D, CTRL, None);
        }
        assert_eq!(cell(&t.a.wb, 0, 1, 0), (Some("=B2".into()), "200".into()), "{way}");
        assert_eq!(t.a.undo.depth(), (0, 0), "{way}: nothing changed");
        assert!(!t.a.wb.dirty, "{way}");
        let (_, back) = reopen(&env, way, &t.a.wb);
        assert_eq!(cell(&back, 0, 1, 0), (Some("=B2".into()), "200".into()), "{way}");
    }
    // 向右填充是同一件事。
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        sh.set(1, 0, num(100.0));
        sh.set(1, 1, num(200.0));
        sh.set(0, 0, formula("=A2"));
        sh.set(0, 1, formula("=B2"));
    });
    t.a.doc.calc.manual_calc = true;
    t.a.wb.calc_manual = true;
    for from in [(0, 0), (0, 1)] {
        t.select(from, (0, 1));
        t.key(Key::R, CTRL, None);
        assert_eq!(cell(&t.a.wb, 0, 0, 1), (Some("=B2".into()), "200".into()));
        assert_eq!(t.a.undo.depth(), (0, 0));
    }
}

#[test]
fn m5p1_503_manual_fill_over_many_rows_keeps_matching_results() {
    let _env = TestEnv::new("m5p1-503-long");
    let rows = 17_001u32;
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 1, num(f64::from(r) + 1.0));
            sh.set(r, 0, formula(&format!("=B{}", r + 1)));
        }
    });
    t.a.doc.calc.manual_calc = true;
    t.a.wb.calc_manual = true;
    t.select((0, 0), (rows - 1, 0));
    t.key(Key::D, CTRL, None);
    for r in [1, 2, rows - 1] {
        assert_eq!(cell(&t.a.wb, 0, r, 0).1, (r + 1).to_string());
    }
    assert_eq!(t.a.undo.depth(), (0, 0));
}

#[test]
fn m5p1_503_a_changed_formula_never_shows_the_result_of_its_source() {
    let env = TestEnv::new("m5p1-503-changed");
    let mut t = manual_book("=B2+1");
    t.a.wb.sheet_mut(0).set(2, 0, num(7.0));
    t.select((0, 0), (2, 0));
    t.key(Key::D, CTRL, None);
    for (r, f, v) in [(1, "=B2", "200"), (2, "=B3", "300")] {
        let (has, shown) = cell(&t.a.wb, 0, r, 0);
        assert_eq!(has.as_deref(), Some(f));
        assert_ne!(shown, "100", "row {r} shows the amount of row 1");
        assert!(shown == v || shown == f, "{shown}");
    }
    assert_eq!(t.a.undo.depth(), (1, 0));
    assert!(t.a.wb.calc_pending, "the new formulas still have to be calculated");
    let (_, mut back) = reopen(&env, "changed", &t.a.wb);
    recalc_all_force(&mut back);
    assert_eq!([1, 2].map(|r| cell(&back, 0, r, 0).1), ["200", "300"]);
    assert!(t.a.apply_undo(false));
    assert_eq!(cell(&t.a.wb, 0, 1, 0), (Some("=B2+1".into()), "201".into()));
    assert_eq!(cell(&t.a.wb, 0, 2, 0), (None, "7".into()));
    assert!(t.a.apply_undo(true));
    t.key(Key::F9, Modifiers::NONE, None);
    t.wait("the calculation", |a| !a.tasks.recalc_pending() && a.doc.calc.bg_recalc_rx.is_none());
    assert_eq!([1, 2].map(|r| cell(&t.a.wb, 0, r, 0).1), ["200", "300"]);
}

#[test]
fn m5p1_985_cells_that_only_look_alike_are_not_merged_away() {
    let env = TestEnv::new("m5p1-985");
    for kind in ["rounded", "formula", "typed", "rich"] {
        let mut t = Ui::with(|wb| {
            let two = wb.styles.intern(sheetcore::style::CellStyle { format: "0.00".into(), ..Default::default() });
            let sh = wb.sheet_mut(0);
            let (x, y) = match kind {
                "rounded" => (num(1.231), num(1.234)),
                "formula" => (formula("=3+1"), formula("=2*2")),
                "typed" => (num(5.0), text("5")),
                _ => (text("合计"), text("合计")),
            };
            sh.set(0, 0, x);
            sh.set(1, 0, y);
            sh.set(0, 1, formula("=SUM(A1:A2)"));
            if kind == "rounded" {
                sh.set_style(0, 0, two);
                sh.set_style(1, 0, two);
            }
            if kind == "rich" {
                let run = sheetcore::richtext::RichRun { bold: true, ..sheetcore::richtext::RichRun::plain("计") };
                sh.rich.insert((1, 0), vec![sheetcore::richtext::RichRun::plain("合"), run]);
            }
        });
        let before = [(0, 0), (1, 0), (0, 1)].map(|(r, c)| cell(&t.a.wb, 0, r, c));
        t.select((0, 0), (1, 0));
        let ctx = t.ctx.clone();
        t.a.ribbon_action("MergeSameCells", &ctx);
        t.idle(2);
        let (_, mut back) = reopen(&env, kind, &t.a.wb);
        recalc_all_force(&mut back);
        for wb in [&t.a.wb, &back] {
            assert_eq!([(0, 0), (1, 0), (0, 1)].map(|(r, c)| cell(wb, 0, r, c)), before, "{kind}");
            assert_eq!(wb.sheet(0).merges.len(), 0, "{kind}");
        }
        assert_eq!(back.sheet(0).rich.contains_key(&(1, 0)), kind == "rich");
        assert_eq!(t.a.undo.depth(), (0, 0), "{kind}");
        assert!(t.a.status.contains("内容不同"), "{kind}: {}", t.a.status);
    }

    // The cell values of two different native pictures are both #VALUE!.
    let path = env.path("native-pair.xlsx");
    let pictures = [((0, 0), RED), ((1, 0), GREEN)];
    save_with_pictures(&path, &mut Workbook::new_blank(), &pictures);
    let mut t = Ui::open(&path);
    assert_eq!(t.a.wb.sheet(0).rich_vm.len(), 2);
    t.select((0, 0), (1, 0));
    let ctx = t.ctx.clone();
    t.a.ribbon_action("MergeSameCells", &ctx);
    t.idle(2);
    assert_eq!(t.a.wb.sheet(0).merges.len(), 0, "red and green pictures");
    assert_eq!(t.a.undo.depth(), (0, 0));
    assert!(!t.a.wb.dirty);
    let (saved, back) = reopen(&env, "native-pair-kept", &t.a.wb);
    assert_eq!(back.sheet(0).merges.len(), 0);
    assert_eq!(back.sheet(0).rich_vm.len(), 2);
    assert_eq!(pictures.map(|(at, _)| picture_color(&saved, at)), [Some(RED), Some(GREEN)]);
}

#[test]
fn m5p1_985_equal_input_still_merges_and_undoes() {
    let _env = TestEnv::new("m5p1-985-same");
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for r in 0..3 {
            sh.set(r, 0, text("测试"));
        }
        sh.set(3, 0, num(1.231));
        sh.set(4, 0, num(1.231));
        sh.set(5, 0, num(8.0));
    });
    t.select((0, 0), (5, 0));
    let ctx = t.ctx.clone();
    t.a.ribbon_action("MergeSameCells", &ctx);
    t.idle(2);
    let merges: Vec<_> = t.a.wb.sheet(0).merges.iter().copied().collect();
    assert_eq!(merges, [(0, 0, 2, 0), (3, 0, 4, 0)]);
    assert!(t.a.apply_undo(false));
    assert_eq!(t.a.wb.sheet(0).merges.len(), 0);
    assert_eq!([1, 2, 4].map(|r| cell(&t.a.wb, 0, r, 0).1), ["测试", "测试", "1.231"]);
}

fn split_to(destination: &str) -> DataDlg {
    DataDlg { tab: 1, header: false, delim: ",".into(), destination: destination.into(), ..Default::default() }
}

#[test]
fn m5p1_1146_a_formula_that_shows_nothing_still_asks_before_it_is_replaced() {
    let env = TestEnv::new("m5p1-1146");
    for source in [r#"=IF(B1=1,1,"")"#, "=2+3"] {
        let mut t = Ui::with(|wb| {
            wb.sheet_mut(0).set(0, 0, text("甲,乙"));
            wb.sheet_mut(0).set(0, 2, formula(source));
        });
        let before = cell(&t.a.wb, 0, 0, 2);
        t.select((0, 0), (0, 0));
        t.a.open_data_dlg(1);
        let dlg = split_to("C1");
        t.a.run_split(&dlg);
        assert_eq!(t.a.dialogs.data.split_confirm.requested().map(|r| r.count), Some(1), "{source}");
        // 不确认就什么都不发生。
        let (_, back) = reopen(&env, "cancelled", &t.a.wb);
        for wb in [&t.a.wb, &back] {
            assert_eq!(cell(wb, 0, 0, 2), before);
            assert_eq!(cell(wb, 0, 0, 3).1, "");
        }
        assert_eq!(t.a.undo.depth(), (0, 0));
        // 再次执行才覆盖，并能撤销。
        t.a.run_split(&dlg);
        assert_eq!([2, 3].map(|c| cell(&t.a.wb, 0, 0, c)), [(None, "甲".into()), (None, "乙".into())]);
        assert_eq!(t.a.undo.depth(), (1, 0));
        assert!(t.a.apply_undo(false));
        assert_eq!(cell(&t.a.wb, 0, 0, 2), before);
    }
}

#[test]
fn m5p1_1146_blank_targets_and_the_source_column_need_no_confirmation() {
    let _env = TestEnv::new("m5p1-1146-blank");
    for destination in ["C1", ""] {
        let mut t = Ui::with(|wb| {
            let bold = wb.styles.intern(sheetcore::style::CellStyle { bold: true, ..Default::default() });
            wb.sheet_mut(0).set(0, 0, text("甲,乙"));
            wb.sheet_mut(0).set_style(0, 2, bold);
        });
        t.select((0, 0), (0, 0));
        t.a.run_split(&split_to(destination));
        assert!(t.a.dialogs.data.split_confirm.requested().is_none(), "{destination:?}");
        let c = if destination.is_empty() { 0 } else { 2 };
        assert_eq!([c, c + 1].map(|c| cell(&t.a.wb, 0, 0, c).1), ["甲", "乙"]);
    }
}

fn settle_reorder(t: &mut Ui) {
    t.wait("the rows to move", |a| {
        a.poll_reorder();
        a.tasks.reorder.is_none()
    });
}

/// 打开“删除重复”，读出预览的行数，再按给定的列执行。
fn dedup(t: &mut Ui, last: (u32, u32), cols: &[u32]) -> usize {
    t.select((0, 0), last);
    t.a.open_dedup_dialog();
    let dlg = t.a.dialogs.data.dedup_dlg.as_mut().unwrap();
    dlg.header = true;
    for (c, on) in dlg.cols.iter_mut().enumerate() {
        *on = cols.contains(&(c as u32));
    }
    t.idle(4);
    let shown = t.paint.iter().find_map(|(s, _)| {
        if s == "没有重复行" {
            return Some(0);
        }
        s.strip_prefix("预览：将删除 ")?.strip_suffix(" 行重复")?.parse().ok()
    });
    t.a.dialogs.data.dedup_dlg = None;
    t.a.apply_dedup((0, 0, last.0, last.1), true, cols);
    settle_reorder(t);
    shown.expect("the preview shows a number")
}

fn numbers(wb: &Workbook) -> Vec<String> {
    (1..8).map(|r| cell(wb, 0, r, 1).1).filter(|v| !v.is_empty()).collect()
}

#[test]
fn m5p1_1349_pictures_with_the_same_name_but_other_content_are_not_duplicates() {
    let env = TestEnv::new("m5p1-1349");
    let file = |dir: &str, rgb| {
        let dir = env.path(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("photo.png");
        std::fs::write(&path, png(rgb)).unwrap();
        path
    };
    let files = [file("a", RED), file("b", GREEN), file("c", BLUE)];
    let build = |order: &[usize]| {
        let mut t = Ui::with(|wb| {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, text("照片"));
            sh.set(0, 1, text("编号"));
            for i in 0..order.len() {
                sh.set(i as u32 + 1, 1, num(i as f64 + 1.0));
            }
        });
        for (i, &f) in order.iter().enumerate() {
            assert_eq!(t.a.insert_cell_image_files_at(&files[f..=f], (i as u32 + 1, 0)), 1, "{}", t.a.status);
        }
        t.idle(2);
        t
    };
    let mut t = build(&[0, 1, 2]);
    assert_eq!(dedup(&mut t, (3, 1), &[0]), 0);
    assert_eq!(numbers(&t.a.wb), ["1", "2", "3"]);
    let (_, back) = reopen(&env, "three", &t.a.wb);
    assert_eq!(numbers(&back), ["1", "2", "3"]);
    // 同一张图重复使用仍是重复。
    let mut t = build(&[0, 1, 0]);
    let history = t.a.undo.depth().0;
    assert_eq!(dedup(&mut t, (3, 1), &[0]), 1);
    assert_eq!(numbers(&t.a.wb), ["1", "2"]);
    let (_, back) = reopen(&env, "reused", &t.a.wb);
    assert_eq!(numbers(&back), ["1", "2"]);
    assert_eq!(t.a.undo.depth().0, history + 1);
    assert!(t.a.apply_undo(false));
    assert_eq!(numbers(&t.a.wb), ["1", "2", "3"]);
}

#[test]
fn m5p1_1349_native_pictures_are_told_apart_by_their_image() {
    let env = TestEnv::new("m5p1-1349-native");
    let path = env.path("native.xlsx");
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("照片"));
    sh.set(0, 1, text("编号"));
    for r in 1..=4 {
        sh.set(r, 1, num(f64::from(r)));
    }
    // 第 4 条另存了一份，内容与第 1 条完全相同。
    let pictures = [((1, 0), RED), ((2, 0), GREEN), ((3, 0), BLUE), ((4, 0), RED)];
    save_with_pictures(&path, &mut wb, &pictures);
    let mut t = Ui::open(&path);
    assert_eq!(dedup(&mut t, (4, 1), &[0]), 1);
    assert_eq!(numbers(&t.a.wb), ["1", "2", "3"]);
    let (out, back) = reopen(&env, "out", &t.a.wb);
    assert_eq!(numbers(&back), ["1", "2", "3"]);
    assert_eq!([1, 2, 3].map(|r| picture_color(&out, (r, 0))), [Some(RED), Some(GREEN), Some(BLUE)]);
    assert!(t.a.apply_undo(false));
    let (out, back) = reopen(&env, "undone", &t.a.wb);
    assert_eq!(numbers(&back), ["1", "2", "3", "4"]);
    assert_eq!(pictures.map(|(at, _)| picture_color(&out, at)), pictures.map(|(_, rgb)| Some(rgb)));
    // 只有错误值、没有图片的行照旧按显示判断。
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for r in 1..=3 {
            sh.set(r, 0, formula("=1/0"));
            sh.set(r, 1, num(f64::from(r)));
        }
    });
    assert_eq!(dedup(&mut t, (3, 1), &[0]), 2);
    assert_eq!(numbers(&t.a.wb), ["1"]);
}
