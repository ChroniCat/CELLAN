//! 「批量管理工作表」与「按工作表拆分工作簿」应用层真实路径测试：
//! 覆盖全部批处理模式、单步撤销/重做、工作簿结构保护拒绝无副作用、
//! 后台独立 `.xlsx` 导出、超链接目录、Headless UI 交互及 TCP 协作房间同步。

use super::manage::{ManagePanel, ManageTab, RenameKind, StructureAction};
use super::split_tests::{click, draw, find_label_bounds, render_at};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Sheet, SheetVisibility, Value, Workbook};
use sheetcore::protection::WorkbookProtection;
use sheetcore::sheet_manage::{ExportContentMode, SortOrder};
use sheetcore::style::CellStyle;

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn seed_sheets(wb: &mut Workbook, names: &[&str]) {
    wb.sheets.clear();
    for name in names {
        wb.sheets.push(Sheet::new(*name));
    }
    wb.dirty = false;
}

fn sheet_names(wb: &Workbook) -> Vec<String> {
    wb.sheets.iter().map(|s| s.name.clone()).collect()
}

fn all_identities(wb: &Workbook) -> std::collections::HashSet<u64> {
    wb.sheets.iter().map(|s| s.identity).collect()
}

/// 打开「批量管理工作表」弹窗、调整选项并经宿主统一入口提交。
fn run_manage(
    app: &mut SheetApp,
    ctx: &egui::Context,
    edit: impl FnOnce(&mut ManagePanel),
) -> Result<(), String> {
    app.ribbon_action("ManageWorksheets", ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = d.manage.as_mut().expect("ManageWorksheets should open ManagePanel");
    edit(panel);
    app.commit_manage(d.document, panel)
        .map_err(|e| e.to_string())
}

#[test]
fn manage_batch_rename_modes_single_undo_redo_and_xlsx_roundtrip() {
    let env = TestEnv::new("manage-batch-rename");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["台账01", "台账02", "明细", "空表"]);

    // 跨表公式引用台账02，用于验证链式改名后公式同步追踪且撤销完整还原
    app.wb.sheets[2].set(
        0,
        0,
        Cell {
            value: Value::Number(42.0),
            formula: Some("=台账02!A1".into()),
        },
    );
    app.wb.sheets[1].set(
        0,
        0,
        Cell {
            value: Value::Number(42.0),
            formula: None,
        },
    );

    // 1. 编号命名（制造 台账01->台账02, 台账02->台账03 链式碰撞）
    let pair = [app.wb.sheets[0].identity, app.wb.sheets[1].identity];
    let undo_before = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Rename;
        p.selected = pair.into_iter().collect();
        p.rename_kind = RenameKind::Numbered;
        p.num_prefix = "台账".into();
        p.num_start = 2;
        p.num_pad = 2;
    })
    .unwrap();
    assert_eq!(sheet_names(&app.wb), vec!["台账02", "台账03", "明细", "空表"]);
    assert!(
        matches!(
            app.wb.sheets[2].formula_of(0, 0),
            Some("=台账03!A1") | Some("='台账03'!A1")
        ),
        "unexpected formula: {:?}",
        app.wb.sheets[2].formula_of(0, 0)
    );
    assert_eq!(app.undo.depth().0, undo_before + 1, "批量重命名须为单步撤销");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(sheet_names(&app.wb), vec!["台账01", "台账02", "明细", "空表"]);
    assert!(
        matches!(
            app.wb.sheets[2].formula_of(0, 0),
            Some("=台账02!A1") | Some("='台账02'!A1")
        ),
        "unexpected formula after undo: {:?}",
        app.wb.sheets[2].formula_of(0, 0)
    );

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(sheet_names(&app.wb), vec!["台账02", "台账03", "明细", "空表"]);

    // 2. 按单元格内容命名（日期格式经 format_cell_display + 非法字符清洗 + 空白保留原名）
    let date_sid = app.wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    app.wb.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(46023.0), // 2026-01-01
            formula: None,
        },
    );
    app.wb.sheets[0].set_style(0, 1, date_sid);
    app.wb.sheets[1].set(0, 1, wps_data::text_cell("Q1/销售:表?"));
    app.wb.sheets[2].set(0, 1, wps_data::text_cell("华东核算"));
    // sheets[3] B1 为空 -> 保留原名 "空表"

    let all = all_identities(&app.wb);
    let undo_before = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Rename;
        p.selected = all;
        p.rename_kind = RenameKind::FromCell;
        p.cell_ref = "B1".into();
    })
    .unwrap();
    assert_eq!(
        sheet_names(&app.wb),
        vec!["2026-01-01", "Q1_销售_表_", "华东核算", "空表"]
    );
    assert_eq!(app.undo.depth().0, undo_before + 1);

    // 3. 查找替换（不区分大小写）
    let all = all_identities(&app.wb);
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Rename;
        p.selected = all;
        p.rename_kind = RenameKind::FindReplace;
        p.find_text = "q1".into();
        p.replace_text = "第一季度".into();
        p.case_sensitive = false;
    })
    .unwrap();
    assert_eq!(app.wb.sheets[1].name, "第一季度_销售_表_");

    // 4. XLSX 保存重开往返校验
    let path = env.path("renamed.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        sheet_names(&reopened),
        vec!["2026-01-01", "第一季度_销售_表_", "华东核算", "空表"]
    );
    assert!(
        matches!(
            reopened.sheets[2].formula_of(0, 0),
            Some("=第一季度_销售_表_!A1") | Some("='第一季度_销售_表_'!A1")
        ),
        "unexpected reopened formula: {:?}",
        reopened.sheets[2].formula_of(0, 0)
    );
    assert_eq!(reopened.sheets[2].value(0, 0), Value::Number(42.0));
}

#[test]
fn manage_batch_duplicate_delete_visibility_and_tab_color_single_undo() {
    let env = TestEnv::new("manage-structure-ops");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["一月", "二月", "三月", "底稿"]);
    app.wb.sheets[0].set(0, 0, wps_data::text_cell("一月数据"));
    app.wb.sheets[1].set(0, 0, wps_data::text_cell("二月数据"));
    app.wb.sheets[3].set_visibility(SheetVisibility::VeryHidden);

    // 1. 批量复制：一次复制 2 张表（各 1 份），单步撤销全部移除
    let dup_ids = [app.wb.sheets[0].identity, app.wb.sheets[1].identity];
    let u0 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::Duplicate;
        p.selected = dup_ids.into_iter().collect();
        p.copy_count = 1;
        p.copy_suffix = "_副本".into();
    })
    .unwrap();
    assert_eq!(app.wb.sheets.len(), 6);
    assert_eq!(app.wb.sheets[4].name, "一月_副本");
    assert_eq!(app.wb.sheets[4].value(0, 0).display(), "一月数据");
    assert_eq!(app.wb.sheets[5].name, "二月_副本");
    assert_eq!(app.undo.depth().0, u0 + 1, "批量复制须合并为 1 步撤销");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 4);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 6);

    // 2. 批量删除：试图删掉全部可见表时必须拒绝
    let all_visible: std::collections::HashSet<u64> = app
        .wb
        .sheets
        .iter()
        .filter(|s| !s.is_hidden())
        .map(|s| s.identity)
        .collect();
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::Delete;
            p.selected = all_visible;
        })
        .is_err()
    );
    assert_eq!(app.wb.sheets.len(), 6);

    // 合法批量删除 2 张副本表 -> 单步撤销完整恢复表与单元格内容
    let del_ids = [app.wb.sheets[4].identity, app.wb.sheets[5].identity];
    let u1 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::Delete;
        p.selected = del_ids.into_iter().collect();
    })
    .unwrap();
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.undo.depth().0, u1 + 1, "批量删除须合并为 1 步撤销");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 6);
    assert_eq!(app.wb.sheets[4].name, "一月_副本");
    assert_eq!(app.wb.sheets[4].value(0, 0).display(), "一月数据");
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 4);

    // 3. 批量隐藏 & 批量取消隐藏（含 VeryHidden）均单步撤销
    let hide_ids = [app.wb.sheets[1].identity, app.wb.sheets[2].identity];
    let u2 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::Hide;
        p.selected = hide_ids.into_iter().collect();
    })
    .unwrap();
    assert_eq!(app.wb.sheets[1].visibility(), SheetVisibility::Hidden);
    assert_eq!(app.wb.sheets[2].visibility(), SheetVisibility::Hidden);
    assert_eq!(app.undo.depth().0, u2 + 1);

    let unhide_ids = [
        app.wb.sheets[1].identity,
        app.wb.sheets[2].identity,
        app.wb.sheets[3].identity,
    ];
    let u3 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::Unhide;
        p.selected = unhide_ids.into_iter().collect();
    })
    .unwrap();
    assert!(app.wb.sheets.iter().all(|s| !s.is_hidden()));
    assert_eq!(app.undo.depth().0, u3 + 1);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets[3].visibility(), SheetVisibility::VeryHidden);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets[3].visibility(), SheetVisibility::Visible);

    // 4. 批量设置标签颜色与清除颜色（单步撤销 + XLSX 往返持久化）
    let color_ids = [app.wb.sheets[0].identity, app.wb.sheets[1].identity];
    let blue = Some([68, 114, 196]);
    let u4 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::TabColor;
        p.selected = color_ids.into_iter().collect();
        p.target_color = blue;
    })
    .unwrap();
    assert_eq!(app.wb.sheets[0].tab_color, blue);
    assert_eq!(app.wb.sheets[1].tab_color, blue);
    assert_eq!(app.wb.sheets[2].tab_color, None);
    assert_eq!(app.undo.depth().0, u4 + 1, "批量标签颜色须合并为 1 步撤销");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets[0].tab_color, None);
    assert_eq!(app.wb.sheets[1].tab_color, None);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets[0].tab_color, blue);
    assert_eq!(app.wb.sheets[1].tab_color, blue);

    let saved = env.path("tab_colors.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets[0].tab_color, blue);
    assert_eq!(reopened.sheets[1].tab_color, blue);
    assert_eq!(reopened.sheets[2].tab_color, None);
}

#[test]
fn manage_sort_pinyin_tab_color_reverse_single_undo_and_roundtrip() {
    let env = TestEnv::new("manage-sort");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["赵", "张", "李", "王"]);
    app.wb.sheets[0].tab_color = None;
    app.wb.sheets[1].tab_color = Some([68, 114, 196]);
    app.wb.sheets[2].tab_color = Some([192, 0, 0]);
    app.wb.sheets[3].tab_color = Some([68, 114, 196]);

    // 1. 拼音升序：李、王、张、赵
    let all = all_identities(&app.wb);
    let u0 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Sort;
        p.selected = all;
        p.sort_order = SortOrder::NameAsc;
    })
    .unwrap();
    assert_eq!(sheet_names(&app.wb), vec!["李", "王", "张", "赵"]);
    assert_eq!(app.undo.depth().0, u0 + 1);

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(sheet_names(&app.wb), vec!["赵", "张", "李", "王"]);

    // 2. 按标签颜色分组：红(李) -> 蓝(张, 王) -> 无色(赵)
    let all = all_identities(&app.wb);
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Sort;
        p.selected = all;
        p.sort_order = SortOrder::TabColorGroup;
    })
    .unwrap();
    assert_eq!(sheet_names(&app.wb), vec!["李", "张", "王", "赵"]);

    // 3. 反转顺序 + XLSX 保存重开
    let all = all_identities(&app.wb);
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Sort;
        p.selected = all;
        p.sort_order = SortOrder::Reverse;
    })
    .unwrap();
    assert_eq!(sheet_names(&app.wb), vec!["赵", "王", "张", "李"]);

    let saved = env.path("sorted.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(sheet_names(&reopened), vec!["赵", "王", "张", "李"]);
}

#[test]
fn manage_workbook_structure_protection_rejects_all_mutations_without_side_effects() {
    let _env = TestEnv::new("manage-protection");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["甲", "乙", "丙"]);
    app.wb.sheets[2].set_visibility(SheetVisibility::Hidden);
    app.wb.protection = Some(WorkbookProtection::new_with_password("lockpw", true, false));
    app.wb.dirty = false;

    let snapshot = |a: &SheetApp| {
        (
            sheet_names(&a.wb),
            a.wb.sheets.iter().map(|s| (s.visibility(), s.tab_color)).collect::<Vec<_>>(),
            a.undo.depth(),
            a.doc_gen,
            a.wb.dirty,
        )
    };
    let before = snapshot(&app);

    let id0 = app.wb.sheets[0].identity;
    let id1 = app.wb.sheets[1].identity;
    let id2 = app.wb.sheets[2].identity;

    // 重命名被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Rename;
            p.selected = [id0].into_iter().collect();
            p.rename_kind = RenameKind::Prefix;
            p.rename_prefix = "新_".into();
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 复制被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::Duplicate;
            p.selected = [id0].into_iter().collect();
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 删除被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::Delete;
            p.selected = [id1].into_iter().collect();
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 隐藏 / 取消隐藏被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::Hide;
            p.selected = [id1].into_iter().collect();
        })
        .is_err()
    );
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::Unhide;
            p.selected = [id2].into_iter().collect();
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 标签颜色被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Structure;
            p.structure_action = StructureAction::TabColor;
            p.selected = [id0].into_iter().collect();
            p.target_color = Some([192, 0, 0]);
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 排序被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Sort;
            p.selected = [id0, id1].into_iter().collect();
            p.sort_order = SortOrder::Reverse;
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);

    // 生成目录被拒
    assert!(
        run_manage(&mut app, &ctx, |p| {
            p.tab = ManageTab::Directory;
            p.selected = [id0, id1].into_iter().collect();
        })
        .is_err()
    );
    assert_eq!(snapshot(&app), before);
}

#[test]
fn manage_export_by_guest_needs_plaintext_confirmation() {
    let env = TestEnv::new("manage-export-password");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["华东"]);
    app.wb.sheets[0].set(0, 0, wps_data::text_cell("明细"));
    app.wb.host_has_open_password = true;
    app.ribbon_action("ManageWorksheets", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.manage.as_mut().unwrap();
    panel.tab = ManageTab::ExportFiles;
    panel.folder = Some(env.root().to_path_buf());
    assert!(app.start_manage_export(panel).unwrap_err().contains("明文"));
    panel.confirm_plaintext_export = true;
    app.start_manage_export(panel).unwrap();
    panel.export_job.take().unwrap().wait().unwrap();

    // With its own password the files stay encrypted and nothing has to be confirmed.
    app.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("manage-enc"));
    panel.confirm_plaintext_export = false;
    app.start_manage_export(panel).unwrap();
    let (_, dir) = panel.export_job.take().unwrap().wait().unwrap();
    assert!(sheetcore::crypto::needs_password(&dir.join("华东.xlsx")));
}

#[test]
fn manage_export_files_and_directory_end_to_end() {
    let env = TestEnv::new("manage-export-directory");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["参数", "华东", "华南"]);
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(0.1), formula: None });
    app.wb.sheets[1].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
    app.wb.sheets[1].set(0, 1, Cell { value: Value::Number(400.0), formula: Some("=A1*2".into()) });
    app.wb.sheets[1].set(0, 2, Cell { value: Value::Number(20.0), formula: Some("=A1*参数!A1".into()) });
    app.wb.sheets[2].set(0, 0, wps_data::text_cell("明细"));

    // 1. 后台导出为独立工作簿
    app.ribbon_action("ManageWorksheets", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.manage.as_mut().unwrap();
    panel.tab = ManageTab::ExportFiles;
    panel.selected = [app.wb.sheets[1].identity, app.wb.sheets[2].identity]
        .into_iter()
        .collect();
    panel.folder = Some(env.root().to_path_buf());
    panel.export_template = "{序号}_{表名}".into();
    panel.export_mode = ExportContentMode::PreserveFormulas;
    app.start_manage_export(panel).unwrap();
    let (count, out_dir) = panel.export_job.take().unwrap().wait().unwrap();
    assert_eq!(count, 2);
    let east = sheetcore::xlsx::load(&out_dir.join("01_华东.xlsx")).unwrap();
    assert_eq!(east.sheets[0].formula_of(0, 1), Some("=A1*2"));
    assert_eq!(east.sheets[0].formula_of(0, 2), None, "跨表公式应固化为结果");
    assert_eq!(east.sheets[0].value(0, 2), Value::Number(20.0));

    // 2. 生成升级版超链接目录（置于首位）并单步撤销/重做 + 更新已有目录
    let ids = [app.wb.sheets[1].identity, app.wb.sheets[2].identity];
    let u0 = app.undo.depth().0;
    run_manage(&mut app, &ctx, |p| {
        p.tab = ManageTab::Directory;
        p.selected = ids.into_iter().collect();
        p.dir_insert_first = true;
    })
    .unwrap();
    assert_eq!(app.wb.sheets[0].name, "工作表目录");
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "华东");
    assert_eq!(app.wb.sheets[0].hyperlinks.get(&(1, 1)).unwrap().location, "'华东'!A1");
    assert_eq!(app.undo.depth().0, u0 + 1);

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(sheet_names(&app.wb), vec!["参数", "华东", "华南"]);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets[0].name, "工作表目录");

    // 再次更新已有目录（新增纳入「参数」表）
    app.ribbon_action("ManageWorksheets", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.manage.as_mut().unwrap();
    panel.tab = ManageTab::Directory;
    panel.selected = all_identities(&app.wb);
    panel.dir_replace_existing = true;
    let state = |a: &SheetApp| {
        (a.undo.depth(), a.doc_gen, a.wb.dirty, a.wb.sheet(0).styles.version().clone(), a.wb.sheet(0).cell_revision())
    };
    let before = state(&app);
    let styles = app.wb.styles.clone();
    let original_id = app.wb.sheet(0).identity;
    let prompt = app.commit_manage(d.document, panel).unwrap_err().to_string();
    assert!(prompt.contains("工作表目录") && prompt.contains("再点一次"), "{prompt}");
    assert_eq!(state(&app), before);
    assert!(styles.ptr_eq(&app.wb.styles));
    assert_eq!(app.wb.sheet(0).identity, original_id);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("华东".into()));
    assert_eq!(app.wb.sheet(0).hyperlinks.get(&(1, 1)).unwrap().location, "'华东'!A1");
    app.commit_manage(d.document, panel).unwrap();
    assert_eq!(app.undo.depth().0, u0 + 2);
    assert_eq!(app.wb.sheet(0).identity, original_id);
    assert_eq!(app.wb.sheets.len(), 4, "更新已有目录不应产生重复目录表");
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "参数");
    assert_eq!(app.wb.sheets[0].value(2, 1).display(), "华东");
    assert_eq!(app.wb.sheets[0].value(3, 1).display(), "华南");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("华东".into()));
    assert_eq!(app.wb.sheet(0).hyperlinks.get(&(1, 1)).unwrap().location, "'华东'!A1");
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("参数".into()));
    let saved = env.path("with_dir.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets[0].name, "工作表目录");
    assert_eq!(reopened.sheets[0].hyperlinks.get(&(1, 1)).unwrap().location, "'参数'!A1");
}

#[test]
fn filtered_select_all_replaces_out_of_filter_defaults_before_batch_rename() {
    let _env = TestEnv::new("manage-filter-select-all");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["Other", "Report A", "Report B"]);
    app.wb.sheets[2].set_visibility(SheetVisibility::Hidden);
    app.ribbon_action("ManageWorksheets", &ctx);
    let panel = app.dialogs.data.wps_data_dialog.as_mut().unwrap().manage.as_mut().unwrap();
    panel.search = " REPORT ".into();
    panel.rename_prefix = "2026_".into();
    click(&mut app, &ctx, "全选");
    let selected = &app.dialogs.data.wps_data_dialog.as_ref().unwrap().manage.as_ref().unwrap().selected;
    assert_eq!(selected, &HashSet::from([app.wb.sheets[1].identity, app.wb.sheets[2].identity]));
    click(&mut app, &ctx, "重命名 2 张表");
    assert_eq!(sheet_names(&app.wb), ["Other", "2026_Report A", "2026_Report B"]);
}

#[test]
fn manage_ui_renders_hidden_badges_switches_tabs_and_commits_via_click() {
    let _env = TestEnv::new("manage-ui-clicks");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_sheets(&mut app.wb, &["总表", "隐藏表", "深隐表"]);
    app.wb.sheets[1].set_visibility(SheetVisibility::Hidden);
    app.wb.sheets[2].set_visibility(SheetVisibility::VeryHidden);

    app.ribbon_action("ManageWorksheets", &ctx);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "总表"), "{seen:?}");
    assert!(seen.iter().any(|t| t == "隐藏"), "{seen:?}");
    assert!(seen.iter().any(|t| t == "深度隐藏"), "{seen:?}");

    // 切换各个页签确保全部渲染无 panic 且按钮可达
    for tab_label in ["结构与状态", "工作表排序", "按表拆分文件", "超链接目录", "批量重命名"] {
        click(&mut app, &ctx, tab_label);
    }

    // 在界面里配置前缀并点击提交按钮
    {
        let p = app
            .dialogs
            .data
            .wps_data_dialog
            .as_mut()
            .unwrap()
            .manage
            .as_mut()
            .unwrap();
        p.rename_kind = RenameKind::Prefix;
        p.rename_prefix = "2026_".into();
    }
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "2026_总表"), "{seen:?}");
    click(&mut app, &ctx, "重命名 1 张表");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.wb.sheets[0].name, "2026_总表");
}

#[test]
fn manage_collab_room_syncs_batch_rename_sort_visibility_and_tab_color() {
    let env = TestEnv::new("manage-collab-room");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        seed_sheets(wb, &["赵", "张", "李"]);
        wb.sheets[2].set_visibility(SheetVisibility::Hidden);
    });

    // 1. 协作批量重命名
    let ids = [host.wb.sheets[0].identity, host.wb.sheets[1].identity];
    run_manage(&mut host, &ctx, |p| {
        p.tab = ManageTab::Rename;
        p.selected = ids.into_iter().collect();
        p.rename_kind = RenameKind::Prefix;
        p.rename_prefix = "表_".into();
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        sheet_names(&h.wb) == vec!["表_赵", "表_张", "李"]
            && sheet_names(&g.wb) == vec!["表_赵", "表_张", "李"]
    });

    // 2. 协作批量取消隐藏
    let hid_id = host.wb.sheets[2].identity;
    run_manage(&mut host, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::Unhide;
        p.selected = [hid_id].into_iter().collect();
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        !h.wb.sheets[2].is_hidden() && !g.wb.sheets[2].is_hidden()
    });

    // 3. 协作排序（反转顺序）
    let all = all_identities(&host.wb);
    run_manage(&mut host, &ctx, |p| {
        p.tab = ManageTab::Sort;
        p.selected = all;
        p.sort_order = SortOrder::Reverse;
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        sheet_names(&h.wb) == vec!["李", "表_张", "表_赵"]
            && sheet_names(&g.wb) == vec!["李", "表_张", "表_赵"]
    });

    // 4. 协作批量标签颜色
    let all = all_identities(&host.wb);
    let teal = Some([0, 176, 176]);
    run_manage(&mut host, &ctx, |p| {
        p.tab = ManageTab::Structure;
        p.structure_action = StructureAction::TabColor;
        p.selected = all;
        p.target_color = teal;
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.iter().all(|s| s.tab_color == teal)
            && g.wb.sheets.iter().all(|s| s.tab_color == teal)
    });
}

#[test]
fn manage_stacks_narrow_panels_and_restores_columns_without_losing_draft() {
    let _env = TestEnv::new("manage-narrow-reflow");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    crate::install_fonts(&ctx);
    seed_sheets(&mut app.wb, &["东部", "西部"]);
    for (i, sheet) in app.wb.sheets.iter_mut().enumerate() {
        sheet.set(1, 1, wps_data::text_cell(format!("门店{i}")));
    }
    app.ribbon_action("ManageWorksheets", &ctx);
    let all = all_identities(&app.wb);
    let panel = app.dialogs.data.wps_data_dialog.as_mut().unwrap().manage.as_mut().unwrap();
    panel.selected = all.clone();
    panel.rename_kind = RenameKind::FromCell;
    panel.cell_ref = "B2".into();
    let before = (app.undo.depth(), app.wb.dirty);
    for (w, h, stacked) in [(1366.0, 768.0, false), (480.0, 900.0, true), (1366.0, 768.0, false)] {
        let out = render_at(&mut app, &ctx, w, h);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        let visible = |label: &str| {
            let (r, clip) = out.shapes.iter()
                .find_map(|s| find_label_bounds(&s.shape, label).map(|r| (r, s.clip_rect)))
                .unwrap_or_else(|| panic!("{w}x{h} missing {label}"));
            assert!(clip.contains_rect(r) && screen.contains_rect(r), "{w}x{h} {label} {r:?} {clip:?}");
            r
        };
        let sheets = visible("工作表列表");
        let rules = visible("重命名规则");
        if stacked {
            assert!(rules.top() > sheets.bottom() && (sheets.left() - rules.left()).abs() < 1.0);
        } else {
            assert!(rules.left() > sheets.right() && (sheets.top() - rules.top()).abs() < 1.0);
        }
        assert!(visible("拾取").bottom() < visible("重命名 2 张表").top());
        let panel = app.dialogs.data.wps_data_dialog.as_ref().unwrap().manage.as_ref().unwrap();
        assert_eq!(panel.cell_ref, "B2");
        assert_eq!(panel.selected, all);
        assert_eq!((app.undo.depth(), app.wb.dirty), before);
    }
}

#[test]
fn manage_small_screen_all_five_tabs_keep_footer_and_badges_visible() {
    let env = TestEnv::new("manage-small-screen-five-tabs");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let long_vis = "华东大区二零二六年度一季度财务费用明细汇总台账总表一";
    let long_hid = "内部审计底稿超长工作表名称用于校验隐藏徽标不被截断一";
    let long_vhid = "系统深度隐藏底稿超长名称用于校验深隐徽标不被挤出视口";
    seed_sheets(&mut app.wb, &[long_vis, long_hid, long_vhid, "华南汇总"]);
    app.wb.sheets[0].tab_color = Some([255, 255, 255]);
    app.wb.sheets[1].tab_color = Some([237, 125, 49]);
    app.wb.sheets[1].set_visibility(SheetVisibility::Hidden);
    app.wb.sheets[2].set_visibility(SheetVisibility::VeryHidden);
    for (idx, sh) in app.wb.sheets.iter_mut().enumerate() {
        sh.set(0, 0, wps_data::text_cell(format!("表头{idx}")));
        sh.set(1, 0, Cell { value: Value::Number(100.0 + idx as f64), formula: None });
    }
    let all = all_identities(&app.wb);

    let first_three: std::collections::HashSet<u64> = app
        .wb
        .sheets
        .iter()
        .take(3)
        .map(|s| s.identity)
        .collect();
    app.ribbon_action("ManageWorksheets", &ctx);
    let cases: &[(ManageTab, Option<RenameKind>, Option<StructureAction>, bool, &str)] = &[
        (ManageTab::Rename, Some(RenameKind::Numbered), None, true, "重命名 4 张表"),
        (ManageTab::Rename, Some(RenameKind::FromCell), None, true, "重命名 4 张表"),
        (ManageTab::Structure, None, Some(StructureAction::Duplicate), true, "复制生成 4 张表"),
        (ManageTab::Structure, None, Some(StructureAction::Delete), false, "删除 3 张表"),
        (ManageTab::Structure, None, Some(StructureAction::TabColor), true, "应用颜色（4 张）"),
        (ManageTab::Sort, None, None, true, "应用排序（移动 3 步）"),
        (ManageTab::ExportFiles, None, None, true, "导出 4 个文件"),
        (ManageTab::Directory, None, None, true, "生成目录（4 张）"),
    ];

    for (vw, vh) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        for &(tab, ren_kind, str_act, use_all, expected_ok) in cases {
            {
                let p = app
                    .dialogs
                    .data
                    .wps_data_dialog
                    .as_mut()
                    .unwrap()
                    .manage
                    .as_mut()
                    .unwrap();
                p.tab = tab;
                p.selected = if use_all { all.clone() } else { first_three.clone() };
                p.error = "示例错误横幅：验证小屏高缩放时底部主按钮和取消按钮绝不被裁切".into();
                p.folder = Some(env.root().to_path_buf());
                if let Some(rk) = ren_kind {
                    p.rename_kind = rk;
                    p.num_prefix = "台账".into();
                    p.cell_ref = "A1".into();
                }
                if let Some(sa) = str_act {
                    p.structure_action = sa;
                    p.target_color = Some([112, 173, 71]);
                }
                if tab == ManageTab::Sort {
                    p.sort_order = SortOrder::Reverse;
                }
            }
            let out = render_at(&mut app, &ctx, vw, vh);
            for btn in [expected_ok, "取消"] {
                let (rect, clip) = out
                    .shapes
                    .iter()
                    .find_map(|s| find_label_bounds(&s.shape, btn).map(|r| (r, s.clip_rect)))
                    .unwrap_or_else(|| {
                        panic!("视口 {vw}x{vh} 页签 {tab:?} 未找到按钮「{btn}」")
                    });
                let center = rect.center();
                assert!(
                    clip.contains(center)
                        && rect.top() >= 0.0
                        && rect.bottom() <= vh
                        && rect.left() >= 0.0
                        && rect.right() <= vw,
                    "视口 {vw}x{vh} 页签 {tab:?} 按钮「{btn}」被裁切：rect={rect:?}, clip={clip:?}"
                );
            }
            // 同时校验左侧工作表列表中超长表名旁的「隐藏」「深度隐藏」徽标完整落在裁剪区内，
            // 且水平方向不越过右侧配置栏标题（无栏间重叠）
            let right_heading = match tab {
                ManageTab::Rename => "重命名规则",
                ManageTab::Structure => "批量操作",
                ManageTab::Sort => "排序方式",
                ManageTab::ExportFiles => "按工作表拆分工作簿",
                ManageTab::Directory => "超链接目录设置",
            };
            let right_col_left = out
                .shapes
                .iter()
                .find_map(|s| find_label_bounds(&s.shape, right_heading).map(|r| r.left()))
                .unwrap_or_else(|| {
                    panic!("视口 {vw}x{vh} 页签 {tab:?} 未找到右栏标题「{right_heading}」")
                });
            for badge in ["隐藏", "深度隐藏"] {
                let (rect, clip) = out
                    .shapes
                    .iter()
                    .find_map(|s| find_label_bounds(&s.shape, badge).map(|r| (r, s.clip_rect)))
                    .unwrap_or_else(|| {
                        panic!("视口 {vw}x{vh} 页签 {tab:?} 未找到徽标「{badge}」")
                    });
                assert!(
                    clip.contains(rect.center())
                        && rect.right() <= clip.right() + 0.5
                        && rect.right() < right_col_left,
                    "视口 {vw}x{vh} 页签 {tab:?} 徽标「{badge}」被裁切或侵入右栏：rect={rect:?}, clip={clip:?}, right_col_left={right_col_left}"
                );
            }
        }
    }
}
