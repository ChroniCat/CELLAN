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
    assert_eq!(panel(&mut app).pair.keys, [(0, 0)]);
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

    let e = assert_unchanged(&mut app, |a| run(a, |p| p.pair.keys.clear()));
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
    for line in ["本工作簿没有别的表", "从其他文件选…"] {
        assert!(seen.iter().any(|t| t == line), "{line}: {seen:?}");
    }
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

/// 像主界面那样每帧收一轮、发一批，直到对方也收到最后一格。返回双方最慢的一帧。
fn sync(host: &mut SheetApp, guest: &mut SheetApp, row: u32, col: u32) -> (f64, f64) {
    let start = std::time::Instant::now();
    let mut slow = (0f64, 0f64);
    let step = |a: &mut SheetApp| {
        let t = std::time::Instant::now();
        a.poll_net();
        a.drain_collab_outbox_frame();
        t.elapsed().as_secs_f64() * 1000.0
    };
    while guest.wb.sheet(0).value(row, col) == Value::Empty
        || host.doc.collab.outbox.pending_ops() > 0
    {
        slow = (slow.0.max(step(host)), slow.1.max(step(guest)));
        assert!(start.elapsed().as_secs() < 60, "H={} G={}", host.status, guest.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    slow
}

/// 协作时带列宽的整包提交最多二十万格。超出后仍要能填，不能整单拒绝。
#[test]
fn lookup_large_room_fill_goes_in_chunks_instead_of_being_refused() {
    let env = TestEnv::new("lookup-room-chunks");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let (rows, cols) = (67_000, 3);
    for a in [&mut host, &mut guest] {
        seed_large(&mut a.wb, rows, cols, Load::Styled);
    }
    let last = cols + 23;
    run(&mut host, |p| (1..=cols).for_each(|c| p.choose(c, None))).unwrap();
    assert!(host.status.contains("201000 格") && host.status.contains("列宽"), "{}", host.status);
    sync(&mut host, &mut guest, rows, last);
    for r in [1, 33_000, rows] {
        for c in last - 2..=last {
            let shown = |wb: &Workbook| {
                sheetcore::style::format_cell_display(wb.sheet(0), &wb.styles, wb.date_system, r, c)
            };
            assert!(!shown(&host.wb).is_empty());
            assert_eq!(shown(&host.wb), shown(&guest.wb), "{r},{c}");
        }
    }
    assert!(host.apply_undo(false), "{}", host.status);
    assert_eq!(host.wb.sheet(0).value(rows, last), Value::Empty);
}

/// 画一帧完整主界面，不只是弹窗。
fn main_frame(app: &mut SheetApp, ctx: &egui::Context) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1366.0, 768.0))),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        eframe::App::update(app, ctx, &mut eframe::Frame::_new_kittest())
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Load {
    Plain,
    /// 来源带日期格式和不同列宽
    Styled,
    /// 另一张表有十万条公式引用录入表
    Formulas,
    /// 录入表的目标列上有两万个数组公式
    Arrays,
    /// 数据源有两万个合并区域
    Merges,
    /// 所有行都是同一个编号
    SameKey,
}

fn seed_large(wb: &mut Workbook, rows: u32, cols: u32, load: Load) {
    let number = |n: u32| Cell { value: Value::Number(f64::from(n)), formula: None };
    let mut date = wb.styles.get(0).clone();
    date.format = DATE.into();
    let date = wb.styles.intern(date);
    wb.sheets.truncate(1);
    wb.sheets.push(Sheet::new("档案"));
    let key = |id: u32| if load == Load::SameKey { 7 } else { id };
    for (i, sh) in wb.sheets.iter_mut().enumerate() {
        sh.set(0, 0, wps_data::text_cell("编号"));
        for c in 1..=cols {
            sh.set(0, c, wps_data::text_cell(format!("列{c}")));
        }
        for r in 1..=rows {
            if i == 0 {
                sh.set(r, 0, number(key(r)));
                continue;
            }
            let id = rows + 1 - r;
            sh.set(r, 0, wps_data::text_cell(key(id).to_string()));
            for c in 1..=cols {
                if c % 2 == 0 {
                    sh.set(r, c, number(key(id)));
                    if load == Load::Styled {
                        sh.set_style(r, c, date);
                    }
                } else {
                    sh.set(r, c, wps_data::text_cell(format!("值{}", key(id))));
                }
            }
        }
        // 右侧远处另有备注，列名识别也要面对大表。
        sh.set(rows, cols + 20, wps_data::text_cell("备注"));
    }
    match load {
        Load::Styled => wb.sheets[1].cols.set_many((1..=cols).map(|c| (c, 140.0)).collect::<Vec<_>>()),
        Load::Arrays => {
            for r in (1..=40_000).step_by(2) {
                wb.sheets[0].arrays.push((sheetcore::CellRef::new(r, 1), (r, 1, r, 1)));
            }
        }
        Load::Merges => {
            for r in (1..=40_000).step_by(2) {
                wb.sheets[1].merges.push((r, 1, r + 1, 1));
            }
        }
        Load::Formulas => {
            let mut sh = Sheet::new("公式");
            for r in 0..100_000u32 {
                let formula = Some(format!("Sheet1!B{}&1", r + 2).into());
                sh.set(r, 0, Cell { value: Value::Number(0.0), formula });
            }
            wb.sheets.push(sh);
        }
        Load::Plain | Load::SameKey => {}
    }
}

/// 大表实测：打开、预览期间的每一帧、提交、之后的主界面、撤销和重做分别占用界面线程多久。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_lookup_large_tables() {
    use std::time::Instant;
    let _env = TestEnv::new("lookup-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, cols, fresh, load) in [
        (10_000u32, 3u32, true, Load::Styled),
        (100_000, 5, true, Load::Plain),
        (100_000, 5, false, Load::Plain),
        (100_000, 5, true, Load::Styled),
        (100_000, 5, false, Load::Formulas),
        (100_000, 5, false, Load::Arrays),
        (100_000, 5, false, Load::Merges),
        (100_000, 5, true, Load::SameKey),
        (500_000, 3, true, Load::Styled),
        (500_000, 3, false, Load::Plain),
    ] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;
        seed_large(&mut app.wb, rows, cols, load);
        (0..6).for_each(|_| main_frame(&mut app, &ctx));
        let t = Instant::now();
        app.ribbon_action("LookupFill", &ctx);
        let open = ms(t);
        main_frame(&mut app, &ctx);
        if fresh {
            (1..=cols).for_each(|c| panel(&mut app).choose(c, None));
        }
        let (start, mut worst, mut frames) = (Instant::now(), 0f64, 0);
        loop {
            let t = Instant::now();
            main_frame(&mut app, &ctx);
            worst = worst.max(ms(t));
            frames += 1;
            let d = app.dialogs.data.wps_data_dialog.as_ref().unwrap();
            if d.lookup.as_ref().unwrap().ready(&app.split_view(), app.wb.sheet(0).identity).is_ok() {
                break;
            }
            assert!(start.elapsed().as_secs() < 60, "预览超时 {load:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let preview = ms(start);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let t = Instant::now();
        app.commit_lookup(d.document, d.lookup.as_mut().unwrap()).unwrap();
        let commit = ms(t);
        drop(d);
        let settle = |app: &mut SheetApp| {
            let mut worst = 0f64;
            for _ in 0..40 {
                let t = Instant::now();
                main_frame(app, &ctx);
                worst = worst.max(ms(t));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            worst
        };
        let after = settle(&mut app);
        assert!(app.wb.sheet(0).value(rows, if fresh { cols + 21 } else { 2 }) != Value::Empty);
        let t = Instant::now();
        assert!(app.apply_undo(false));
        let undo = ms(t);
        let after_undo = settle(&mut app);
        let t = Instant::now();
        assert!(app.apply_undo(true));
        println!(
            "LOOKUP_PERF {load:?} rows={rows} cols={cols} fresh={fresh} open={open:.1} preview={preview:.0} worst_frame={worst:.1}/{frames} commit={commit:.0} after={after:.1} undo={undo:.0} after_undo={after_undo:.1} redo={:.0}",
            ms(t)
        );
    }
}

/// 两人协作时的大批量填写：提交占用多久、收发期间单次轮询最慢多久、多久同步完。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_lookup_large_room() {
    use std::time::Instant;
    let env = TestEnv::new("lookup-room-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, cols, fresh) in [(20_000u32, 3u32, false), (20_000, 3, true), (100_000, 3, true)] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        for a in [&mut host, &mut guest] {
            seed_large(&mut a.wb, rows, cols, Load::Styled);
        }
        host.ribbon_action("LookupFill", &egui::Context::default());
        let mut d = host.dialogs.data.wps_data_dialog.take().expect(&host.status);
        let panel = d.lookup.as_mut().unwrap();
        panel.settle(&host.split_view());
        if fresh {
            (1..=cols).for_each(|c| panel.choose(c, None));
        }
        panel.settle(&host.split_view());
        let t = Instant::now();
        host.commit_lookup(d.document, panel).unwrap();
        let commit = ms(t);
        let start = Instant::now();
        let last = if fresh { cols + 23 } else { cols };
        let (slow_host, slow_guest) = sync(&mut host, &mut guest, rows, last);
        println!(
            "LOOKUP_ROOM rows={rows} cols={cols} fresh={fresh} commit={commit:.0} host_poll={slow_host:.1} guest_poll={slow_guest:.1} synced={:.0}",
            ms(start)
        );
    }
}

#[cfg(test)]
#[test]
fn lookup_rechecks_unmerge_before_submission_and_replans() {
    let env = crate::test_env::TestEnv::new("preview-retry");
    let _display_guard = env.chinese_controls();

    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.detached_canvas = false;
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a
    };
    use sheetcore::{Cell, Value};

    for change in ["unchanged", "unmerge", "unrelated"] {
        let mut a = mk();
        a.wb.sheets.push(Sheet::new("Source"));
        a.wb.sheets.push(Sheet::new("Unrelated"));
        fill(a.wb.sheet_mut(0), 0, &[&["编号", "部门"], &["1"], &["2"]]);
        fill(
            a.wb.sheet_mut(1),
            0,
            &[&["编号", "部门"], &["1", "研发"], &["2"]],
        );
        a.wb.sheet_mut(1).merge_range(1, 1, 2, 1);
        a.open_data_tool("LookupFill");
        let mut p = a
            .dialogs
            .data
            .wps_data_dialog
            .take()
            .unwrap()
            .lookup
            .unwrap();
        p.settle(&a.split_view());
        let id = a.wb.sheet(0).identity;
        assert_eq!(p.ready(&a.split_view(), id).unwrap().filled, 2);
        if change == "unmerge" {
            a.wb.sheet_mut(1).unmerge_range(1, 1, 2, 1);
            assert!(a.wb.sheet(1).merges.is_empty());
        } else if change == "unrelated" {
            a.wb.sheet_mut(2).set(
                1,
                1,
                Cell {
                    value: Value::Number(45.),
                    formula: None,
                },
            );
        }
        let history = a.undo.depth();
        let dirty = a.wb.dirty;
        if change == "unmerge" {
            assert!(p.ready(&a.split_view(), id).is_err());
            assert!(a.commit_lookup(a.doc_uid, &p).is_err());
            assert_eq!((a.undo.depth(), a.wb.dirty), (history, dirty));
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Empty);
            assert_eq!(a.wb.sheet(0).value(2, 1), Value::Empty);
            p.settle(&a.split_view());
        }
        let merged = change != "unmerge";
        assert_eq!(
            p.ready(&a.split_view(), id).unwrap().filled,
            if merged { 2 } else { 1 }
        );
        a.commit_lookup(a.doc_uid, &p).unwrap();
        assert_eq!(a.undo.depth().0, history.0 + 1);
        let last = if merged {
            Value::text("研发")
        } else {
            Value::Empty
        };
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::text("研发"));
        assert_eq!(a.wb.sheet(0).value(2, 1), last);
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Empty);
        a.do_undo(true);
        assert_eq!(a.wb.sheet(0).value(2, 1), last);
        let path = env.path(&format!("{change}.xlsx"));
        sheetcore::xlsx::save(&path, &a.wb).unwrap();
        let check = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(check.sheet(0).value(1, 1), Value::text("研发"));
        assert_eq!(check.sheet(0).value(2, 1), last);
        if change == "unrelated" {
            assert_eq!(check.sheet(2).value(1, 1), Value::Number(45.));
        }
    }
}

#[test] // #1363
fn lookup_destination_cannot_be_the_real_anchor_of_the_key() {
    use sheetcore::Value;
    let env = TestEnv::new("m2x04-key");
    env.sc("SC_AUTO_SHARE", "0");
    for merge in [false, true] {
        for overwrite in [false, true] {
            let mut a = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            a.wb.sheets.push(Sheet::new("Source"));
            if merge {
                fill(
                    crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0),
                    0,
                    &[&["部门", "工号"], &["E01"], &["", "E02"]],
                );
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0)
                    .merge_range(1, 0, 1, 1);
            } else {
                fill(
                    crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0),
                    0,
                    &[&["部门", "工号"], &["", "E01"], &["", "E02"]],
                );
            }
            fill(
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 1),
                0,
                &[&["工号", "部门"], &["E01", "财务"], &["E02", "管理"]],
            );
            a.open_data_tool("LookupFill");
            let d = a.dialogs.data.wps_data_dialog.take().unwrap();
            let mut p = d.lookup.unwrap();
            p.settle(&a.split_view());
            p.pair.keys = vec![(1, 0)];
            p.choose(1, Some(0));
            p.overwrite = overwrite;
            p.settle(&a.split_view());
            let key = if merge { 0 } else { 1 };
            let before = a.wb.sheet(0).value(1, 0);
            assert_eq!(a.wb.sheet(0).value(1, key), Value::text("E01"));
            let expected = if merge { 1 } else { 2 };
            assert_eq!(
                p.ready(&a.split_view(), a.wb.sheet(0).identity)
                    .unwrap()
                    .filled,
                expected
            );
            a.commit_lookup(d.document, &p).unwrap();
            assert_eq!(
                a.wb.sheet(0).value(1, key),
                Value::text("E01"),
                "overwrite={overwrite}"
            );
            if !merge {
                assert_eq!(a.wb.sheet(0).value(1, 0), Value::text("财务"));
            }
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::text("管理"));
            assert_eq!(a.undo.depth(), (1, 0));
            crate::edit_regression_tests::m204_probe_file(
                &env,
                &a.wb,
                &format!("lookup-{merge}-{overwrite}"),
            );
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).value(1, 0), before);
            assert_eq!(a.wb.sheet(0).value(1, key), Value::text("E01"));
        }
    }
}
