//! “筛选 → 定位可见单元格 → 右键删除 → 下方单元格上移”的真实操作回归。
use crate::ctx_menu_ops::CtxAct;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::wps_menus::SpecialTarget;
use crate::SheetApp;
use eframe::egui;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::{Cell, Sheet, Value, Workbook};

pub(crate) fn number(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn text(v: &str) -> Cell {
    Cell { value: Value::Text(v.into()), formula: None }
}

fn formula(f: String) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn ledger(app: &mut SheetApp, rows: u32) {
    ledger_book(&mut app.wb, rows);
    app.recalc_all_and_deps_adaptive();
}

/// A:D 为“部门、金额、税额、备注”，第二张表上有以整块数据为源的透视表。
pub(crate) fn ledger_book(wb: &mut Workbook, rows: u32) {
    let sh = wb.sheet_mut(0);
    for (c, h) in ["部门", "金额", "税额", "备注"].iter().enumerate() {
        sh.set(0, c as u32, text(h));
    }
    for r in 1..=rows {
        sh.set(r, 0, text(if r % 3 == 0 { "销售" } else { "财务" }));
        sh.set(r, 1, number(f64::from(r)));
        sh.set(r, 2, formula(format!("=B{}*2", r + 1)));
        sh.set(r, 3, text(&format!("第{r}笔")));
    }
    let (name, identity) = (sh.name.clone(), sh.identity);
    wb.sheets.push(Sheet::new("汇总"));
    let mut model = PivotTableModel::new(
        "PT1".into(),
        name.clone(),
        Some(identity),
        1,
        (2, 0),
        PivotSpec2 {
            source: (0, 0, rows, 3),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    model.rect = (2, 0, 5, 1);
    wb.pivots.push(model);
    wb.sheets[1].set(0, 5, formula(format!("=SUM({name}!B2:B{})", rows + 1)));
}

pub(crate) fn filter_sales_and_pick_visible(app: &mut SheetApp, ctx: &egui::Context, rows: u32) {
    select(app, (3, 0, 3, 0));
    app.ctx_menu_run(CtxAct::FilterByCellValue, 0, ctx);
    assert_eq!(app.wb.sheet(0).filter.as_ref().unwrap().range, (0, 0, rows, 3));
    select(app, (1, 0, rows, 3));
    app.select_special(SpecialTarget::VisibleCells);
}

pub(crate) fn select(app: &mut SheetApp, (r1, c1, r2, c2): (u32, u32, u32, u32)) {
    app.sel = (r1, c1);
    app.sel_end = (r2, c2);
    app.interaction.nav_rect = None;
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();
}

#[test]
fn filtered_visible_cells_delete_up_over_pivot_source_with_single_undo() {
    let _env = crate::test_env::TestEnv::new("visible-delete-up-pivot");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ledger(&mut app, 30);
    filter_sales_and_pick_visible(&mut app, &ctx, 30);
    assert_eq!(app.sel_rects().len(), 10, "每 3 行一条命中，应有 10 段可见区域");
    let depth = app.undo.depth();

    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);

    assert!(app.status.contains("已删除 40 个单元格"), "{}", app.status);
    assert!(app.status.contains("透视表数据源范围已同步"), "{}", app.status);
    let sh = app.wb.sheet(0);
    let kept: Vec<u32> = (1..=30).filter(|r| r % 3 != 0).collect();
    for (i, &old) in kept.iter().enumerate() {
        let row = i as u32 + 1;
        assert_eq!(sh.value(row, 1), Value::Number(f64::from(old)));
        assert_eq!(sh.formula_of(row, 2), Some(format!("=B{}*2", row + 1).as_str()));
        assert_eq!(sh.value(row, 2), Value::Number(f64::from(old * 2)));
        assert_eq!(sh.value(row, 3), Value::Text(format!("第{old}笔").into()));
        assert!(sh.hidden_rows.contains(&row), "未命中条件的行应继续隐藏");
    }
    assert_eq!(sh.value(21, 0), Value::Empty);
    assert!(!sh.hidden_rows.contains(&21));
    assert_eq!(sh.filter.as_ref().unwrap().range, (0, 0, 20, 3));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 20, 3));
    let total: u32 = kept.iter().sum();
    assert_eq!(app.wb.sheets[1].value(0, 5), Value::Number(f64::from(total)));
    assert_eq!(app.sel_rects(), vec![(21, 0, 21, 3)], "多段选区应收回到首个可见行");
    assert_eq!(app.undo.depth(), (depth.0 + 1, 0));

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(30, 1), Value::Number(30.0));
    assert_eq!(app.wb.sheet(0).filter.as_ref().unwrap().range, (0, 0, 30, 3));
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 20);
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 30, 3));
    assert_eq!(app.wb.sheets[1].value(0, 5), Value::Number(465.0));
    app.do_undo(true);
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 20, 3));
    assert_eq!(app.wb.sheets[1].value(0, 5), Value::Number(f64::from(total)));

    // 清掉筛选后，保留下来的数据全部可见。
    app.ctx_menu_run(CtxAct::ClearFilter, 0, &ctx);
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert_eq!(app.wb.sheet(0).value(20, 1), Value::Number(29.0));
}

#[test]
fn delete_up_without_goto_visible_still_keeps_filtered_rows() {
    let _env = crate::test_env::TestEnv::new("visible-delete-up-plain-selection");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ledger(&mut app, 30);
    filter_sales_and_pick_visible(&mut app, &ctx, 30);
    select(&mut app, (1, 0, 30, 3));
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Number(4.0));
    assert_eq!(app.wb.sheet(0).value(21, 1), Value::Empty);

    // 选中的全是被筛掉的行时不删除任何内容。
    let depth = app.undo.depth();
    select(&mut app, (1, 0, 5, 3));
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert!(app.status.contains("没有可删除的可见单元格"), "{}", app.status);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(1.0));
}

#[test]
fn goto_blanks_delete_up_removes_every_block_in_one_step() {
    let _env = crate::test_env::TestEnv::new("blank-delete-up");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for (r, c) in [(0, 0), (2, 0), (5, 0), (6, 0), (0, 1), (1, 1), (6, 1)] {
        app.wb.sheet_mut(0).set(r, c, number(f64::from(r * 10 + c)));
    }
    select(&mut app, (0, 0, 6, 1));
    app.select_special(SpecialTarget::Blanks);
    assert!(app.sel_rects().len() > 1);
    let depth = app.undo.depth();
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    let column = |app: &SheetApp, c| {
        (0..7).map(|r| app.wb.sheet(0).value(r, c).display()).collect::<Vec<_>>().join(",")
    };
    assert_eq!(column(&app, 0), "0,20,50,60,,,");
    assert_eq!(column(&app, 1), "1,11,61,,,,");
    assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
    app.do_undo(false);
    assert_eq!(column(&app, 0), "0,,20,,,50,60");
    assert_eq!(column(&app, 1), "1,11,,,,,61");
}

#[test]
fn protected_sheet_rejects_visible_delete_up_without_changes() {
    let _env = crate::test_env::TestEnv::new("visible-delete-up-protected");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ledger(&mut app, 30);
    filter_sales_and_pick_visible(&mut app, &ctx, 30);
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let depth = app.undo.depth();
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert!(app.status.contains("受保护"), "{}", app.status);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Number(3.0));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 30, 3));
}

#[test]
fn room_multi_block_delete_up_commits_once_and_still_shifts_one_block() {
    let env = crate::test_env::TestEnv::new("visible-delete-up-room");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        for r in 2..8 {
            wb.sheet_mut(0).set(r, 0, number(f64::from(r * 10)));
        }
    });
    let column = |app: &SheetApp| {
        (0..8).map(|r| app.wb.sheet(0).value(r, 0).display()).collect::<Vec<_>>().join(",")
    };
    assert_eq!(column(&guest), "2,1,20,30,40,50,60,70");
    let depth = guest.undo.depth();
    select(&mut guest, (1, 0, 1, 0));
    guest.doc.view.extra_sel.push((3, 0, 3, 0));
    guest.doc.view.bump_extra_sel_rev();
    guest.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert!(guest.status.contains("等待主持人确认"), "{}", guest.status);
    assert_eq!(column(&guest), "2,1,20,30,40,50,60,70", "确认前不改动本地内容");
    let after = "2,20,40,50,60,70,,";
    until(&mut host, &mut guest, |h, g| column(h) == after && column(g) == after);
    assert!(guest.status.contains("已删除 2 个单元格"), "{}", guest.status);
    assert_eq!(guest.sel_rects(), vec![(1, 0, 1, 0)]);
    assert_eq!(guest.undo.depth(), (depth.0 + 1, 0), "多段删除只占一步撤销");

    // 相邻的两段就是一个矩形，照常走单次协作位移。
    select(&mut guest, (1, 0, 1, 0));
    guest.doc.view.extra_sel.push((2, 0, 2, 0));
    guest.doc.view.bump_extra_sel_rev();
    guest.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert!(guest.status.contains("单元格位移"), "{}", guest.status);
    let after = "2,50,60,70,,,,";
    until(&mut host, &mut guest, |h, g| column(h) == after && column(g) == after);
}

/// 完整界面入口的耗时：`--ignored --nocapture` 单独实测。
#[test]
#[ignore]
fn measure_visible_delete_up_on_100k_rows() {
    let _env = crate::test_env::TestEnv::new("visible-delete-up-measure");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let rows = 100_000;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..=rows {
            for c in 4..20 {
                sh.set(r, c, number(f64::from(r * c % 997)));
            }
        }
    }
    ledger(&mut app, rows);
    app.wb.pivots[0].spec.source = (0, 0, rows, 19);
    select(&mut app, (3, 0, 3, 0));
    app.ctx_menu_run(CtxAct::FilterByCellValue, 0, &ctx);
    select(&mut app, (1, 0, rows, 19));
    app.select_special(SpecialTarget::VisibleCells);
    println!("real blocks {}", app.sel_rects().len());
    let start = std::time::Instant::now();
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    println!("real delete {:?} {}", start.elapsed(), app.status);
    assert_eq!(app.wb.pivots[0].spec.source.2, rows - rows / 3);
    let start = std::time::Instant::now();
    app.do_undo(false);
    println!("real undo   {:?}", start.elapsed());
    assert_eq!(app.wb.pivots[0].spec.source.2, rows);
}

#[cfg(test)]
mod m3x_e_pivot_source {

    use super::*;

    use crate::test_env::{FixtureSheets as _, TestEnv};
    #[test]
    fn m3x405_full_deletion_cannot_silently_rebind_the_fixed_pivot_to_other_records() {
        let _env = TestEnv::new("m3x405");
        let ctx = egui::Context::default();
        for k in ["some", "all", "many"] {
            let mut a = SheetApp::new_with_context(&ctx, None);
            ledger(&mut a, 2);
            a.wb.pivots[0].options.auto_expand_source = false;
            let sh = a.wb.fixture_sheet_mut(0);
            for (c, h) in ["部门", "金额", "税额", "备注"].iter().enumerate() {
                sh.set(3, c as u32, text(h));
            }
            sh.set(4, 0, text("Other"));
            sh.set(4, 1, number(411.));
            sh.set(5, 0, text("Other"));
            sh.set(5, 1, number(544.));
            let refresh = |a: &mut SheetApp| {
                a.refresh_pivots_modern(true);
                a.finish_pivot_refreshes_before_park();
            };
            refresh(&mut a);
            assert_eq!(a.wb.pivots[0].spec.source, (0, 0, 2, 3));
            assert_eq!(a.wb.sheet(1).value(4, 1), Value::Number(3.));
            select(&mut a, (if k == "some" { 2 } else { 0 }, 0, 2, 3));
            if k == "many" {
                a.doc.view.extra_sel.push((7, 0, 7, 3));
                a.doc.view.bump_extra_sel_rev();
            }
            let prior = a.undo.depth();
            a.status.clear();
            a.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
            if k != "some" {
                // Recommended contract until the model can represent a missing pivot source.
                assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(1.));
                assert_eq!(a.undo.depth(), prior);
                assert!(!a.status.is_empty());
            }
            refresh(&mut a);
            assert_eq!(a.wb.pivots[0].spec.source, (0, 0, if k == "some" { 1 } else { 2 }, 3));
            assert_eq!(a.wb.sheet(1).value(4, 1), Value::Number(if k == "some" { 1. } else { 3. }));
        }
    }
}
