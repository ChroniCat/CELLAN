//! 「生成工资条」从功能区按钮到结果落地、撤销重做、保存重开与实时协作的真实路径测试。

use super::payslip::{PayslipOutput, PayslipPanel, PayslipTarget};
use super::split_tests::{click, draw, fill, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Workbook};
use sheetcore::style::{BorderSide, CellStyle};

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn open_payslip(app: &mut SheetApp, ctx: &egui::Context) -> ToolsDialog {
    app.ribbon_action("Payslip", ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    d.payslip.as_mut().unwrap().settle(&app.split_view());
    d
}

fn run_payslip(
    app: &mut SheetApp,
    ctx: &egui::Context,
    edit: impl FnOnce(&mut PayslipPanel),
) -> Result<(), String> {
    let mut d = open_payslip(app, ctx);
    let panel = d.payslip.as_mut().unwrap();
    edit(panel);
    panel.settle(&app.split_view());
    app.start_payslip(panel)?;
    let output = panel.job.take().unwrap().wait()?;
    app.commit_payslip(d.document, output)
        .map_err(|e| e.to_string())
}

fn panel(app: &SheetApp) -> &PayslipPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .payslip
        .as_ref()
        .unwrap()
}

fn panel_mut(app: &mut SheetApp) -> &mut PayslipPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .unwrap()
        .payslip
        .as_mut()
        .unwrap()
}

/// 构造真实财务工资表：含合并大标题、两级合并表头、金额格式、同表公式、合计与签字落款行。
fn seed_payroll_sheet(wb: &mut Workbook) {
    let hdr_style = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([226, 232, 240]),
        halign: 2,
        ..Default::default()
    });
    let money_style = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let sh = &mut wb.sheets[0];
    sh.name = "12月工资".into();
    fill(sh, 0, &[&["2026年12月工资表"]]);
    sh.merges.merge_range(0, 0, 0, 5);
    fill(
        sh,
        1,
        &[
            &["姓名", "部门", "应发项", "", "扣款项", "实发"],
            &["", "", "基本工资", "绩效", "社保", ""],
        ],
    );
    sh.merges.merge_range(1, 0, 2, 0);
    sh.merges.merge_range(1, 1, 2, 1);
    sh.merges.merge_range(1, 2, 1, 3);
    sh.merges.merge_range(1, 5, 2, 5);
    for r in 1..=2 {
        for c in 0..6 {
            sh.set_style(r, c, hdr_style);
        }
    }
    sh.cols.set(0, 90.0);
    sh.cols.set(2, 115.0);
    sh.rows.set(1, 24.0);
    sh.rows.set(3, 25.0);

    let employees = [
        ("张三", "研发", 12000.0, 3000.0, 1500.0),
        ("李四", "市场", 10000.0, 2000.0, 1200.0),
        ("王五", "财务", 11000.0, 2500.0, 1300.0),
        ("赵六", "人事", 9500.0, 1500.0, 1100.0),
    ];
    for (i, (name, dept, base, bonus, social)) in employees.into_iter().enumerate() {
        let r = 3 + i as u32;
        let row1 = r + 1;
        sh.set(r, 0, wps_data::text_cell(name));
        sh.set(r, 1, wps_data::text_cell(dept));
        sh.set(r, 2, Cell { value: Value::Number(base), formula: None });
        sh.set(r, 3, Cell { value: Value::Number(bonus), formula: None });
        sh.set(r, 4, Cell { value: Value::Number(social), formula: None });
        sh.set(
            r,
            5,
            Cell {
                value: Value::Number(base + bonus - social),
                formula: Some(format!("=C{row1}+D{row1}-E{row1}").into()),
            },
        );
        for c in 2..6 {
            sh.set_style(r, c, money_style);
        }
    }
    fill(sh, 7, &[&["合计", "", "42500", "9000", "5100", "46400"]]);
    fill(sh, 8, &[&["制表人：人事部", "", "审核：财务部"]]);
    sh.page.landscape = true;
    sh.page.paper = 9;
}

#[test]
fn payslip_real_clicks_single_undo_and_xlsx_roundtrip_preserve_breaks_and_merges() {
    let env = TestEnv::new("payslip-clicks-roundtrip");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    app.sel = (3, 0);
    app.sel_end = app.sel;

    let undo_before = app.undo.depth().0;
    app.ribbon_action("Payslip", &ctx);
    frames_until(&mut app, &ctx, |a| {
        panel(a).preview_plan().is_some_and(|p| p.record_count() == 4)
    });

    // 通过真实点击勾选标题行与虚线裁剪分隔线，并设置每页 2 条。
    click(&mut app, &ctx, "每条上方添加标题行");
    click(&mut app, &ctx, "添加裁剪分隔线");
    panel_mut(&mut app).records_per_page = 2;
    frames_until(&mut app, &ctx, |a| {
        panel(a).preview_plan().is_some_and(|p| {
            p.request.banner.as_deref() == Some("2026年12月工资表")
                && p.request.cut_line
                && p.request.records_per_page == 2
        })
    });
    let seen = draw(&mut app, &ctx);
    assert!(
        seen.iter().any(|t| t.contains("共 4 条，表头 2 行")),
        "{seen:?}"
    );

    click(&mut app, &ctx, "生成 4 条工资条");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());

    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheets[1].name, "工资条");
    assert_eq!(
        app.undo.depth().0,
        undo_before + 1,
        "工资条生成必须是一步可撤销事务"
    );

    // 每条结构：1 标题 + 2 表头 + 1 数据 = 4 行，间隔 1 行，stride = 5。
    // 4 条记录，每页 2 条 -> 水平分页符在第 10 行前（0 基），总行数 3*5 + 4 = 19。
    let verify_sheet = |wb: &Workbook| {
        let out = &wb.sheets[1];
        assert_eq!(out.name, "工资条");
        assert_eq!(out.value(0, 0).display(), "2026年12月工资表");
        assert_eq!(out.merges.at(0, 0), Some((0, 0, 0, 5)));
        assert_eq!(out.merges.at(1, 0), Some((1, 0, 2, 0)));
        assert_eq!(out.merges.at(1, 2), Some((1, 2, 1, 3)));
        assert_eq!(out.value(3, 0).display(), "张三");
        assert_eq!(out.value(3, 5), Value::Number(13500.0));
        assert!(out.formula_of(3, 5).is_none(), "默认转为数值快照");
        assert_eq!(out.value(8, 0).display(), "李四");
        assert_eq!(out.value(18, 0).display(), "赵六");
        // 间隔行（row 4）带虚线裁剪下边框
        let cut = wb.styles.get(out.style_of(4, 0));
        assert_eq!(cut.border[BorderSide::Bottom.idx()].style, 5);
        // 打印设置与分页符
        assert_eq!(out.page.row_breaks, vec![10]);
        assert!(out.page.landscape);
        assert!(out.page.fit_to_page);
        assert_eq!(out.page.fit_width, 1);
        assert_eq!(out.page.fit_height, 0);
    };
    verify_sheet(&app.wb);

    // 一步撤销彻底移除工资条表，一步重做完整还原。
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    app.do_undo(true);
    assert_eq!(app.wb.sheets.len(), 2);
    verify_sheet(&app.wb);

    // XLSX 保存重开往返校验：分页符、合并多级表头、横幅、裁剪线全部保留。
    let path = env.path("payslip_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded.sheets.len(), 2);
    verify_sheet(&reloaded);
}

#[test]
fn payslip_to_new_workbook_opens_new_tab_without_modifying_source() {
    let _env = TestEnv::new("payslip-new-workbook");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    app.wb.dirty = false;
    let (tabs, uid) = (app.workspace.tabs.len(), app.doc_uid);

    run_payslip(&mut app, &ctx, |p| {
        p.target = PayslipTarget::NewWorkbook;
        p.records_per_page = 2;
    })
    .unwrap();

    assert_eq!(app.workspace.tabs.len(), tabs + 1);
    assert_ne!(app.doc_uid, uid);
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.wb.sheets[0].name, "工资条");
    assert_eq!(app.wb.sheets[0].value(2, 0).display(), "张三");
    assert_eq!(app.wb.sheets[0].page.row_breaks, vec![8]);
    assert!(app.wb.dirty && app.wb.path.is_none());
}

#[test]
fn payslip_per_person_files_real_clicks_stays_open_and_exports_cleanly() {
    let env = TestEnv::new("payslip-per-person");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    app.wb.dirty = false;
    let undo_before = app.undo.depth();

    app.ribbon_action("Payslip", &ctx);
    frames_until(&mut app, &ctx, |a| {
        panel(a).preview_plan().is_some_and(|p| p.record_count() == 4)
    });
    panel_mut(&mut app).folder = Some(env.root().to_owned());
    click(&mut app, &ctx, "按每人拆分独立文件");
    frames_until(&mut app, &ctx, |a| {
        panel(a).target == PayslipTarget::PerPersonFiles
    });
    let seen = draw(&mut app, &ctx);
    assert!(
        seen.iter().any(|t| t.contains("12月工资_张三_工资条.xlsx")),
        "预览区应展示独立文件名：{seen:?}"
    );

    click(&mut app, &ctx, "导出 4 份文件");
    frames_until(&mut app, &ctx, |a| panel(a).stays_open());
    assert!(draw(&mut app, &ctx).iter().any(|t| t == "打开文件夹"));
    // 导出不修改源工作簿
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.undo.depth(), undo_before);
    assert!(!app.wb.dirty);

    let out_dir = env.path("工资条");
    assert!(out_dir.join("12月工资_张三_工资条.xlsx").exists());
    assert!(out_dir.join("12月工资_赵六_工资条.xlsx").exists());
    let wb_zhang = sheetcore::xlsx::load(&out_dir.join("12月工资_张三_工资条.xlsx")).unwrap();
    assert_eq!(wb_zhang.sheets[0].value(2, 0).display(), "张三");
    assert_eq!(wb_zhang.sheets[0].value(2, 5), Value::Number(13500.0));
}

#[test]
fn payslip_files_state_their_password_and_can_be_left_open() {
    let env = TestEnv::new("payslip-file-password");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    app.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("payroll-master"));
    let mut export = |app: &mut SheetApp, name: &str, plain: bool| -> Result<bool, String> {
        let folder = env.path(name);
        std::fs::create_dir_all(&folder).unwrap();
        let mut d = open_payslip(app, &ctx);
        let panel = d.payslip.as_mut().unwrap();
        panel.target = PayslipTarget::PerPersonFiles;
        panel.folder = Some(folder);
        panel.plaintext_files = plain;
        panel.settle(&app.split_view());
        app.start_payslip(panel)?;
        let PayslipOutput::Files { folder, .. } = panel.job.take().unwrap().wait()? else {
            panic!("files expected")
        };
        let file = std::fs::read_dir(folder).unwrap().next().unwrap().unwrap().path();
        Ok(sheetcore::crypto::needs_password(&file))
    };
    assert_eq!(export(&mut app, "sealed", false), Ok(true));
    assert_eq!(export(&mut app, "open", true), Ok(false));
    assert!(app.wb.has_open_password(), "the workbook itself keeps its password");

    app.wb.encryption = None;
    app.wb.host_has_open_password = true;
    assert!(export(&mut app, "guest", false).unwrap_err().contains("明文"));
    assert_eq!(export(&mut app, "guest-ok", true), Ok(false));
}

#[test]
fn payslip_rejects_protected_workbook_and_foreign_doc_without_side_effects() {
    let _env = TestEnv::new("payslip-reject");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    app.wb.dirty = false;
    let state = |a: &SheetApp| (a.wb.sheets.len(), a.undo.depth(), a.wb.dirty, a.wb.styles.len());
    let before = state(&app);

    // 1) 文档切换后拒绝提交
    let mut d = open_payslip(&mut app, &ctx);
    let p = d.payslip.as_mut().unwrap();
    app.start_payslip(p).unwrap();
    let output = p.job.take().unwrap().wait().unwrap();
    assert!(app.commit_payslip(d.document + 1, output).is_err());
    assert_eq!(state(&app), before);

    // 2) 关掉弹窗自动取消，不留副作用
    let mut d = open_payslip(&mut app, &ctx);
    app.start_payslip(d.payslip.as_mut().unwrap()).unwrap();
    drop(d);
    let _ = draw(&mut app, &ctx);
    assert_eq!(state(&app), before);

    // 3) 工作簿结构受保护时拒绝写入本工作簿，但仍允许输出到新工作簿
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection::new_with_password(
        "secret", true, false,
    ));
    let mut d = open_payslip(&mut app, &ctx);
    let p = d.payslip.as_mut().unwrap();
    assert!(!app.start_payslip(p).unwrap_err().is_empty());
    assert!(p.job.is_none());
    assert_eq!(state(&app), before);

    p.target = PayslipTarget::NewWorkbook;
    app.start_payslip(p).unwrap();
    assert!(p.job.take().unwrap().wait().is_ok());
}

#[test]
fn payslip_collab_room_syncs_new_sheet_and_undoes_and_checks_cell_limit() {
    let env = TestEnv::new("payslip-collab");
    let ctx = egui::Context::default();

    // 1) 超大工资条在房间内提前阻断，提示改用新工作簿或独立文件
    {
        let mut big = new_app(&ctx);
        fill(&mut big.wb.sheets[0], 0, &[&["姓名", "项1", "项2", "项3", "项4", "项5", "项6", "项7", "项8", "项9"]]);
        for r in 1..=12_000u32 {
            big.wb.sheets[0].set(r, 0, wps_data::text_cell(format!("员工{r}")));
            big.wb.sheets[0].set(r, 1, Cell { value: Value::Number(f64::from(r)), formula: None });
        }
        let mut d = open_payslip(&mut big, &ctx);
        let p = d.payslip.as_mut().unwrap();
        let room_view = SplitView {
            room: true,
            ..big.split_view()
        };
        let err = p.start(&room_view).unwrap_err();
        assert!(err.contains("200000") && err.contains("独立文件"), "{err}");
    }

    // 2) 真实双端 TCP 协作：主持人生成工资条，访客同步收到工作表，一步撤销双端一致移除。
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        a.wb.sheets[0].set_style(0, 0, 0);
        seed_payroll_sheet(&mut a.wb);
        a.sel = (3, 0);
        a.sel_end = a.sel;
    }
    run_payslip(&mut host, &ctx, |p| {
        p.cut_line = true;
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });
    assert_eq!(guest.wb.sheets[1].name, "工资条");
    assert_eq!(guest.wb.sheets[1].value(2, 0).display(), "张三");
    assert_eq!(guest.wb.sheets[1].value(2, 5), Value::Number(13500.0));
    assert_eq!(guest.wb.sheets[1].merges.at(0, 2), Some((0, 2, 0, 3)));

    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 1 && g.wb.sheets.len() == 1
    });
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });
}

#[test]
fn payslip_idle_frames_and_hidden_row_revisions_invalidate_preview_cleanly() {
    let _env = TestEnv::new("payslip-cache-hidden");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["姓名", "实发"],
            &["张三", "8000"],
            &["李四", "9000"],
            &["王五", "10000"],
        ],
    );
    let mut d = open_payslip(&mut app, &ctx);
    let initial_work = d.payslip.as_ref().unwrap().work_counts();
    assert_eq!(initial_work, (1, 1));
    app.dialogs.data.wps_data_dialog = Some(d);
    for _ in 0..25 {
        let _ = draw(&mut app, &ctx);
    }
    d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.payslip.as_mut().unwrap();
    assert_eq!(p.work_counts(), initial_work, "无改动帧不得重复扫描表头或预览");

    // 启用仅处理可见行，筛选隐藏与手动隐藏都必须立即刷新缓存。
    p.visible_only = true;
    p.settle(&app.split_view());
    assert_eq!(p.preview_plan().unwrap().record_count(), 3);

    let w1 = p.work_counts();
    app.wb.sheet_mut(0).hidden_rows.insert(2);
    p.settle(&app.split_view());
    assert!(p.work_counts().0 > w1.0 && p.work_counts().1 > w1.1);
    assert_eq!(p.preview_plan().unwrap().record_count(), 2);

    let w2 = p.work_counts();
    app.wb.sheet_mut(0).hidden_rows_user.insert(3);
    p.settle(&app.split_view());
    assert!(p.work_counts().0 > w2.0 && p.work_counts().1 > w2.1);
    assert_eq!(p.preview_plan().unwrap().record_count(), 1);
}

#[test]
fn payslip_background_commit_preserves_concurrent_live_styles_and_remaps_new_styles() {
    let _env = TestEnv::new("payslip-concurrent-styles");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_payroll_sheet(&mut app.wb);
    let mut d = open_payslip(&mut app, &ctx);
    let p = d.payslip.as_mut().unwrap();
    p.include_banner = true;
    p.cut_line = true;
    p.settle(&app.split_view());
    app.start_payslip(p).unwrap();

    // 在后台任务运行期间，向主工作簿写入并发新样式，提交时既不得覆盖也不得串号。
    let concurrent_sid = app.wb.styles.intern(CellStyle {
        fill: Some([17, 34, 51]),
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 0, concurrent_sid);

    let output = p.job.take().unwrap().wait().unwrap();
    app.commit_payslip(d.document, output).unwrap();
    assert_eq!(app.wb.styles.get(concurrent_sid).fill, Some([17, 34, 51]));
    assert_eq!(app.wb.sheet(0).style_of(0, 0), concurrent_sid);
    let out = &app.wb.sheets[1];
    assert!(app.wb.styles.get(out.style_of(0, 0)).bold);
    assert_eq!(
        app.wb.styles.get(out.style_of(4, 0)).border[BorderSide::Bottom.idx()].style,
        5
    );
}

#[test]
fn payslip_snapshot_click_authorizes_one_exact_omitted_amount_column_only() {
    use crate::test_env::FixtureSheets;
    let env = TestEnv::new("m3-payslip-warning");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    let sh = app.wb.fixture_sheet_mut(0);
    sh.name = "Source".into();
    fill(sh, 0, &[
        &["姓名", "Flag1", "Flag2", "Part1", "Part2", "Extra", "Net"],
        &["A", "1", "1", "10", "20", "500"],
    ]);
    sh.set(1, 6, Cell {
        value: Value::Number(30.), formula: Some("=SUMIF(B2:C2,1,D2)".into()),
    });
    app.sel = (1, 0);
    app.sel_end = app.sel;
    let mut d = open_payslip(&mut app, &ctx);
    let p = d.payslip.as_mut().unwrap();
    p.include_banner = false;
    p.keep_formulas = true;
    p.excluded_cols.insert(4);
    p.settle(&app.split_view());
    assert_eq!(p.preview_plan().unwrap().record_count(), 1);
    app.dialogs.data.wps_data_dialog = Some(d);
    let history = app.undo.depth();
    click(&mut app, &ctx, "生成 1 条工资条");
    let notice = draw(&mut app, &ctx);
    for needle in ["Source!G2", "SUMIF", "无法保留的引用 E2"] {
        assert!(notice.iter().any(|s| s.contains(needle)), "{needle}: {notice:?}");
    }
    assert!(panel(&app).job.is_none());
    // Simulate an output setting that changed after preview; the real second click
    // must not authorize this different job, even with the same source formula.
    panel_mut(&mut app).sheet_name = "改名工资条".into();
    click(&mut app, &ctx, "按值继续");
    assert!(panel(&app).job.is_none());
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheets.len(), 1);
    click(&mut app, &ctx, "生成 1 条工资条");
    click(&mut app, &ctx, "按值继续");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.undo.depth().0, history.0 + 1);
    let verify = |w: &Workbook| {
        assert_eq!(w.sheet(1).name, "改名工资条");
        assert_eq!(w.sheet(1).value(1, 4), Value::Number(500.));
        assert_eq!(w.sheet(1).value(1, 5), Value::Number(30.));
        assert!(w.sheet(1).formula_of(1, 5).is_none());
    };
    verify(&app.wb);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(app.apply_undo(true));
    verify(&app.wb);
}
