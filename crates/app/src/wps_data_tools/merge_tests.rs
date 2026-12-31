//! 「合并多表」从功能区按钮到后台预览、事务提交、协作同步与保存重开的真实路径回归。

use super::merge::{MergePanel, OpenTabBook};
use super::split_tests::{click, draw, fill, find_label_bounds, frames_until, render_at};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::merge_tables::{AggregateFunc, HeaderMode, MergeMode, MergeTarget};
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn open_merge(app: &mut SheetApp, ctx: &egui::Context) -> ToolsDialog {
    app.ribbon_action("MergeTables", ctx);
    let mut d = app
        .dialogs
        .data
        .wps_data_dialog
        .take()
        .expect(&app.status);
    d.merge.as_mut().unwrap().settle(&app.split_view());
    d
}

/// 打开「合并多表」弹窗、调整选项、等待预览、后台执行并提交，与真实用户点击走同一条路。
pub(super) fn run_merge(
    app: &mut SheetApp,
    ctx: &egui::Context,
    edit: impl FnOnce(&mut MergePanel, &SheetApp),
) -> Result<(), String> {
    let mut d = open_merge(app, ctx);
    {
        let panel = d.merge.as_mut().unwrap();
        edit(panel, app);
        panel.settle(&app.split_view());
    }
    let panel = d.merge.as_mut().unwrap();
    app.start_merge(panel)?;
    let output = panel.wait_exec()?;
    app.commit_merge(d.document, output)
        .map_err(|e| e.to_string())
}

fn panel(app: &SheetApp) -> &MergePanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .merge
        .as_ref()
        .unwrap()
}

fn names(wb: &Workbook) -> Vec<&str> {
    wb.sheets.iter().map(|s| s.name.as_str()).collect()
}

fn save(env: &TestEnv, name: &str, wb: &Workbook) -> PathBuf {
    let path = env.path(name);
    sheetcore::xlsx::save_atomic(&path, wb).unwrap();
    path
}

#[test]
fn merge_aggregate_uses_available_height_for_options_preview_and_footer() {
    let _env = TestEnv::new("merge-aggregate-available-height");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    crate::install_fonts(&ctx);
    app.wb.sheets.push(Sheet::new("二月"));
    for sheet in &mut app.wb.sheets {
        fill(sheet, 0, &[&["部门", "金额", "数量"], &["销售", "150", "3"], &["采购", "240", "8"]]);
    }
    let mut d = open_merge(&mut app, &ctx);
    let panel = d.merge.as_mut().unwrap();
    panel.options.mode = MergeMode::AggregateByKey;
    panel.settle(&app.split_view());
    app.dialogs.data.wps_data_dialog = Some(d);
    let before = (app.undo.depth(), app.wb.dirty);
    for (w, h) in [(1600.0, 1000.0), (853.0, 480.0), (1600.0, 1000.0)] {
        let output = render_at(&mut app, &ctx, w, h);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        for label in ["数据来源", "分组列", "结果表名", "合并预览", "取消"] {
            if h < 1000.0 && label != "取消" {
                continue;
            }
            let (r, clip) = output.shapes.iter()
                .find_map(|s| find_label_bounds(&s.shape, label).map(|r| (r, s.clip_rect)))
                .unwrap_or_else(|| panic!("{w}x{h} missing {label}"));
            assert!(clip.contains_rect(r) && screen.contains_rect(r), "{w}x{h} {label} {r:?} {clip:?}");
        }
        assert_eq!((app.undo.depth(), app.wb.dirty), before);
    }
}

#[test]
fn merge_by_header_real_clicks_single_undo_redo_and_xlsx_roundtrip() {
    let env = TestEnv::new("merge-real-clicks-undo-roundtrip");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    // 表 1：带大标题行、日期格式、底部合计行与图片公式
    let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    app.wb.sheets[0].name = "一月".into();
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["2024年华东区销售报表"],
            &["单号", "金额", "日期", "照片"],
            &["INV-01", "120", "45001", ""],
            &["合计", "120", "", ""],
        ],
    );
    app.wb.sheets[0].merges.merge_range(0, 0, 0, 3);
    app.wb.sheets[0].set_style(2, 2, date_sid);
    app.wb.sheets[0].set(
        2,
        3,
        Cell {
            value: Value::text("凭证"),
            formula: Some("_xlfn.DISPIMG(A3,1)".into()),
        },
    );
    let img = sheetcore::cell_images::CellImage {
        data: std::sync::Arc::new(vec![1, 2, 3, 4, 5]),
        ext: "png".into(),
        alt: "凭证".into(),
        width: 4,
        height: 4,
    };
    app.wb.cell_images.insert("INV-01".into(), img.clone());

    // 表 2：列序调换且有小计行
    let mut s2 = Sheet::new("二月");
    fill(
        &mut s2,
        0,
        &[
            &["金额", "单号", "日期"],
            &["280", "INV-02", "45002"],
            &["小计", "", ""],
        ],
    );
    s2.set_style(1, 2, date_sid);
    app.wb.sheets.push(s2);

    let undo_before = app.undo.depth().0;
    app.ribbon_action("MergeTables", &ctx);
    frames_until(&mut app, &ctx, |a| {
        panel(a)
            .preview_result()
            .is_some_and(|r| r.is_ok_and(|p| p.estimated_rows == 2))
    });
    let texts = draw(&mut app, &ctx);
    assert!(
        texts.iter().any(|t| t.contains("共 2 张源表") && t.contains("2 行")),
        "{texts:?}"
    );

    // 真实点击底部确认按钮，后台合并并自动关闭弹窗
    click(&mut app, &ctx, "开始合并（2 行）");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());

    assert_eq!(names(&app.wb), ["一月", "二月", "合并总表"]);
    let merged = &app.wb.sheets[2];
    assert_eq!(merged.value(0, 0).display(), "来源工作簿");
    assert_eq!(merged.value(0, 1).display(), "来源工作表");
    assert_eq!(merged.value(1, 2).display(), "INV-01");
    assert_eq!(merged.value(1, 3), Value::Number(120.0));
    assert_eq!(
        sheetcore::style::format_cell_display(merged, &app.wb.styles, app.wb.date_system, 1, 4),
        "2023-03-16"
    );
    assert_eq!(
        merged.formula_of(1, 5),
        Some("_xlfn.DISPIMG(\"INV-01\",1)")
    );
    assert_eq!(merged.value(2, 1).display(), "二月");
    assert_eq!(merged.value(2, 2).display(), "INV-02");
    assert_eq!(merged.value(2, 3), Value::Number(280.0));
    assert_eq!(app.undo.depth().0, undo_before + 1, "单步撤销");

    // XLSX 保存重开闭环校验
    let saved = save(&env, "merged_roundtrip.xlsx", &app.wb);
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(names(&reopened), ["一月", "二月", "合并总表"]);
    assert_eq!(reopened.sheets[2].value(1, 3), Value::Number(120.0));
    assert_eq!(reopened.sheets[2].value(2, 3), Value::Number(280.0));
    assert_eq!(
        sheetcore::style::format_cell_display(
            &reopened.sheets[2],
            &reopened.styles,
            reopened.date_system,
            1,
            4
        ),
        "2023-03-16"
    );
    assert_eq!(reopened.cell_images.get("INV-01"), Some(&img));

    // 单步撤销与重做
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(names(&app.wb), ["一月", "二月"]);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(names(&app.wb), ["一月", "二月", "合并总表"]);
}

#[test]
fn merge_combine_as_sheets_single_undo_concurrent_styles_and_new_workbook_output() {
    let env = TestEnv::new("merge-combine-sheets-and-new-wb");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "总表".into();
    fill(&mut app.wb.sheets[0], 0, &[&["项", "值"], &["A", "1"]]);

    // 准备 2 个外部工作簿（含 1904 日期、合并单元格和样式）
    let mut ext1 = Workbook::new_blank();
    ext1.date_system = DateSystem::D1904;
    let ext_date = ext1.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        fill: Some([230, 244, 255]),
        ..Default::default()
    });
    ext1.sheets[0].name = "一季度".into();
    fill(&mut ext1.sheets[0], 0, &[&["日期", "额"], &["43539", "10"]]);
    ext1.sheets[0].set_style(1, 0, ext_date);
    ext1.sheets[0].merges.merge_range(2, 0, 2, 1);
    let p1 = save(&env, "华东.xlsx", &ext1);

    let mut ext2 = Workbook::new_blank();
    ext2.sheets[0].name = "二季度".into();
    fill(&mut ext2.sheets[0], 0, &[&["日期", "额"], &["45002", "20"]]);
    let p2 = save(&env, "华南.xlsx", &ext2);

    // 1. 合为多工作表写入当前工作簿，同时在后台执行期间并发写入新样式，验证单步撤销与样式不覆盖
    let undo_before = app.undo.depth().0;
    let mut d = open_merge(&mut app, &ctx);
    let sources = vec![app.other_source(p1.clone()), app.other_source(p2.clone())];
    {
        let p = d.merge.as_mut().unwrap();
        p.selected_current.clear();
        p.options.mode = MergeMode::CombineAsSheets;
        p.options.sheet_name_prefix = true;
        p.add_sources(sources, app.data_tool_asker());
        p.settle(&app.split_view());
    }
    let p = d.merge.as_mut().unwrap();
    app.start_merge(p).unwrap();
    // 模拟后台运行期间主线程新增样式
    let live_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([11, 22, 33]),
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 0, live_sid);
    let output = p.wait_exec().unwrap();
    app.commit_merge(d.document, output).unwrap();

    assert_eq!(names(&app.wb), ["总表", "华东-一季度", "华南-二季度"]);
    assert_eq!(app.wb.sheets[1].value(1, 0), Value::Number(45001.0), "1904 日期自动换算为 1900");
    assert_eq!(app.wb.sheets[1].merges.len(), 1);
    assert_eq!(app.wb.styles.get(live_sid).fill, Some([11, 22, 33]), "并发新增样式不被覆盖");
    assert_eq!(app.undo.depth().0, undo_before + 1, "多表合入单步撤销");
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(names(&app.wb), ["总表"]);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(names(&app.wb), ["总表", "华东-一季度", "华南-二季度"]);

    // 2. 输出到新工作簿标签页，原工作簿保持不变
    let (tabs_before, uid_before, sheets_before) =
        (app.workspace.tabs.len(), app.doc_uid, app.wb.sheets.len());
    run_merge(&mut app, &ctx, |p, a| {
        p.selected_current.clear();
        p.options.mode = MergeMode::CombineAsSheets;
        p.options.target = MergeTarget::NewWorkbook;
        p.options.sheet_name_prefix = true;
        p.add_sources(
            vec![a.other_source(p1.clone()), a.other_source(p2.clone())],
            a.data_tool_asker(),
        );
    })
    .unwrap();
    assert_eq!(app.workspace.tabs.len(), tabs_before + 1);
    assert_ne!(app.doc_uid, uid_before);
    assert_eq!(names(&app.wb), ["华东-一季度", "华南-二季度"]);
    assert!(app.wb.dirty && app.wb.path.is_none());
    app.switch_tab(0);
    assert_eq!(app.wb.sheets.len(), sheets_before, "原工作簿未被修改");
}

#[test]
fn merge_folder_scan_skips_temp_reports_corrupt_and_reuses_open_tab_unsaved_snapshot() {
    let env = TestEnv::new("merge-folder-open-tab-reuse");
    let ctx = egui::Context::default();
    let folder = env.path("月度台账");
    std::fs::create_dir(&folder).unwrap();

    // 磁盘上原始金额为 100，另含一张待取消勾选的「草稿」表
    let mut disk_wb = Workbook::new_blank();
    disk_wb.sheets[0].name = "华东".into();
    disk_wb.sheets[0].set(0, 0, wps_data::text_cell("编号"));
    disk_wb.sheets[0].set(0, 1, wps_data::text_cell("金额"));
    disk_wb.sheets[0].set(1, 0, wps_data::text_cell("001"));
    disk_wb.sheets[0].set(1, 1, Cell { value: Value::Number(100.0), formula: None });
    let mut draft = Sheet::new("草稿");
    draft.set(0, 0, wps_data::text_cell("编号"));
    draft.set(0, 1, wps_data::text_cell("金额"));
    draft.set(1, 0, wps_data::text_cell("999"));
    draft.set(1, 1, Cell { value: Value::Number(9999.0), formula: None });
    disk_wb.sheets.push(draft);
    let open_path = folder.join("华东.xlsx");
    sheetcore::xlsx::save_atomic(&open_path, &disk_wb).unwrap();

    // CSV（含前导零编码）+ 临时锁文件 + 损坏文件
    std::fs::write(folder.join("华南.csv"), "编号,金额\n001,50\n002,80\n").unwrap();
    std::fs::write(folder.join("~$华东.xlsx"), b"lock").unwrap();
    std::fs::write(folder.join("损坏.xlsx"), b"not-a-valid-zip").unwrap();

    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "汇总主表".into();
    // 在新标签页打开「华东.xlsx」，修改金额为 250 但不保存，再切回标签 0
    let mut live_wb = sheetcore::xlsx::load(&open_path).unwrap();
    live_wb.path = Some(open_path.clone());
    crate::structural_ops::StructuralOpsHost::open_transferred_workbook_in_new_tab(
        &mut *app, live_wb,
    );
    app.wb.path = Some(open_path.clone());
    app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(250.0), formula: None });
    app.switch_tab(0);
    assert_eq!(app.wb.sheets[0].name, "汇总主表");

    let mut d = open_merge(&mut app, &ctx);
    let open_tabs: Vec<OpenTabBook> = app.collect_open_tab_books();
    {
        let p = d.merge.as_mut().unwrap();
        p.selected_current.clear();
        p.options.mode = MergeMode::AggregateByKey;
        p.options.agg_default_func = AggregateFunc::Sum;
        p.options.include_grand_total = true;
        p.add_folder(
            folder.clone(),
            open_tabs,
            app.wb.path.clone(),
            app.data_tool_asker(),
        );
        p.settle(&app.split_view());
        assert_eq!(p.external_file_count(), 2, "读入 2 个有效文件（跳过 ~$ 与损坏文件）");
        assert!(
            p.file_warnings().iter().any(|w| w.contains("损坏.xlsx")),
            "损坏文件必须显式报告告警，不得静默丢弃：{:?}",
            p.file_warnings()
        );
        // 取消勾选「华东.xlsx」里的「草稿」表
        p.set_external_sheet_enabled("华东.xlsx", "草稿", false);
        p.settle(&app.split_view());
    }
    let p = d.merge.as_mut().unwrap();
    app.start_merge(p).unwrap();
    let output = p.wait_exec().unwrap();
    app.commit_merge(d.document, output).unwrap();

    let summary = app.wb.sheets.last().unwrap();
    assert_eq!(summary.name, "合并汇总");
    // 001 的金额应为未保存的 250 + CSV 的 50 = 300（而不是磁盘旧值 100 + 50 = 150）！
    assert_eq!(summary.value(1, 0), Value::text("001"), "前导零保持文本");
    assert_eq!(summary.value(1, 1), Value::Number(300.0), "必须复用已打开标签页未保存修改");
    assert_eq!(summary.value(2, 0), Value::text("002"));
    assert_eq!(summary.value(2, 1), Value::Number(80.0));
    assert_eq!(summary.value(3, 0).display(), "总计");
    assert_eq!(summary.value(3, 1), Value::Number(380.0));
}

#[test]
fn merge_rejects_protected_workbook_stale_document_and_idle_frames_do_not_rescan() {
    let _env = TestEnv::new("merge-guards-and-idle");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["列A", "列B"], &["x", "1"]]);
    let mut s2 = Sheet::new("Sheet2");
    fill(&mut s2, 0, &[&["列A", "列B"], &["y", "2"]]);
    app.wb.sheets.push(s2);

    // 1. 闲置多帧不重复触发后台预览
    let mut d = open_merge(&mut app, &ctx);
    let runs = d.merge.as_ref().unwrap().preview_runs();
    assert_eq!(runs, 1);
    app.dialogs.data.wps_data_dialog = Some(d);
    for _ in 0..20 {
        let _ = draw(&mut app, &ctx);
    }
    d = app.dialogs.data.wps_data_dialog.take().unwrap();
    assert_eq!(d.merge.as_ref().unwrap().preview_runs(), runs, "无改动不重复预览");

    // 2. 切文档后，旧文档的合并输出被拒绝且零副作用
    let (depth_before, sheets_before) = (app.undo.depth(), app.wb.sheets.len());
    let p = d.merge.as_mut().unwrap();
    app.start_merge(p).unwrap();
    let output = p.wait_exec().unwrap();
    assert!(app.commit_merge(d.document + 1, output).is_err());
    assert_eq!((app.undo.depth(), app.wb.sheets.len()), (depth_before, sheets_before));

    // 3. 工作簿结构受保护时拒绝往当前工作簿合并（但不阻止输出到新工作簿）
    app.wb.protection = Some(
        sheetcore::protection::WorkbookProtection::new_with_password("sec", true, false),
    );
    let mut d2 = open_merge(&mut app, &ctx);
    let p2 = d2.merge.as_mut().unwrap();
    assert!(app.start_merge(p2).is_err(), "受保护工作簿应拒绝追加结果表");
    assert!(!p2.has_exec_job());
    assert_eq!((app.undo.depth(), app.wb.sheets.len()), (depth_before, sheets_before));

    // 切换到新工作簿目标时允许执行
    p2.options.target = MergeTarget::NewWorkbook;
    p2.settle(&app.split_view());
    app.start_merge(p2).unwrap();
    assert!(p2.wait_exec().is_ok());
}

#[test]
fn merge_real_tcp_collab_syncs_to_peer_and_undoes_atomically() {
    let env = TestEnv::new("merge-real-tcp-collab");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        a.wb.sheets.truncate(1);
        a.wb.sheets[0] = Sheet::new("一月");
        fill(&mut a.wb.sheets[0], 0, &[&["部门", "金额"], &["市场", "100"]]);
        let mut s2 = Sheet::new("二月");
        fill(&mut s2, 0, &[&["部门", "金额"], &["研发", "200"]]);
        a.wb.sheets.push(s2);
        a.wb.dirty = false;
    }

    // 访客端在房间内执行按列位置合并
    run_merge(&mut guest, &ctx, |p, _| {
        p.options.mode = MergeMode::ByColumnPosition;
        p.options.header_mode = HeaderMode::Auto;
        p.options.include_source_cols = false;
    })
    .unwrap();

    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 3
            && g.wb.sheets.len() == 3
            && g.doc.collab.outbox.pending_ops() == 0
    });
    assert_eq!(host.wb.sheets[2].name, "合并总表");
    assert_eq!(host.wb.sheets[2].value(1, 0).display(), "市场");
    assert_eq!(host.wb.sheets[2].value(1, 1), Value::Number(100.0));
    assert_eq!(host.wb.sheets[2].value(2, 0).display(), "研发");
    assert_eq!(host.wb.sheets[2].value(2, 1), Value::Number(200.0));

    // 访客端单步撤销同步到主持人端
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });
}

#[test]
fn merge_in_collab_room_blocks_exceeding_sheet_limit_before_sending() {
    let _env = TestEnv::new("merge-room-limit");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    for i in 1..260 {
        let mut sh = Sheet::new(format!("T{i}"));
        sh.set(0, 0, wps_data::text_cell("值"));
        app.wb.sheets.push(sh);
    }
    let mut d = open_merge(&mut app, &ctx);
    let p = d.merge.as_mut().unwrap();
    p.options.mode = MergeMode::CombineAsSheets;
    let room_view = SplitView {
        room: true,
        ..app.split_view()
    };
    p.settle(&room_view);
    let err = p.start(&room_view, "当前").unwrap_err();
    assert!(err.contains("256") && err.contains("新工作簿"), "{err}");

    p.options.target = MergeTarget::NewWorkbook;
    p.settle(&room_view);
    p.start(&room_view, "当前").unwrap();
    assert!(p.wait_exec().is_ok());
}

#[test]
fn merge_new_workbook_preserves_host_has_open_password_and_encryption() {
    let _env = TestEnv::new("merge-m3-password-propagation");
    let ctx = egui::Context::default();

    // 1. 协作受邀者（host_has_open_password == true）合并到新建工作簿 -> 新标签保留 host_has_open_password
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["列A", "列B"], &["甲", "10"]]);
    app.wb.host_has_open_password = true;
    run_merge(&mut app, &ctx, |p, _| {
        p.options.target = MergeTarget::NewWorkbook;
    })
    .unwrap();
    assert!(
        app.wb.host_has_open_password,
        "合并到新建工作簿必须保留 host_has_open_password，避免保存时绕过设密提醒"
    );
    assert!(!app.wb.has_open_password());

    // 2. 本地加密工作簿合并到新建工作簿 -> 新标签继承打开密码
    let mut enc_app = new_app(&ctx);
    fill(&mut enc_app.wb.sheets[0], 0, &[&["列A", "列B"], &["乙", "20"]]);
    enc_app.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("merge-secret"));
    run_merge(&mut enc_app, &ctx, |p, _| {
        p.options.target = MergeTarget::NewWorkbook;
    })
    .unwrap();
    assert_eq!(
        enc_app.wb.encryption.as_ref().map(|e| e.password.as_str()),
        Some("merge-secret")
    );
}

#[test]
fn merge_stop_while_waiting_for_file_password_unblocks_immediately() {
    let env = TestEnv::new("merge-m7-stop-password");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let enc_path = env.path("locked_merge.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, wps_data::text_cell("机密"));
    wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("mergepw"));
    sheetcore::xlsx::save_atomic(&enc_path, &wb).unwrap();

    app.ribbon_action("MergeTables", &ctx);
    let asker = app.data_tool_asker();
    let src = app.other_source(enc_path);
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .unwrap()
        .merge
        .as_mut()
        .unwrap()
        .add_sources(vec![src], asker);

    // 等待后台读取线程弹出密码询问
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !app.dialogs.security.file_passwords.asking(app.doc_uid) {
        assert!(std::time::Instant::now() < deadline, "后台读取应当请求打开密码");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        app.dialogs
            .data
            .wps_data_dialog
            .as_ref()
            .unwrap()
            .has_uncancelled_external_reader()
    );

    // 点击停止读取：has_uncancelled_external_reader 立即转 false，file_password_ui 裁剪待答请求，后台线程立刻退出
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .merge
        .as_ref()
        .unwrap()
        .cancel_loading_for_test();
    assert!(
        !app.dialogs
            .data
            .wps_data_dialog
            .as_ref()
            .unwrap()
            .has_uncancelled_external_reader()
    );

    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app
        .dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .merge
        .as_ref()
        .unwrap()
        .is_loading_for_test()
    {
        assert!(
            std::time::Instant::now() < stop_deadline,
            "等待密码期间点击停止读取发生死挂"
        );
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.file_password_ui(ctx);
            app.show_wps_data_tools(ctx);
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.dialogs.security.file_passwords.asking(app.doc_uid));
}

#[path = "merge13_tests.rs"]
mod merge13_tests;
