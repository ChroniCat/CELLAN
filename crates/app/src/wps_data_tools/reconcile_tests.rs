//! 「两表核对」从功能区按钮到结果表和标色的真实路径。

use super::split_tests::{click, draw, fill, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::Workbook;
use sheetcore::reconcile::Issue;

/// 账面与银行：金额有一处不同，各有一条单边，004 在账面重复。
fn seed(wb: &mut Workbook) {
    wb.sheets.truncate(1);
    wb.sheets.push(Sheet::new("银行"));
    wb.sheets[0].name = "账面".into();
    fill(
        &mut wb.sheets[0],
        0,
        &[&["单号", "客户", "金额"], &["1", "甲", "35.01"], &["2", "乙", "10"], &["3", "丙", "7"], &["4", "丁", "8"], &["4", "丁", "9"]],
    );
    fill(
        &mut wb.sheets[1],
        0,
        &[&["金额", "单号", "客户", "备注"], &["36", "1", "甲"], &["10.01", "2", "乙"], &["8", "4", "丁"], &["42", "5", "戊"]],
    );
}

fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    seed(&mut app.wb);
    app.wb.dirty = false;
    app
}

fn panel(app: &mut SheetApp) -> &mut ReconcilePanel {
    app.dialogs.data.wps_data_dialog.as_mut().unwrap().reconcile.as_mut().unwrap()
}

/// 打开弹窗、改选项、等预览，再提交，与用户点按钮走同一条路。
fn run(app: &mut SheetApp, edit: impl FnOnce(&mut ReconcilePanel)) -> Result<(), String> {
    app.ribbon_action("ReconcileTables", &egui::Context::default());
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = d.reconcile.as_mut().unwrap();
    panel.settle(&app.split_view());
    edit(panel);
    panel.settle(&app.split_view());
    app.commit_reconcile(d.document, panel).map_err(|e| e.to_string())
}

fn fill_of(wb: &Workbook, sheet: usize, row: u32, col: u32) -> Option<[u8; 3]> {
    wb.styles.get(wb.sheet(sheet).style_of(row, col)).fill
}

/// 六处标色：内容不同两格一对、单边、重复。
fn marked(wb: &Workbook) -> bool {
    let differ = Some(Issue::Differ.fill());
    let single = Some(Issue::Single.fill());
    let duplicate = Some(Issue::Duplicate.fill());
    [
        (0, 1, 2, differ),
        (1, 1, 0, differ),
        (0, 3, 0, single),
        (1, 4, 1, single),
        (0, 4, 0, duplicate),
        (0, 5, 0, duplicate),
        (1, 3, 1, duplicate),
    ]
    .into_iter()
    .all(|(s, r, c, want)| fill_of(wb, s, r, c) == want)
}

fn plain(wb: &Workbook) -> bool {
    (0..2).all(|s| (0..7).all(|r| (0..4).all(|c| fill_of(wb, s, r, c).is_none())))
}

fn assert_unchanged(app: &mut SheetApp, run: impl FnOnce(&mut SheetApp) -> Result<(), String>) -> String {
    let state = |a: &SheetApp| {
        (
            (a.undo.depth(), a.undo.top_undo_id(), a.undo.top_redo_id(), a.doc_gen, a.wb.dirty),
            (a.wb.styles.len(), a.wb.sheets.len()),
            [0, 1].map(|i| (a.wb.sheet(i).cell_revision(), a.wb.sheet(i).display_style_revision())),
        )
    };
    let before = state(app);
    let error = run(app).unwrap_err();
    assert_eq!(state(app), before, "{error}");
    error
}

#[test]
fn reconcile_clicks_list_and_highlight_and_each_undo_step_restores() {
    let env = TestEnv::new("reconcile-real-clicks");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.ribbon_action("ReconcileTables", &ctx);
    let _ = draw(&mut app, &ctx);
    assert_eq!(panel(&mut app).pair.keys, [(0, 1)], "单号自动作为匹配列");
    assert_eq!(panel(&mut app).chosen(), [(1, 2), (2, 0)]);
    panel(&mut app).tolerance = 0.01;
    click(&mut app, &ctx, "在两张原表上标色");
    frames_until(&mut app, &ctx, |a| {
        let p = a.dialogs.data.wps_data_dialog.as_ref().unwrap().reconcile.as_ref().unwrap();
        p.ready(&a.split_view()).is_ok()
    });
    let seen = draw(&mut app, &ctx);
    for line in [
        "左表 5 行、右表 4 行，一致的有 1 条",
        "1 条内容不同，共 1 处：1",
        "1 行只在左表里有：3",
        "1 行只在右表里有：5",
        "匹配列重复，没有比较（左表 2 行、右表 1 行）：4",
        "1 处有出入，在允许误差以内",
        "右表里没有核对的列：备注",
    ] {
        assert!(seen.iter().any(|t| t == line), "{line}: {seen:?}");
    }
    click(&mut app, &ctx, "生成结果并标色");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.status, "两表核对：6 条需要核对，已在原表标色");
    assert_eq!(app.undo.depth(), (2, 0));

    let check = |wb: &Workbook| {
        let names: Vec<_> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["账面", "银行", "核对差异", "核对未匹配"]);
        assert_eq!(wb.sheet(2).value(1, 4), Value::Number(-0.99));
        assert_eq!(wb.sheet(3).value(1, 0).display(), "仅左表有");
        assert_eq!(wb.sheet(3).used_bounds().unwrap().2, 5);
        for i in [2, 3] {
            assert_eq!(wb.sheet(i).freeze, Some((1, 0)));
            let width = wb.sheet(i).cols.size(1);
            assert!(width > 105.0, "列宽要跟着保存：{width}");
        }
    };
    check(&app.wb);
    assert!(marked(&app.wb));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(35.01), "只改底色");
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(plain(&app.wb), "第一步撤销还原两张原表的底色");
    check(&app.wb);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 2);
    assert!(app.apply_undo(true) && app.apply_undo(true), "{}", app.status);
    check(&app.wb);
    assert!(marked(&app.wb));
    let path = env.root().join("reconcile.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    check(&back);
    assert!(marked(&back));
    let path = env.root().join("reconcile.xls");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    check(&back);
    assert!(fill_of(&back, 0, 1, 2).is_some());
}

#[test]
fn reconcile_after_fixing_the_data_clears_old_highlights() {
    let _env = TestEnv::new("reconcile-again");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    let only_mark = |p: &mut ReconcilePanel| (p.report, p.mark) = (false, true);
    run(&mut app, only_mark).unwrap();
    assert_eq!((app.wb.sheets.len(), app.undo.depth()), (2, (1, 0)));
    let e = assert_unchanged(&mut app, |a| run(a, only_mark));
    assert!(e.contains("已经标好"), "{e}");

    // 改成完全一致后再核对。
    let left = app.wb.sheets[0].clone();
    let sh = &mut app.wb.sheets[1];
    for r in 1..=5 {
        for (from, to) in [(0, 1), (1, 2), (2, 0)] {
            sh.set(r, to, wps_data::text_cell(left.value(r, from).display()));
        }
    }
    app.wb.sheets[0].set(5, 0, wps_data::text_cell("6"));
    app.wb.sheets[1].set(5, 1, wps_data::text_cell("6"));
    run(&mut app, only_mark).unwrap();
    assert!(app.status.contains("全部一致"), "{}", app.status);
    assert!(plain(&app.wb));
    app.ribbon_action("ReconcileTables", &ctx);
    frames_until(&mut app, &ctx, |a| {
        let d = a.dialogs.data.wps_data_dialog.as_ref().unwrap();
        !d.reconcile.as_ref().unwrap().busy()
    });
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "两张表一致"), "{seen:?}");
}

#[test]
fn reconcile_rejects_protected_stale_and_foreign_targets_without_side_effects() {
    let _env = TestEnv::new("reconcile-reject");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    run(&mut app, |_| {}).unwrap();
    assert!(app.apply_undo(false), "留一条可重做的历史");

    // 右表受保护时，左表和结果表也都不动。
    app.wb.sheets[1].protection = Some(Default::default());
    let e = assert_unchanged(&mut app, |a| run(a, |p| p.mark = true));
    assert!(e.contains("保护"), "{e}");
    app.wb.sheets[1].protection = None;

    let e = assert_unchanged(&mut app, |a| run(a, |p| p.report = false));
    assert!(e.contains("输出方式"), "{e}");
    let e = assert_unchanged(&mut app, |a| run(a, |p| p.choose(2, None)));
    assert!(e.contains("右表的对应列"), "{e}");
    let e = assert_unchanged(&mut app, |a| run(a, |p| p.pair.keys.clear()));
    assert!(e.contains("匹配"), "{e}");

    // 预览之后数据变了，不能照旧结果写。
    app.ribbon_action("ReconcileTables", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.reconcile.as_mut().unwrap();
    panel.settle(&app.split_view());
    app.wb.sheets[1].set(1, 0, wps_data::text_cell("35.01"));
    assert_unchanged(&mut app, |a| a.commit_reconcile(d.document, panel).map_err(|e| e.to_string()));
    let e = assert_unchanged(&mut app, |a| {
        a.commit_reconcile(d.document + 1, panel).map_err(|e| e.to_string())
    });
    assert!(e.contains("已切换"), "{e}");
    panel.settle(&app.split_view());
    app.commit_reconcile(d.document, panel).unwrap();
    assert_eq!(app.wb.sheet(2).value(1, 0), Value::Number(2.0), "剩下单号 2 差一分");
}

/// 选到另一边正用着的表时两边对调，不会卡在“同一张表”。
#[test]
fn reconcile_picking_the_other_side_swaps_and_a_single_sheet_explains_itself() {
    let _env = TestEnv::new("reconcile-swap");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.ribbon_action("ReconcileTables", &ctx);
    let ids = panel(&mut app).pair.ids;
    click(&mut app, &ctx, "账面");
    let _ = draw(&mut app, &ctx);
    let popup = frames_popup_pick(&mut app, &ctx, "银行");
    assert!(popup, "下拉列表里应有另一张表");
    assert_eq!(panel(&mut app).pair.ids, [ids[1], ids[0]]);
    assert_dialog_keeps_its_width(&mut app, &ctx);
    app.dialogs.data.wps_data_dialog = None;
    app.wb.sheets.truncate(1);
    app.ribbon_action("ReconcileTables", &ctx);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "请选择右表"), "{seen:?}");
}

/// 多加几列匹配时，按钮要放得下，弹窗不能被撑宽。
fn assert_dialog_keeps_its_width(app: &mut SheetApp, ctx: &egui::Context) {
    crate::install_fonts(ctx);
    for more in 0..3 {
        if more > 0 {
            click(app, ctx, "+ 再加一列");
        }
        (0..3).for_each(|_| drop(draw(app, ctx)));
        let widest = ctx.memory(|m| {
            m.layer_ids()
                .filter_map(|l| m.area_rect(l.id))
                .map(|r| r.width())
                // 全屏的背景层不算。
                .filter(|w| *w < 1300.0)
                .fold(0.0, f32::max)
        });
        assert!((590.0..=602.0).contains(&widest), "匹配列 {}：{widest}", more + 1);
    }
    assert_eq!(panel(app).pair.keys.len(), 3);
}

/// 弹出列表里的项和弹窗上的文字可能相同，取最后画出来的那一个。
fn frames_popup_pick(app: &mut SheetApp, ctx: &egui::Context, label: &str) -> bool {
    use super::split_tests::frame;
    fn find(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find(s, label)),
            _ => None,
        }
    }
    let out = frame(app, ctx, vec![]);
    let Some(pos) = out.shapes.iter().rev().find_map(|s| find(&s.shape, label)) else {
        return false;
    };
    let press = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    let _ = frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
    let _ = frame(app, ctx, vec![press(true)]);
    let _ = frame(app, ctx, vec![press(false)]);
    true
}

/// 房间里结果表还没得到确认时，样式表里只多出标色用到的样式。
#[test]
fn reconcile_room_report_leaves_only_mark_styles_until_it_is_accepted() {
    let env = TestEnv::new("reconcile-room-styles");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        seed(&mut a.wb);
        a.wb.dirty = false;
    }
    let (sheets, before) = (host.wb.sheets.len(), host.wb.styles.len());
    run(&mut host, |p| p.mark = true).unwrap();
    assert_eq!(host.wb.sheets.len(), sheets, "结果表还在等确认");
    let used: std::collections::HashSet<usize> = (0..2)
        .flat_map(|s| (0..7u32).flat_map(move |r| (0..4u32).map(move |c| (s, r, c))))
        .map(|(s, r, c)| usize::from(host.wb.sheet(s).style_of(r, c)))
        .collect();
    assert!(host.wb.styles.len() > before);
    for id in before..host.wb.styles.len() {
        assert!(used.contains(&id), "样式 {id} 没有任何单元格使用");
    }
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.doc.collab.outbox.pending_ops() == 0 && a.wb.sheets.len() == sheets + 2 && marked(&a.wb)
        })
    });
}

/// 房间里：对方占用任何一格时整笔拒绝；标色和结果表都能同步、撤销和重做。
#[test]
fn reconcile_real_tcp_lock_commit_undo_and_redo() {
    let env = TestEnv::new("reconcile-tcp");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        seed(&mut a.wb);
        a.wb.dirty = false;
    }
    let act = |a: &mut SheetApp| run(a, |p| p.mark = true);
    let locked = |h: &SheetApp| h.lock_holder_on(1, 4, 1).is_some();
    guest.net.as_ref().unwrap().request_lock(1, 4, 1, "Guest");
    until(&mut host, &mut guest, |h, _| locked(h));
    assert_unchanged(&mut host, act);
    guest.net.as_ref().unwrap().release_lock(1, 4, 1);
    until(&mut host, &mut guest, |h, _| !locked(h));

    for by_host in [true, false] {
        let base = host.wb.sheets.len();
        let settled = |h: &SheetApp, g: &SheetApp, sheets: usize, on: bool| {
            [h, g].into_iter().all(|a| {
                a.doc.collab.outbox.pending_ops() == 0
                    && a.wb.sheets.len() == sheets
                    && if on { marked(&a.wb) } else { plain(&a.wb) }
            })
        };
        act(if by_host { &mut host } else { &mut guest }).unwrap();
        until(&mut host, &mut guest, |h, g| settled(h, g, base + 2, true));
        assert_eq!(guest.wb.sheets[base].value(1, 1).display(), "金额");
        for a in [&host, &guest] {
            let sh = &a.wb.sheets[base];
            assert_eq!(sh.freeze, Some((1, 0)));
            assert!(sh.cols.size(1) > 105.0, "列宽要同步给对方");
        }
        // 两步历史逐个撤销，再逐个重做。
        for redo in [false, true] {
            for step in 0..2 {
                let a = if by_host { &mut host } else { &mut guest };
                assert!(a.apply_undo(redo), "{by_host} {redo} {step}: {}", a.status);
                let depth = if redo { (step + 1, 1 - step) } else { (1 - step, step + 1) };
                until(&mut host, &mut guest, |h, g| {
                    let a = if by_host { h } else { g };
                    a.undo.depth() == depth
                });
            }
            let (sheets, on) = if redo { (base + 2, true) } else { (base, false) };
            until(&mut host, &mut guest, |h, g| settled(h, g, sheets, on));
        }
        for _ in 0..2 {
            let a = if by_host { &mut host } else { &mut guest };
            let depth = a.undo.depth().0;
            assert!(a.apply_undo(false), "{}", a.status);
            until(&mut host, &mut guest, |h, g| {
                (if by_host { h } else { g }).undo.depth().0 == depth - 1
            });
        }
        until(&mut host, &mut guest, |h, g| settled(h, g, base, false));
    }
}

fn seed_large(wb: &mut Workbook, rows: u32, cols: u32, changed_every: u32) {
    let number = |n: u32| sheetcore::Cell { value: Value::Number(f64::from(n)), formula: None };
    wb.sheets.truncate(1);
    wb.sheets.push(Sheet::new("银行"));
    for (i, sh) in wb.sheets.iter_mut().enumerate() {
        sh.set(0, 0, wps_data::text_cell("单号"));
        for c in 1..=cols {
            sh.set(0, c, wps_data::text_cell(format!("列{c}")));
        }
        for r in 1..=rows {
            // 右表倒着放，编号写成文本。
            let id = if i == 0 { r } else { rows + 1 - r };
            sh.set(r, 0, if i == 0 { number(id) } else { wps_data::text_cell(id.to_string()) });
            for c in 1..=cols {
                let bump = u32::from(i == 1 && id % changed_every == 0);
                let cell = if c % 2 == 0 {
                    wps_data::text_cell(format!("值{}", id + bump))
                } else {
                    number(id + bump)
                };
                sh.set(r, c, cell);
            }
        }
    }
}

/// 画一帧完整主界面，不只是弹窗。返回毫秒。
fn main_frame(app: &mut SheetApp, ctx: &egui::Context) -> f64 {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1366.0, 768.0))),
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let _ = ctx.run(input, |ctx| {
        eframe::App::update(app, ctx, &mut eframe::Frame::_new_kittest())
    });
    t.elapsed().as_secs_f64() * 1000.0
}

/// 大表实测：打开、核对期间的每一帧、改选项丢弃旧结果、提交、之后的主界面、撤销和重做各占界面线程多久。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_reconcile_large_tables() {
    use std::time::Instant;
    let _env = TestEnv::new("reconcile-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, cols, every) in
        [(10_000u32, 5u32, 100u32), (100_000, 5, 100), (100_000, 5, 1), (500_000, 3, 100)]
    {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;
        seed_large(&mut app.wb, rows, cols, every);
        for _ in 0..6 {
            main_frame(&mut app, &ctx);
        }
        let t = Instant::now();
        app.ribbon_action("ReconcileTables", &ctx);
        let open = ms(t) + main_frame(&mut app, &ctx);
        panel(&mut app).mark = true;
        let wait = |app: &mut SheetApp| {
            let (start, mut worst) = (Instant::now(), 0f64);
            loop {
                worst = worst.max(main_frame(app, &ctx));
                let view = app.split_view();
                let d = app.dialogs.data.wps_data_dialog.as_ref().unwrap();
                if d.reconcile.as_ref().unwrap().ready(&view).is_ok() {
                    return (ms(start), worst);
                }
                assert!(start.elapsed().as_secs() < 60, "核对超时");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let (preview, worst) = wait(&mut app);
        panel(&mut app).tolerance = 0.5;
        let (_, worst_again) = wait(&mut app);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let t = Instant::now();
        app.commit_reconcile(d.document, d.reconcile.as_mut().unwrap()).unwrap();
        let commit = ms(t);
        let t = Instant::now();
        drop(d);
        let dispose = ms(t);
        let settle = |app: &mut SheetApp| {
            (0..40).fold(0f64, |worst, _| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                worst.max(main_frame(app, &ctx))
            })
        };
        let after = settle(&mut app);
        let mut history = Vec::new();
        for redo in [false, false, true, true] {
            let t = Instant::now();
            assert!(app.apply_undo(redo));
            history.push(ms(t).round());
        }
        println!(
            "RECON_PERF rows={rows} cols={cols} every={every} open={open:.1} preview={preview:.0} worst_frame={worst:.1}/{worst_again:.1} commit={commit:.0} dispose={dispose:.1} after={after:.1} undo_redo={history:?} after_undo={:.1}",
            settle(&mut app)
        );
    }
}

/// 两人协作时的大批量标色加结果表：提交占用多久、收发期间最慢一帧、多久同步完。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_reconcile_large_room() {
    use std::time::Instant;
    let env = TestEnv::new("reconcile-room-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, every) in [(20_000u32, 10u32), (100_000, 20)] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        for a in [&mut host, &mut guest] {
            seed_large(&mut a.wb, rows, 3, every);
        }
        host.ribbon_action("ReconcileTables", &egui::Context::default());
        let mut d = host.dialogs.data.wps_data_dialog.take().expect(&host.status);
        let panel = d.reconcile.as_mut().unwrap();
        panel.mark = true;
        panel.settle(&host.split_view());
        let t = Instant::now();
        host.commit_reconcile(d.document, panel).unwrap();
        let commit = ms(t);
        let (start, mut slow) = (Instant::now(), [0f64; 2]);
        let done = |a: &SheetApp| {
            a.wb.sheets.len() == 3 && fill_of(&a.wb, 1, rows + 1 - every, 3).is_some()
        };
        while !(done(&host) && done(&guest) && host.doc.collab.outbox.pending_ops() == 0) {
            for (i, a) in [&mut host, &mut guest].into_iter().enumerate() {
                let t = Instant::now();
                a.poll_net();
                a.drain_collab_outbox_frame();
                slow[i] = slow[i].max(ms(t));
            }
            assert!(start.elapsed().as_secs() < 60, "H={} G={}", host.status, guest.status);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        println!(
            "RECON_ROOM rows={rows} every={every} commit={commit:.0} host_poll={:.1} guest_poll={:.1} synced={:.0}",
            slow[0], slow[1], ms(start)
        );
    }
}

#[test]
fn report_only_draft_cannot_be_reused_after_enabling_highlight() {
    let env = TestEnv::new("m1-reconcile-switch");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = app(&ctx);
    a.workspace.show_start = false;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.local_history = false;
    let depth = a.undo.depth();
    a.ribbon_action("ReconcileTables", &ctx);
    let mut d = a.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.reconcile.as_mut().unwrap();
    p.tolerance = 0.01;
    p.report = true;
    p.mark = false;
    p.settle(&a.split_view());
    let only = p.ready(&a.split_view()).unwrap();
    assert!(only.report && !only.mark && only.plan.issues() > 0);
    p.mark = true;
    let stale = p.ready(&a.split_view()).is_ok();
    p.settle(&a.split_view());
    let highlighted = p.ready(&a.split_view()).unwrap();
    assert!(highlighted.mark && highlighted.report);
    assert!(highlighted.plan.mark_count() > 0 && !highlighted.plan.marks_overflow);
    assert_eq!(highlighted.plan.issues(), only.plan.issues());
    assert!(plain(&a.wb));
    assert_eq!(a.undo.depth(), depth);
    p.report = false;
    p.settle(&a.split_view());
    a.commit_reconcile(d.document, p).unwrap();
    assert!(marked(&a.wb));
    assert_eq!(a.wb.sheets.len(), 2);
    assert!(a.apply_undo(false), "{}", a.status);
    assert!(plain(&a.wb));
    assert!(!stale, "启用标色时不得领取尚未计算标色的纯报告计划");
    assert_eq!(only.plan.mark_count(), 0);
}

#[test] // #1279
fn first_reconciliation_never_claims_an_unchecked_cell_by_its_color() {
    let env = TestEnv::new("m2x04-marks");
    env.sc("SC_AUTO_SHARE", "0");
    for color in [Issue::Differ.fill(), [1, 2, 3]] {
        for equal in [false, true] {
            let mut a = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            a.wb.sheets.push(Sheet::new("Other"));
            fill(
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0),
                0,
                &[&["单号", "金额", "备注"], &["1", "50", "memo"]],
            );
            fill(
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 1),
                0,
                &[&["单号", "金额"], &["1", if equal { "50" } else { "55" }]],
            );
            let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
                fill: Some(color),
                ..Default::default()
            });
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set_style(1, 2, sid);
            a.open_data_tool("ReconcileTables");
            let d = a.dialogs.data.wps_data_dialog.take().unwrap();
            let mut p = d.reconcile.unwrap();
            p.mark = true;
            p.report = false;
            p.settle(&a.split_view());
            assert_eq!(p.chosen(), vec![(1, 1)]);
            let prepared = p.ready(&a.split_view());
            // Existing ready() returns Err("") for zero marks and no report.
            match prepared {
                Ok(work) => assert_eq!(work.plan.issues() == 0, equal),
                Err(msg) => assert!(equal && msg.is_empty(), "{msg}"),
            }
            let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
            let result = a.commit_reconcile(d.document, &p);
            assert_eq!(fill_of(&a.wb, 0, 1, 2), Some(color));
            if equal {
                assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
            } else {
                result.unwrap();
                assert_eq!(fill_of(&a.wb, 0, 1, 1), Some(Issue::Differ.fill()));
                assert!(a.apply_undo(false));
                assert_eq!(fill_of(&a.wb, 0, 1, 2), Some(color));
                assert_eq!(fill_of(&a.wb, 0, 1, 1), None);
            }
        }
    }
}

// Add to crates/app/src/wps_data_tools/reconcile_tests.rs beside
// reconcile_after_fixing_the_data_clears_old_highlights, reusing run(), app(), fill_of().
// issue #1279. No formula, external file, host, or network. The manual-edit setup
// intentionally changes style ID even for the same RGB value.
#[test]
fn resolved_highlights_require_ownership_after_manual_restyle_or_reopen() {
    let env = TestEnv::new("m2x04-stale-tint");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    let ctx = egui::Context::default();
    for mode in ["intact", "restyled-same", "restyled-other", "reopened"] {
        let mut a = app(&ctx);
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let mark = |p: &mut ReconcilePanel| (p.report, p.mark) = (false, true);
        let color = Issue::Differ.fill();
        run(&mut a, mark).unwrap();
        assert_eq!(
            (fill_of(&a.wb, 0, 1, 2), fill_of(&a.wb, 1, 1, 0)),
            (Some(color), Some(color))
        );
        let custom = if mode == "restyled-other" {
            [1, 2, 3]
        } else {
            color
        };
        if mode.starts_with("restyled-") {
            let sid = a.wb.sheet(0).style_of(1, 2);
            let mut style = a.wb.styles.get(sid).clone();
            style.fill = Some(custom);
            style.bold = !style.bold;
            let replacement = a.wb.styles.intern(style);
            assert_ne!(sid, replacement);
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set_style(
                1,
                2,
                replacement,
            );
        }
        let amount = a.wb.sheet(0).get(1, 2).unwrap().into_owned();
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 1).set(1, 0, amount);
        if mode == "reopened" {
            let path = env.path("manual-tints.xlsx");
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = app(&ctx);
            reopened.app.autosave = false;
            reopened.app.prefs.backup_enabled = false;
            reopened.doc.collab.auto_share = false;
            reopened.wb = sheetcore::xlsx::load(&path).unwrap();
            let before = reopened.undo.depth();
            // With no persisted proof, an unchanged fill cannot be a clear intent.
            assert_eq!(fill_of(&reopened.wb, 0, 1, 2), Some(color));
            assert_eq!(fill_of(&reopened.wb, 1, 1, 0), Some(color));
            let result = run(&mut reopened, mark);
            let note = result.unwrap_err();
            assert!(
                note.contains("已经标好"),
                "the panel must reach the unchanged result: {note}"
            );
            assert_eq!(before, reopened.undo.depth());
            assert_eq!(fill_of(&reopened.wb, 0, 1, 2), Some(color));
            assert_eq!(fill_of(&reopened.wb, 1, 1, 0), Some(color));
            continue;
        }
        run(&mut a, mark).unwrap();
        assert_eq!(
            fill_of(&a.wb, 1, 1, 0),
            None,
            "the unchanged other sheet still has a receipt"
        );
        assert_eq!(
            fill_of(&a.wb, 0, 1, 2),
            (mode != "intact").then_some(custom)
        );
        assert!(a.apply_undo(false));
        assert_eq!(fill_of(&a.wb, 1, 1, 0), Some(color));
        assert_eq!(fill_of(&a.wb, 0, 1, 2), Some(custom));
    }
}

#[cfg(test)]
mod m5p2a_r;
