//! 「批量处理文本」从功能区按钮到写入工作簿的真实路径。历史、保护、文件和协作的
//! 通用验收由 `edit_contract_tests` 里的 `text-batch` 契约覆盖。

use super::split_tests::{click, draw, fill, frame, frames_until};
use super::text_batch::{Mode, Place, TextBatchPanel};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Workbook};
use sheetcore::text_batch::{Breaks, Kinds, Spaces};

/// 打开弹窗、改选项、等预览，再提交，与用户点「处理」走同一条路。
fn run(app: &mut SheetApp, edit: impl FnOnce(&mut TextBatchPanel)) -> Result<(), String> {
    app.ribbon_action("TextBatch", &egui::Context::default());
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = d.text.as_mut().unwrap();
    edit(panel);
    panel.settle(&app.split_view(), app.sheet_idx, &app.sel_rects());
    app.commit_text_batch(d.document, panel).map_err(|e| e.to_string())
}

/// 编辑契约用的命令：只保留汉字。没有可改的格子算正常结束。
pub(crate) fn keep_chinese(app: &mut SheetApp) -> bool {
    let done = run(app, |p| {
        p.mode = Mode::Filter;
        p.kinds = Kinds { han: true, ..Default::default() };
    });
    match done {
        Ok(()) => true,
        Err(e) if e.contains("没有需要更改") => true,
        Err(e) => {
            app.status = e;
            false
        }
    }
}

fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn select(app: &mut SheetApp, last: (u32, u32)) {
    app.sel = (0, 0);
    app.sel_end = last;
}

fn column(wb: &Workbook, rows: u32) -> Vec<Value> {
    (0..rows).map(|r| wb.sheet(0).value(r, 0)).collect()
}

fn texts(items: &[&str]) -> Vec<Value> {
    items.iter().map(|s| Value::text(*s)).collect()
}

fn panel(app: &mut SheetApp) -> &mut TextBatchPanel {
    app.dialogs.data.wps_data_dialog.as_mut().unwrap().text.as_mut().unwrap()
}

fn is_ready(app: &SheetApp) -> bool {
    let d = app.dialogs.data.wps_data_dialog.as_ref().unwrap();
    d.text.as_ref().unwrap().ready(&app.split_view(), app.sheet_idx, &app.sel_rects()).is_ok()
}

#[test]
fn text_batch_typing_and_clicks_preview_then_write_one_undo_step() {
    let env = TestEnv::new("text-batch-clicks");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    let sh = &mut app.wb.sheets[0];
    for (r, id) in ["001", "002"].into_iter().enumerate() {
        sh.set(r as u32, 0, wps_data::text_cell(id));
    }
    sh.set(2, 0, Cell { value: Value::Number(1003.0), formula: None });
    sh.set(3, 0, Cell { value: Value::text("x"), formula: Some("=\"x\"".into()) });
    select(&mut app, (3, 0));
    app.ribbon_action("TextBatch", &ctx);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "请输入要添加的文字"), "{seen:?}");
    // 打开后光标就在第一个输入框里，直接打字。
    let _ = frame(&mut app, &ctx, vec![egui::Event::Text("PZ".into())]);
    assert_eq!(panel(&mut app).prefix, "PZ");
    frames_until(&mut app, &ctx, is_ready);
    let seen = draw(&mut app, &ctx);
    for line in ["A1:A4", "001", "PZ001", "不处理：1 格公式，1 格数值", "处理 2 格"] {
        assert!(seen.iter().any(|t| t == line), "{line}: {seen:?}");
    }
    click(&mut app, &ctx, "数值也一起处理");
    frames_until(&mut app, &ctx, is_ready);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "1 格数值变成文本"), "{seen:?}");
    let before = column(&app.wb, 4);
    click(&mut app, &ctx, "处理 3 格");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.status, "批量处理文本：已处理 3 格，另有 1 格没有处理");
    assert_eq!(app.undo.depth(), (1, 0));
    let after = texts(&["PZ001", "PZ002", "PZ1003", "x"]);
    assert_eq!(column(&app.wb, 4), after);
    assert!(app.wb.sheet(0).formula_of(3, 0).is_some());
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(column(&app.wb, 4), before);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(column(&app.wb, 4), after);

    // 再把前缀删掉：编号仍是文本，前面的零还在，存盘重开也一样。
    select(&mut app, (3, 0));
    run(&mut app, |p| (p.mode, p.keep_part, p.count) = (Mode::Cut, false, 2.0)).unwrap();
    let ids = texts(&["001", "002", "1003", "x"]);
    assert_eq!(column(&app.wb, 4), ids);
    for ext in ["xlsx", "xls"] {
        let path = env.root().join(format!("text.{ext}"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        assert_eq!(column(&sheetcore::xlsx::load(&path).unwrap(), 4), ids, "{ext}");
    }
}

#[test]
fn text_batch_every_mode_is_reachable_and_fits_the_window() {
    let _env = TestEnv::new("text-batch-modes");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    for r in 0..9 {
        app.wb.sheets[0].set(r, 0, wps_data::text_cell("编号 A-12.5\n元  整"));
    }
    select(&mut app, (8, 0));
    app.ribbon_action("TextBatch", &ctx);
    // 每次点选后都等新预览，底部按钮始终要在屏幕内。
    let mut expect = |clicks: &[&str], after: &str| {
        for label in clicks {
            click(&mut app, &ctx, label);
        }
        frames_until(&mut app, &ctx, is_ready);
        let seen = draw(&mut app, &ctx);
        assert_eq!(seen.iter().filter(|t| *t == after).count(), 6, "{after}: {seen:?}");
    };
    expect(&["按位置截取"], "编");
    expect(&["删除"], "号 A-12.5↵元  整");
    expect(&["按字符类型"], "12.5");
    expect(&["汉字"], "编号12.5元整");
    expect(&["清理空白"], "编号·A-12.5元·整");
    expect(&["换成空格"], "编号·A-12.5·元·整");
    expect(&["全部删除"], "编号A-12.5元整");
    click(&mut app, &ctx, "处理 9 格");
    assert_eq!(app.wb.sheet(0).value(8, 0), Value::text("编号A-12.5元整"));

    // 屏幕较矮、处理方式最占地方时，按钮也不能被挤出去。
    app.ribbon_action("TextBatch", &ctx);
    panel(&mut app).mode = Mode::Cut;
    panel(&mut app).place = Place::Middle;
    (panel(&mut app).from, panel(&mut app).count) = (2.0, 3.0);
    frames_until(&mut app, &ctx, is_ready);
    click(&mut app, &ctx, "处理 9 格");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("号A-"));
}

/// 改了选项、选区或数据后，旧预览都不能再写。
#[test]
fn text_batch_never_writes_a_stale_preview() {
    let _env = TestEnv::new("text-batch-stale");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["甲1", "乙1"], &["甲2", "乙2"]]);
    select(&mut app, (1, 0));
    app.ribbon_action("TextBatch", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.text.as_mut().unwrap();
    p.prefix = "a".into();
    p.settle(&app.split_view(), 0, &app.sel_rects());
    let refused = |app: &mut SheetApp, p: &mut TextBatchPanel, doc: u64| {
        let revision = app.wb.sheet(0).cell_revision();
        let e = app.commit_text_batch(doc, p).unwrap_err().to_string();
        assert_eq!((app.wb.sheet(0).cell_revision(), app.undo.depth()), (revision, (0, 0)), "{e}");
        e
    };
    assert!(refused(&mut app, p, d.document + 1).contains("已切换"));
    app.sel_end = (1, 1);
    refused(&mut app, p, d.document);
    app.sel_end = (1, 0);
    p.suffix = "b".into();
    refused(&mut app, p, d.document);
    p.suffix.clear();
    app.wb.sheets[0].set(1, 0, wps_data::text_cell("改过"));
    refused(&mut app, p, d.document);
    p.settle(&app.split_view(), 0, &app.sel_rects());
    let run = vec![sheetcore::richtext::RichRun::plain("甲1")];
    app.wb.sheets[0].rich.insert((0, 0), run);
    refused(&mut app, p, d.document);
    p.settle(&app.split_view(), 0, &app.sel_rects());
    app.commit_text_batch(d.document, p).unwrap();
    assert_eq!(column(&app.wb, 2), texts(&["甲1", "a改过"]), "带单独格式的文字不处理");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::text("乙1"));
}

fn seed_large(wb: &mut Workbook, rows: u32, cols: u32, formulas: bool) {
    wb.sheets.truncate(1);
    for r in 0..rows {
        for c in 0..cols {
            wb.sheets[0].set(r, c, wps_data::text_cell(format!(" 编号 {r}-{c}\n元 ")));
        }
    }
    if formulas {
        let mut sh = Sheet::new("公式");
        for r in 0..rows {
            let formula = Some(format!("LEN(Sheet1!A{})", r + 1).into());
            sh.set(r, 0, Cell { value: Value::Number(0.0), formula });
        }
        wb.sheets.push(sh);
    }
}

/// 房间里大批量处理分批发送，对方最终逐格一致，撤销也能同步。
#[test]
fn text_batch_large_room_edit_converges_and_undoes() {
    let env = TestEnv::new("text-batch-room");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let rows = 30_000;
    for a in [&mut host, &mut guest] {
        seed_large(&mut a.wb, rows, 1, false);
        a.wb.sheets[0].set(rows, 0, wps_data::text_cell("甲=1+1"));
    }
    select(&mut host, (sheetcore::sync::MAX_ROWS - 1, 0));
    run(&mut host, |p| {
        p.mode = Mode::Filter;
        (p.keep_kinds, p.kinds) =
            (false, Kinds { han: true, spaces: true, ..Default::default() });
    })
    .unwrap();
    let want = |r: u32| {
        if r == rows { Value::text("=1+1") } else { Value::text(format!("{r}-0")) }
    };
    let mut settle = |host: &mut SheetApp, done: bool| {
        while !host.doc.collab.outbox.is_empty() {
            assert!(host.drain_collab_outbox_frame().dispatched_ops > 0);
        }
        until(host, &mut guest, |h, g| {
            // 撤销时各行到达的先后不固定，逐格比完才算同步好。
            (0..=rows).all(|r| {
                let v = g.wb.sheet(0).value(r, 0);
                (v == want(r)) == done && v == h.wb.sheet(0).value(r, 0)
            })
        });
        assert!(guest.wb.sheet(0).formula_of(rows, 0).is_none(), "等号开头的结果仍是文本");
    };
    settle(&mut host, true);
    assert!(host.apply_undo(false), "{}", host.status);
    settle(&mut host, false);
}

/// 画一帧完整主界面，不只是弹窗。
fn main_frame(app: &mut SheetApp, ctx: &egui::Context) -> f64 {
    let t = std::time::Instant::now();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1366.0, 768.0))),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        eframe::App::update(app, ctx, &mut eframe::Frame::_new_kittest())
    });
    t.elapsed().as_secs_f64() * 1000.0
}

/// 大选区实测：预览期间的每一帧、提交、之后的主界面、撤销和重做分别占用界面线程多久。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_text_batch_large_selection() {
    use std::time::Instant;
    let _env = TestEnv::new("text-batch-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, cols, formulas) in
        [(10_000u32, 1u32, false), (100_000, 5, false), (100_000, 1, true), (500_000, 1, false)]
    {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = app(&ctx);
        app.workspace.show_start = false;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;
        seed_large(&mut app.wb, rows, cols, formulas);
        // 整列选中，和用户点列标一样。
        select(&mut app, (sheetcore::sync::MAX_ROWS - 1, cols - 1));
        (0..6).for_each(|_| _ = main_frame(&mut app, &ctx));
        app.ribbon_action("TextBatch", &ctx);
        let p = panel(&mut app);
        (p.mode, p.breaks, p.spaces) = (Mode::Clean, Breaks::Remove, Spaces::All);
        let (start, mut worst) = (Instant::now(), 0f64);
        while !is_ready(&app) {
            worst = worst.max(main_frame(&mut app, &ctx));
            assert!(start.elapsed().as_secs() < 60, "预览超时");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let preview = ms(start);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let t = Instant::now();
        app.commit_text_batch(d.document, d.text.as_mut().unwrap()).unwrap();
        let commit = ms(t);
        drop(d);
        let settle = |app: &mut SheetApp| {
            (0..40).fold(0f64, |worst, _| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                worst.max(main_frame(app, &ctx))
            })
        };
        let after = settle(&mut app);
        assert_eq!(
            app.wb.sheet(0).value(rows - 1, 0),
            Value::text(format!("编号{}-0元", rows - 1))
        );
        let t = Instant::now();
        assert!(app.apply_undo(false));
        let undo = ms(t);
        let after_undo = settle(&mut app);
        let t = Instant::now();
        assert!(app.apply_undo(true));
        println!(
            "TEXT_BATCH_PERF rows={rows} cols={cols} formulas={formulas} preview={preview:.0} worst_frame={worst:.1} commit={commit:.0} after={after:.1} undo={undo:.0} after_undo={after_undo:.1} redo={:.0}",
            ms(t)
        );
    }
}
