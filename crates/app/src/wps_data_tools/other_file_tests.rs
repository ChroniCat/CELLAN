//! 「两表核对」「查找录入」从另一个文件取数的真实路径。

use super::split_tests::{click, draw, fill, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::Workbook;
use sheetcore::reconcile::Issue;

const DATE: &str = "yyyy-mm-dd";

/// 只有一张表的账面。
fn seed(wb: &mut Workbook) {
    wb.sheets.truncate(1);
    wb.sheets[0].name = "账面".into();
    fill(
        &mut wb.sheets[0],
        0,
        &[&["单号", "客户", "金额"], &["1", "甲", "35.01"], &["2", "乙", "10"], &["3", "丙", "7"]],
    );
}

fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    seed(&mut app.wb);
    app.wb.dirty = false;
    app
}

/// 对账单：第一张是说明，第二张才是流水，还有一张隐藏表。
fn statement() -> Workbook {
    let mut wb = Workbook::new_blank();
    let mut style = wb.styles.get(0).clone();
    style.format = DATE.into();
    let date = wb.styles.intern(style);
    wb.sheets[0].name = "说明".into();
    fill(&mut wb.sheets[0], 0, &[&["本文件由银行导出"]]);
    let mut sh = Sheet::new("流水");
    fill(
        &mut sh,
        0,
        &[
            &["金额", "单号", "客户", "到账日"],
            &["36", "1", "甲", "45001"],
            &["10", "2", "乙", "45002"],
            &["42", "5", "戊", "45003"],
        ],
    );
    (1..4).for_each(|r| sh.set_style(r, 3, date));
    wb.sheets.push(sh);
    let mut hidden = Sheet::new("底稿");
    hidden.hidden = true;
    wb.sheets.push(hidden);
    wb
}

fn save(env: &TestEnv, name: &str, wb: &Workbook) -> PathBuf {
    let path = env.root().join(name);
    sheetcore::xlsx::save_atomic(&path, wb).unwrap();
    path
}

fn dialog(app: &SheetApp) -> &ToolsDialog {
    app.dialogs.data.wps_data_dialog.as_ref().unwrap()
}

fn pair(app: &mut SheetApp) -> &mut pair::SheetPair {
    let d = app.dialogs.data.wps_data_dialog.as_mut().unwrap();
    match (&mut d.reconcile, &mut d.lookup) {
        (Some(p), _) => &mut p.pair,
        (_, Some(p)) => &mut p.pair,
        _ => unreachable!(),
    }
}

/// 系统的选择框关掉之后，与真实操作走同一条路。
fn choose(app: &mut SheetApp, ctx: &egui::Context, path: &Path) {
    let source = app.other_file(FileRequest::Reload(path.to_owned())).unwrap();
    let asker = app.data_tool_asker();
    pair(app).load(source, asker);
    frames_until(app, ctx, |a| {
        let d = dialog(a);
        let busy = |p: &pair::SheetPair| p.loading();
        !d.reconcile.as_ref().map_or_else(|| busy(&d.lookup.as_ref().unwrap().pair), |p| busy(&p.pair))
    });
}

fn ready(app: &SheetApp) -> bool {
    let (d, view) = (dialog(app), app.split_view());
    let first = app.wb.sheet(0).identity;
    d.reconcile.as_ref().is_some_and(|p| p.ready(&view).is_ok())
        || d.lookup.as_ref().is_some_and(|p| p.ready(&view, first).is_ok())
}

fn fill_of(wb: &Workbook, row: u32, col: u32) -> Option<[u8; 3]> {
    wb.styles.get(wb.sheet(0).style_of(row, col)).fill
}

fn shown(wb: &Workbook, row: u32, col: u32) -> String {
    sheetcore::style::format_cell_display(wb.sheet(0), &wb.styles, wb.date_system, row, col)
}

#[test]
fn reconcile_with_another_file_marks_only_this_workbook_and_undoes() {
    let env = TestEnv::new("other-file-reconcile");
    let path = save(&env, "对账单.xlsx", &statement());
    let original = std::fs::read(&path).unwrap();
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.ribbon_action("ReconcileTables", &ctx);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "从其他文件选…"), "{seen:?}");
    choose(&mut app, &ctx, &path);
    // 跳过说明页，自动选中有同名列的那张；隐藏表不列出来。
    frames_until(&mut app, &ctx, ready);
    let seen = draw(&mut app, &ctx);
    for line in ["流水（对账单.xlsx）", "重新读取", "1 条内容不同，共 1 处：1", "1 行只在右表里有：5"] {
        assert!(seen.iter().any(|t| t == line), "{line}: {seen:?}");
    }
    click(&mut app, &ctx, "在左表标色");
    frames_until(&mut app, &ctx, ready);
    let styles = app.wb.styles.len();
    click(&mut app, &ctx, "生成结果并标色");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);

    let check = |wb: &Workbook| {
        let names: Vec<_> = wb.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["账面", "核对差异", "核对未匹配"]);
        assert_eq!(wb.sheet(1).value(0, 3).display(), "右表：流水（对账单.xlsx）");
        assert_eq!(wb.sheet(1).value(1, 3), Value::Number(36.0));
        assert_eq!(wb.sheet(2).value(2, 1).display(), "流水（对账单.xlsx）");
    };
    check(&app.wb);
    assert_eq!(fill_of(&app.wb, 1, 2), Some(Issue::Differ.fill()));
    assert_eq!(fill_of(&app.wb, 3, 0), Some(Issue::Single.fill()));
    assert!(app.wb.styles.len() <= styles + 8, "没用到的样式不能带进来");
    for ext in ["xlsx", "xls"] {
        let saved = save(&env, &format!("核对.{ext}"), &app.wb);
        check(&sheetcore::xlsx::load(&saved).unwrap());
    }
    assert!(app.apply_undo(false) && app.apply_undo(false), "{}", app.status);
    assert_eq!((app.wb.sheets.len(), fill_of(&app.wb, 1, 2)), (1, None));
    assert!(app.apply_undo(true) && app.apply_undo(true), "{}", app.status);
    check(&app.wb);
    assert_eq!(std::fs::read(&path).unwrap(), original, "另一个文件一个字节都不能变");
}

#[test]
fn lookup_from_another_file_brings_dates_and_survives_reopen() {
    let env = TestEnv::new("other-file-lookup");
    let path = save(&env, "对账单.xls", &statement());
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.ribbon_action("LookupFill", &ctx);
    choose(&mut app, &ctx, &path);
    click(&mut app, &ctx, "D · 到账日");
    frames_until(&mut app, &ctx, ready);
    click(&mut app, &ctx, "填写 2 格");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    let check = |wb: &Workbook| {
        let got: Vec<_> = (0..4).map(|r| shown(wb, r, 3)).collect();
        assert_eq!(got, ["到账日", "2023-03-16", "2023-03-17", ""]);
        assert_eq!(wb.sheets.len(), 1, "只填结果，不带来工作表");
    };
    check(&app.wb);
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false));
    assert_eq!(shown(&app.wb, 1, 3), "");
    assert!(app.apply_undo(true));
    for ext in ["xlsx", "xls"] {
        let saved = save(&env, &format!("填好.{ext}"), &app.wb);
        check(&sheetcore::xlsx::load(&saved).unwrap());
    }
}

#[test]
fn another_file_reload_keeps_choices_and_failures_change_nothing() {
    let env = TestEnv::new("other-file-reload");
    let mut wb = statement();
    let path = save(&env, "对账单.xlsx", &wb);
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    app.wb.path = Some(env.root().join("账面.xlsx"));
    app.ribbon_action("ReconcileTables", &ctx);
    choose(&mut app, &ctx, &path);
    // 改一列的对应关系，再让对方文件变化。
    let choices = {
        let d = app.dialogs.data.wps_data_dialog.as_mut().unwrap();
        let p = d.reconcile.as_mut().unwrap();
        p.choose(1, Some(3));
        p.chosen()
    };
    wb.sheets[1].set(3, 1, sheetcore::Cell { value: Value::Number(3.0), formula: None });
    save(&env, "对账单.xlsx", &wb);
    choose(&mut app, &ctx, &path);
    frames_until(&mut app, &ctx, ready);
    let seen = draw(&mut app, &ctx);
    assert_eq!(dialog(&app).reconcile.as_ref().unwrap().chosen(), choices, "重新读取保留选择");
    assert!(!seen.iter().any(|t| t.contains("只在右表里有")), "取到的是新内容：{seen:?}");

    let ids = pair(&mut app).ids;
    let state = |a: &SheetApp| (a.undo.depth(), a.wb.dirty, a.wb.sheet(0).cell_revision());
    let before = state(&app);
    let broken = env.root().join("坏的.xlsx");
    std::fs::write(&broken, b"not a workbook").unwrap();
    let current = app.wb.path.clone().unwrap();
    for (bad, want) in
        [(broken, "文件已损坏"), (env.root().join("不存在.xlsx"), "找不到这个文件"), (current, "这就是当前文件")]
    {
        choose(&mut app, &ctx, &bad);
        let seen = draw(&mut app, &ctx);
        assert!(seen.iter().any(|t| t == "没有读取这个文件"), "{bad:?} {seen:?}");
        assert!(seen.iter().any(|t| t.contains(want)), "{want}: {seen:?}");
        assert_eq!(pair(&mut app).ids, ids, "读失败时原来选的还在");
    }
    assert_eq!(state(&app), before);
    // 换成功的文件后错误提示消失。
    choose(&mut app, &ctx, &path);
    assert!(!draw(&mut app, &ctx).iter().any(|t| t == "没有读取这个文件"));
    // 读取途中关掉弹窗，不留下任何改动。
    let source = app.other_file(FileRequest::Reload(path)).unwrap();
    let asker = app.data_tool_asker();
    pair(&mut app).load(source, asker);
    app.dialogs.data.wps_data_dialog = None;
    assert_eq!(state(&app), before);
}

#[test]
fn another_file_open_in_a_tab_uses_its_unsaved_content() {
    let env = TestEnv::new("other-file-open-tab");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    let path = save(&env, "对账单.xlsx", &statement());
    let mut open = sheetcore::xlsx::load(&path).unwrap();
    open.path = Some(path.clone());
    // 新标签里打开对账单，改了还没保存，再切回账面。
    crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(&mut *app, open);
    app.wb.path = Some(path.clone());
    let paid = sheetcore::Cell { value: Value::Number(35.01), formula: None };
    app.wb.sheets[1].set(1, 0, paid);
    app.switch_tab(0);
    assert_eq!(app.wb.sheets[0].name, "账面");
    app.ribbon_action("ReconcileTables", &ctx);
    choose(&mut app, &ctx, &path);
    frames_until(&mut app, &ctx, ready);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t.contains("一致的有 2 条")), "{seen:?}");
}

/// 房间里：来自另一个文件的结果同步给对方，撤销也一起还原。
#[test]
fn another_file_real_tcp_results_reach_the_peer_and_undo() {
    let env = TestEnv::new("other-file-tcp");
    let path = save(&env, "对账单.xlsx", &statement());
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        seed(&mut a.wb);
        a.wb.dirty = false;
    }
    guest.ribbon_action("LookupFill", &ctx);
    choose(&mut guest, &ctx, &path);
    let mut d = guest.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.lookup.as_mut().unwrap();
    panel.choose(3, None);
    panel.settle(&guest.split_view());
    guest.commit_lookup(d.document, panel).unwrap();
    let filled = |a: &SheetApp| shown(&a.wb, 1, 3) == "2023-03-16";
    until(&mut host, &mut guest, |h, g| filled(h) && filled(g));

    guest.ribbon_action("ReconcileTables", &ctx);
    choose(&mut guest, &ctx, &path);
    let mut d = guest.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.reconcile.as_mut().unwrap();
    panel.mark = true;
    panel.settle(&guest.split_view());
    guest.commit_reconcile(d.document, panel).unwrap();
    let marked = |a: &SheetApp| {
        a.wb.sheets.len() == 3 && fill_of(&a.wb, 1, 2) == Some(Issue::Differ.fill())
    };
    until(&mut host, &mut guest, |h, g| {
        marked(h) && marked(g) && g.doc.collab.outbox.pending_ops() == 0
    });
    assert_eq!(host.wb.sheet(1).value(0, 3).display(), "右表：流水（对账单.xlsx）");
    for _ in 0..3 {
        let depth = guest.undo.depth().0;
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |_, g| g.undo.depth().0 == depth - 1);
    }
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            a.wb.sheets.len() == 1 && fill_of(&a.wb, 1, 2).is_none() && shown(&a.wb, 1, 3).is_empty()
        })
    });
}

/// 大文件实测：读取期间的每一帧、选好后的预览、提交、关弹窗各占界面线程多久。
#[test]
#[ignore = "explicit large-workload performance measurement"]
fn perf_another_file_large() {
    use std::time::Instant;
    let env = TestEnv::new("other-file-perf");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    for (rows, cols, ext) in [(100_000u32, 5u32, "xlsx"), (300_000, 5, "xlsx"), (300_000, 5, "csv")] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = app(&ctx);
        let mut other = Workbook::new_blank();
        for (i, sh) in [&mut app.wb.sheets[0], &mut other.sheets[0]].into_iter().enumerate() {
            *sh = Sheet::new("数据");
            sh.set(0, 0, wps_data::text_cell("单号"));
            (1..=cols).for_each(|c| sh.set(0, c, wps_data::text_cell(format!("列{c}"))));
            for r in 1..=rows {
                for c in 0..=cols {
                    let bump = u32::from(i == 1 && c > 0 && r % 100 == 0);
                    let value = Value::Number(f64::from(r + bump));
                    sh.set(r, c, sheetcore::Cell { value, formula: None });
                }
            }
        }
        let path = if ext == "csv" {
            let path = env.root().join("big.csv");
            let mut text = Vec::new();
            let (sh, styles) = (&other.sheets[0], &other.styles);
            sheetcore::csv::export_sheet_csv_writer(sh, styles, other.date_system, &mut text, ',').unwrap();
            std::fs::write(&path, text).unwrap();
            path
        } else {
            save(&env, "big.xlsx", &other)
        };
        app.ribbon_action("ReconcileTables", &ctx);
        let source = app.other_file(FileRequest::Reload(path)).unwrap();
        let asker = app.data_tool_asker();
        pair(&mut app).load(source, asker);
        let wait = |app: &mut SheetApp, done: &dyn Fn(&SheetApp) -> bool| {
            let (start, mut worst) = (Instant::now(), 0f64);
            while !done(app) {
                let t = Instant::now();
                let _ = super::split_tests::frame(app, &ctx, vec![]);
                worst = worst.max(ms(t));
                assert!(start.elapsed().as_secs() < 90, "超时");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            (ms(start), worst)
        };
        let (load, load_frame) =
            wait(&mut app, &|a| !dialog(a).reconcile.as_ref().unwrap().pair.loading());
        let (plan, plan_frame) = wait(&mut app, &ready);
        let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = d.reconcile.as_mut().unwrap();
        panel.mark = true;
        let t = Instant::now();
        app.commit_reconcile(d.document, panel).unwrap();
        let commit = ms(t);
        let t = Instant::now();
        drop(d);
        println!(
            "OTHER_PERF {ext} rows={rows} cols={cols} load={load:.0} frame={load_frame:.1} plan={plan:.0} frame={plan_frame:.1} commit={commit:.0} close={:.1}",
            ms(t)
        );
    }
}

#[test]
fn protected_other_files_ask_in_place_for_reconcile_and_merge() {
    let env = TestEnv::new("other-file-password");
    let mut protected = statement();
    protected.encryption =
        Some(sheetcore::crypto::EncryptionSettings { password: "正确".into(), spin: 1000 });
    let path = save(&env, "加密对账单.xlsx", &protected);
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    let uid = app.doc_uid;

    // 两表核对：取消就不读，说明原因；再选一次，答对后照常可用。
    app.ribbon_action("ReconcileTables", &ctx);
    for password in [None, Some("正确")] {
        let source = app.other_file(FileRequest::Reload(path.clone())).unwrap();
        let asker = app.data_tool_asker();
        pair(&mut app).load(source, asker);
        assert_eq!(app.dialogs.security.file_passwords.reply(uid, password), (path.clone(), false));
        frames_until(&mut app, &ctx, |a| !dialog(a).reconcile.as_ref().unwrap().pair.loading());
        let seen = draw(&mut app, &ctx);
        let refused = seen.iter().any(|t| t.contains("没有输入打开密码"));
        assert_eq!(refused, password.is_none(), "{seen:?}");
    }
    frames_until(&mut app, &ctx, ready);
    assert_eq!(app.wb.sheets.len(), 1, "那个文件的表不能带进来");
    app.dialogs.data.wps_data_dialog = None;

    // 合并多表：同一个标签里答过的不再问，另一个文件单独问。
    let mut second = Workbook::new_blank();
    fill(&mut second.sheets[0], 0, &[&["单号", "客户"], &["9", "壬"]]);
    second.encryption =
        Some(sheetcore::crypto::EncryptionSettings { password: "另一个".into(), spin: 1000 });
    let other = save(&env, "加密分表.xlsx", &second);
    app.ribbon_action("MergeTables", &ctx);
    let sources = vec![app.other_source(path), app.other_source(other.clone())];
    let asker = app.data_tool_asker();
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .unwrap()
        .merge
        .as_mut()
        .unwrap()
        .add_sources(sources, asker);
    assert_eq!(app.dialogs.security.file_passwords.reply(uid, Some("另一个")), (other, false));
    frames_until(&mut app, &ctx, |a| {
        let p = dialog(a).merge.as_ref().unwrap();
        !p.is_loading_or_planning()
            && p.external_file_count() == 2
            && p.preview_result().is_some_and(|r| r.is_ok())
    });
    let rows = dialog(&app)
        .merge
        .as_ref()
        .unwrap()
        .preview_result()
        .unwrap()
        .unwrap()
        .estimated_rows;
    click(&mut app, &ctx, &format!("开始合并（{rows} 行）"));
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    let merged = app.wb.sheets.last().unwrap();
    let has = |text: &str| merged.iter().any(|(_, c)| c.value.display() == text);
    assert!(has("戊") && has("壬"), "两个加密文件的数据都要在");
    assert!(app.wb.encryption.is_none());
}
