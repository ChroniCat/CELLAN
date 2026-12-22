//! 「查找录入」从功能区按钮到写入工作簿的真实路径。

use super::split_tests::{click, draw, fill, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::lookup_fill::Duplicates;
use sheetcore::model::{Cell, Workbook};

const DATE: &str = "yyyy-mm-dd";

/// 名单：编号 / 姓名 / 部门；档案：工号顺序打乱，编号是文本，还有日期。
fn seed(wb: &mut Workbook) {
    if wb.sheets.len() < 2 {
        wb.sheets.push(Sheet::new("档案"));
    }
    let mut date = wb.styles.get(0).clone();
    date.format = DATE.into();
    let date = wb.styles.intern(date);
    let mut bold = wb.styles.get(0).clone();
    bold.bold = true;
    let bold = wb.styles.intern(bold);
    let sh = &mut wb.sheets[0];
    fill(
        sh,
        0,
        &[&["编号", "姓名", "部门"], &["1", "甲"], &["2", "乙", "财务"], &["3", "丙"], &["9", "丁"]],
    );
    for c in 0..3 {
        sh.set_style(0, c, bold);
    }
    // 编号 9 查不到，新列里这一行也要沿用外观。
    sh.set_style(4, 2, bold);
    let sh = &mut wb.sheets[1];
    fill(
        sh,
        0,
        &[&["编号", "部门", "入职日期"], &["", "研发", "45003"], &["", "市场", "45002"], &["", "人事", "45001"]],
    );
    for (r, id) in [(1, "3"), (2, "2"), (3, "1")] {
        sh.set(r, 0, wps_data::text_cell(id));
        sh.set_style(r, 2, date);
    }
    sh.cols.set_many(vec![(2, 140.0)]);
}

fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    seed(&mut app.wb);
    app.wb.dirty = false;
    app
}

fn panel(app: &mut SheetApp) -> &mut LookupPanel {
    app.dialogs.data.wps_data_dialog.as_mut().unwrap().lookup.as_mut().unwrap()
}

/// 打开弹窗、改选项、等预览，再提交，与用户点「填写」走同一条路。
fn run(app: &mut SheetApp, edit: impl FnOnce(&mut LookupPanel)) -> Result<(), String> {
    app.ribbon_action("LookupFill", &egui::Context::default());
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = d.lookup.as_mut().unwrap();
    panel.settle(&app.split_view());
    edit(panel);
    panel.settle(&app.split_view());
    app.commit_lookup(d.document, panel).map_err(|e| e.to_string())
}

fn texts(wb: &Workbook, col: u32) -> Vec<String> {
    (0..5)
        .map(|r| sheetcore::style::format_cell_display(wb.sheet(0), &wb.styles, wb.date_system, r, col))
        .collect()
}

const DEPTS: [&str; 5] = ["部门", "人事", "财务", "研发", ""];
const DATES: [&str; 5] = ["入职日期", "2023-03-16", "2023-03-17", "2023-03-18", ""];

fn assert_unchanged(app: &mut SheetApp, run: impl FnOnce(&mut SheetApp) -> Result<(), String>) -> String {
    let state = |a: &SheetApp| {
        let sh = a.wb.sheet(0);
        (
            (a.undo.depth(), a.undo.top_undo_id(), a.undo.top_redo_id(), a.doc_gen, a.wb.dirty),
            (a.wb.styles.len(), sh.cell_revision(), sh.display_style_revision()),
        )
    };
    let before = state(app);
    let error = run(app).unwrap_err();
    assert_eq!(state(app), before, "{error}");
    error
}

#[test]
fn lookup_clicks_fill_columns_as_one_undo_step_and_survive_reopen() {
    let env = TestEnv::new("lookup-real-clicks");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.ribbon_action("LookupFill", &ctx);
    // 同名的部门列默认勾上，编号自动作为匹配列；财务已有内容，保留。
    let _ = draw(&mut app, &ctx);
    assert_eq!(panel(&mut app).keys, [(0, 0)]);
    assert_eq!(panel(&mut app).chosen(), [(1, Some(2))]);
    click(&mut app, &ctx, "C · 入职日期");
    assert_eq!(panel(&mut app).chosen(), [(1, Some(2)), (2, None)]);
    frames_until(&mut app, &ctx, |a| {
        let p = a.dialogs.data.wps_data_dialog.as_ref().unwrap().lookup.as_ref().unwrap();
        p.ready(&a.split_view(), a.wb.sheet(0).identity).is_ok()
    });
    let seen = draw(&mut app, &ctx);
    for line in ["共 4 行，匹配到 3 行，将填写 5 格", "1 行没找到：9", "1 格已有不同的内容，保留原值"] {
        assert!(seen.iter().any(|t| t == line), "{line}: {seen:?}");
    }
    click(&mut app, &ctx, "填写 5 格");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.status, "查找录入：已填写 5 格，1 行没有填，请核对");
    assert_eq!(app.undo.depth(), (1, 0));

    let check = |wb: &Workbook| {
        assert_eq!(texts(wb, 2), DEPTS);
        assert_eq!(texts(wb, 3), DATES);
        assert!(wb.styles.get(wb.sheet(0).style_of(0, 3)).bold, "新表头沿用旁边表头的外观");
        assert!(wb.styles.get(wb.sheet(0).style_of(4, 3)).bold, "没填到的行也沿用外观");
    };
    check(&app.wb);
    assert_eq!(app.wb.sheet(0).cols.size(3), 140.0);
    let width = app.wb.sheet(0).cols.default_size();
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(texts(&app.wb, 2), ["部门", "", "财务", "", ""]);
    assert!(app.wb.sheet(0).value(0, 3).display().is_empty());
    assert_eq!(app.wb.sheet(0).cols.size(3), width);
    assert!(app.apply_undo(true), "{}", app.status);
    check(&app.wb);
    for ext in ["xlsx", "xls"] {
        let path = env.root().join(format!("lookup.{ext}"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(&sheetcore::xlsx::load(&path).unwrap());
    }
}

#[test]
fn lookup_overwrite_replaces_rich_text_but_never_formulas() {
    let _env = TestEnv::new("lookup-overwrite");
    let mut app = app(&egui::Context::default());
    let sh = &mut app.wb.sheets[0];
    sh.set(3, 2, Cell { value: Value::text("算"), formula: Some("=\"算\"".into()) });
    let mut red = sheetcore::richtext::RichRun::plain("财");
    red.bold = true;
    sh.rich.insert((2, 2), vec![red, sheetcore::richtext::RichRun::plain("务")]);
    run(&mut app, |p| p.overwrite = true).unwrap();
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(2, 2), Value::text("市场"));
    assert!(!sh.rich.contains_key(&(2, 2)), "旧文字的局部格式不能套到新内容上");
    assert!(sh.formula_of(3, 2).is_some());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::text("财务"));
    assert_eq!(app.wb.sheet(0).rich.get(&(2, 2)).map(Vec::len), Some(2));
}

#[test]
fn lookup_rejects_locked_stale_and_foreign_targets_without_side_effects() {
    let _env = TestEnv::new("lookup-reject");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    // 留一条可重做的历史，拒绝后不能被切掉。
    run(&mut app, |_| {}).unwrap();
    assert!(app.apply_undo(false));

    app.wb.sheets[0].protection = Some(Default::default());
    let e = assert_unchanged(&mut app, |a| run(a, |p| p.choose(2, None)));
    assert!(e.contains("保护"), "{e}");
    app.wb.sheets[0].protection = None;

    let e = assert_unchanged(&mut app, |a| run(a, |p| p.keys.clear()));
    assert!(e.contains("匹配"), "{e}");
    let e = assert_unchanged(&mut app, |a| run(a, |p| p.choose(1, Some(1))));
    assert!(e.contains("没有可填写"), "姓名列已有内容，默认不覆盖：{e}");

    // 预览之后数据变了，不能照旧结果写。
    app.ribbon_action("LookupFill", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.lookup.as_mut().unwrap();
    panel.settle(&app.split_view());
    app.wb.sheets[1].set(3, 1, wps_data::text_cell("改过"));
    assert_unchanged(&mut app, |a| a.commit_lookup(d.document, panel).map_err(|e| e.to_string()));
    let e = assert_unchanged(&mut app, |a| {
        a.commit_lookup(d.document + 1, panel).map_err(|e| e.to_string())
    });
    assert!(e.contains("已切换"), "{e}");
    panel.settle(&app.split_view());
    app.sheet_idx = 1;
    let e = assert_unchanged(&mut app, |a| {
        a.commit_lookup(d.document, panel).map_err(|e| e.to_string())
    });
    assert!(e.contains("请切回"), "{e}");
    app.sheet_idx = 0;
    app.commit_lookup(d.document, panel).unwrap();
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::text("改过"));
}

#[test]
fn lookup_uses_fresh_formula_results_and_explains_duplicates() {
    let _env = TestEnv::new("lookup-formulas");
    let mut app = app(&egui::Context::default());
    let sh = &mut app.wb.sheets[1];
    sh.set(3, 1, Cell { value: Value::Empty, formula: Some("=\"人\"&\"力\"".into()) });
    sh.set(4, 0, wps_data::text_cell("3"));
    sh.set(4, 1, wps_data::text_cell("采购"));
    app.wb.calc_pending = true;
    run(&mut app, |_| {}).unwrap();
    assert_eq!(texts(&app.wb, 2), ["部门", "人力", "财务", "", ""], "编号 3 有两个部门，不替用户选");
    assert!(app.wb.sheet(0).formula_of(1, 2).is_none(), "写入的是结果，不是公式");
    app.wb.calc_pending = false;
    run(&mut app, |p| p.duplicates = Duplicates::Last).unwrap();
    assert_eq!(texts(&app.wb, 2)[3], "采购");
}

#[test]
fn lookup_without_a_second_sheet_explains_itself() {
    let _env = TestEnv::new("lookup-single-sheet");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.wb.sheets.truncate(1);
    app.ribbon_action("LookupFill", &ctx);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "没有可用的数据源表"), "{seen:?}");
}

/// 房间里：对方占用时整笔拒绝；填已有列和新增列都能同步、撤销和重做。
#[test]
fn lookup_real_tcp_lock_commit_undo_and_redo() {
    let env = TestEnv::new("lookup-tcp");
    for fresh in [false, true] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        for a in [&mut host, &mut guest] {
            seed(&mut a.wb);
            a.wb.dirty = false;
        }
        let act = |a: &mut SheetApp| run(a, |p| if fresh { p.choose(2, None) });
        let locked = |h: &SheetApp| h.lock_holder_on(0, 3, 2).is_some();
        guest.net.as_ref().unwrap().request_lock(0, 3, 2, "Guest");
        until(&mut host, &mut guest, |h, _| locked(h));
        assert_unchanged(&mut host, act);
        guest.net.as_ref().unwrap().release_lock(0, 3, 2);
        until(&mut host, &mut guest, |h, _| !locked(h));

        act(&mut host).unwrap();
        for (step, done) in [true, false, true].into_iter().enumerate() {
            if step > 0 {
                assert!(host.apply_undo(done), "{}", host.status);
            }
            let ok = |wb: &Workbook| {
                let depts = texts(wb, 2);
                (depts[1] == DEPTS[1] && depts[3] == DEPTS[3]) == done
                    && (!fresh || (texts(wb, 3) == DATES) == done)
            };
            until(&mut host, &mut guest, |h, g| {
                h.doc.collab.outbox.pending_ops() == 0 && ok(&h.wb) && ok(&g.wb)
            });
        }
    }
}
