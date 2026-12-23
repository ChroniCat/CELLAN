//! 「行列与空值处理」从功能区入口到后台预览、统一事务提交、撤销重做、保护拒绝、
//! 过期预览拦截、协作房间同步与 XLSX 往返的完整集成回归。

use super::clean::{CleanMode, CleanPanel, DeleteCondKind, InsertSubMode};
use super::split_tests::{click, draw, fill, frame, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::formula::ErrKind;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::protection::{ProtPerms, SheetProtection};
use sheetcore::row_col_clean::{FillStrategy, TextMatchKind};
use sheetcore::style::{CellStyle, format_cell_display};

fn app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn run(app: &mut SheetApp, edit: impl FnOnce(&mut CleanPanel)) -> Result<(), String> {
    app.ribbon_action("RowColClean", &egui::Context::default());
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = d.clean.as_mut().unwrap();
    panel.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
    edit(panel);
    panel.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
    app.commit_clean(d.document, panel).map_err(|e| e.to_string())
}

/// 供 `edit_contract_tests` 复用的真实入口：选区内向下填充空单元格（纯值模式，无空值时视为正常结束）。
#[allow(dead_code)]
pub(crate) fn fill_down_blanks(app: &mut SheetApp) -> bool {
    let done = run(app, |p| {
        p.mode = CleanMode::FillBlanks;
        p.fill_strategy = FillStrategy::Down;
        p.copy_number_format = false;
    });
    match done {
        Ok(()) => true,
        Err(e) if e.contains("没有可填充") || e.contains("找不到可用") => true,
        Err(e) => {
            app.status = e;
            false
        }
    }
}

fn is_ready(app: &SheetApp) -> bool {
    let d = app.dialogs.data.wps_data_dialog.as_ref().unwrap();
    d.clean
        .as_ref()
        .unwrap()
        .ready(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects())
        .is_ok()
}

fn clean_panel(app: &mut SheetApp) -> &mut CleanPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .unwrap()
        .clean
        .as_mut()
        .unwrap()
}

fn assert_unchanged(
    app: &mut SheetApp,
    f: impl FnOnce(&mut SheetApp) -> Result<(), String>,
) -> String {
    let state = |a: &SheetApp| {
        let sh = a.wb.sheet(0);
        (
            a.undo.depth(),
            a.undo.top_undo_id(),
            a.undo.top_redo_id(),
            a.wb.dirty,
            a.wb.styles.len(),
            sh.cell_revision(),
            sh.display_style_revision(),
        )
    };
    let before = state(app);
    let err = f(app).unwrap_err();
    assert_eq!(state(app), before, "拒绝路径不得产生任何副作用：{err}");
    err
}

#[test]
fn clean_fill_blanks_ui_clicks_format_sync_single_undo_and_xlsx_roundtrip() {
    let env = TestEnv::new("clean-fill-blanks-ui");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    let date_sid = app.wb.styles.intern(CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    {
        let sh = &mut app.wb.sheets[0];
        // A1:A2 合并且锚点为日期 45000 (2023-03-15)；A3 空；A4 筛选隐藏空；A5 公式；A6 空
        sh.set(0, 0, Cell { value: Value::Number(45000.0), formula: None });
        sh.set_style(0, 0, date_sid);
        sh.merges.push((0, 0, 1, 0));
        sh.hidden_rows.insert(3);
        sh.set(
            4,
            0,
            Cell {
                value: Value::text("保留公式"),
                formula: Some("=\"保留公式\"".into()),
            },
        );
        sh.set(5, 1, wps_data::text_cell("行尾标记"));
    }
    app.sel = (0, 0);
    app.sel_end = (5, 0);

    app.ribbon_action("RowColClean", &ctx);
    frames_until(&mut app, &ctx, is_ready);
    let seen = draw(&mut app, &ctx);
    for expected in ["A1:A6", "2023-03-15", "保留公式", "填充 2 格"] {
        assert!(
            seen.iter().any(|t| t == expected),
            "界面缺少「{expected}」：{seen:?}"
        );
    }

    click(&mut app, &ctx, "填充 2 格");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.undo.depth(), (1, 0));

    let verify = |wb: &Workbook| {
        let sh = wb.sheet(0);
        assert_eq!(
            format_cell_display(sh, &wb.styles, wb.date_system, 2, 0),
            "2023-03-15",
            "A3 继承合并锚点值与日期格式"
        );
        assert_eq!(sh.value(3, 0), Value::Empty, "筛选隐藏行 A4 未写入");
        assert_eq!(sh.formula_of(4, 0), Some("=\"保留公式\""), "A5 公式未覆盖");
        assert_eq!(sh.value(5, 0), Value::text("保留公式"), "A6 继承公式结果");
        assert_eq!(sh.value(1, 0), Value::Empty, "合并从属格 A2 未写入");
    };
    verify(&app.wb);

    // 单步撤销与重做完全对称
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert!(app.apply_undo(true), "{}", app.status);
    verify(&app.wb);

    // 固定值模式：勾选「按文本写入」保留前导零
    app.sel = (0, 2);
    app.sel_end = (2, 2);
    app.wb.sheets[0].set(1, 2, wps_data::text_cell("已有"));
    app.ribbon_action("RowColClean", &ctx);
    click(&mut app, &ctx, "固定值");
    let _ = draw(&mut app, &ctx);
    let _ = frame(&mut app, &ctx, vec![egui::Event::Text("007".into())]);
    click(&mut app, &ctx, "按文本写入（保留前导零）");
    frames_until(&mut app, &ctx, is_ready);
    click(&mut app, &ctx, "填充 2 格");
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("007"));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::text("已有"));
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::text("007"));

    // XLSX 存盘重开往返一致
    let path = env.path("clean-fill.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    verify(&loaded);
    assert_eq!(loaded.sheet(0).value(0, 2), Value::text("007"));
    assert_eq!(loaded.sheet(0).value(2, 2), Value::text("007"));
}

#[test]
fn clean_insert_rows_every_n_and_key_change_shift_formulas_one_undo_and_roundtrip() {
    let env = TestEnv::new("clean-insert-rows");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["部门", "金额"],
            &["研发部", "10"],
            &["研发部 ", "20"],
            &["市场部", "30"],
            &["财务部", "40"],
        ],
    );
    // B6 放合计公式 =SUM(B2:B5) -> 100
    app.wb.sheets[0].set(
        5,
        1,
        Cell {
            value: Value::Number(0.0),
            formula: Some("=SUM(B2:B5)".into()),
        },
    );
    sheetcore::formula::recalc_all_force(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(100.0));

    // 按列值变化分组插行（跳过表头，仅对前 5 行 A1:B5 分组）
    app.sel = (0, 0);
    app.sel_end = (4, 1);
    let depth = app.undo.depth().0;
    run(&mut app, |p| {
        p.mode = CleanMode::InsertRows;
        p.insert_mode = InsertSubMode::OnKeyChange;
        p.insert_key_col = 0;
        p.insert_count_key = 1.0;
        p.insert_skip_header = true;
    })
    .unwrap();
    assert_eq!(app.undo.depth().0, depth + 1, "多处插行须合并为单步撤销");

    // 原始行 0(表头),1(研发),2(研发),3(市场),4(财务),5(SUM)
    // 在原行 3 与原行 4 前各插 1 行 -> 新行号：
    // 0:表头, 1:研发(10), 2:研发(20), 3:空, 4:市场(30), 5:空, 6:财务(40), 7:SUM(B2:B7)
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("市场部"));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::text("财务部"));
    assert_eq!(app.wb.sheet(0).formula_of(7, 1), Some("=SUM(B2:B7)"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(100.0));

    // 一次撤销恢复原行号与原公式
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("市场部"));
    assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=SUM(B2:B5)"));
    // 一次重做再次生效
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(7, 1), Some("=SUM(B2:B7)"));

    // XLSX 存盘重开
    let path = env.path("clean-insert.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheet(0).value(4, 0), Value::text("市场部"));
    assert_eq!(loaded.sheet(0).formula_of(7, 1), Some("=SUM(B2:B7)"));

    // 再测固定间隔插行（每 2 行插 1 行）
    assert!(app.apply_undo(false));
    app.sel = (0, 0);
    app.sel_end = (4, 1);
    run(&mut app, |p| {
        p.mode = CleanMode::InsertRows;
        p.insert_mode = InsertSubMode::EveryNRows;
        p.every_n = 2.0;
        p.insert_count_n = 1.0;
        p.insert_skip_header = true;
    })
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("市场部"));
    assert_eq!(app.wb.sheet(0).formula_of(6, 1), Some("=SUM(B2:B6)"));
}

#[test]
fn clean_delete_rows_conditions_invert_shift_formulas_one_undo_and_roundtrip() {
    let env = TestEnv::new("clean-delete-rows");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    {
        let sh = &mut app.wb.sheets[0];
        sh.set(0, 0, wps_data::text_cell("项目"));
        sh.set(0, 1, wps_data::text_cell("金额"));
        sh.set(1, 0, wps_data::text_cell("正式-1"));
        sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        // 行 2：数值为 0
        sh.set(2, 0, wps_data::text_cell("零额"));
        sh.set(2, 1, Cell { value: Value::Number(0.0), formula: None });
        // 行 3：正式-2
        sh.set(3, 0, wps_data::text_cell("正式-2"));
        sh.set(3, 1, Cell { value: Value::Number(200.0), formula: None });
        // 行 4：数值为 0（与行 2 不连续 -> 两段区间 [(2,2), (4,4)]）
        sh.set(4, 0, wps_data::text_cell("零额-2"));
        sh.set(4, 1, Cell { value: Value::Number(0.0), formula: None });
        // 行 5：汇总公式 =SUM(B2:B5)
        sh.set(
            5,
            1,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=SUM(B2:B5)".into()),
            },
        );
    }
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.sel = (0, 0);
    app.sel_end = (4, 1);

    let depth = app.undo.depth().0;
    run(&mut app, |p| {
        p.mode = CleanMode::DeleteRows;
        p.delete_cond = DeleteCondKind::ColZero;
        p.delete_col = 1;
        p.delete_skip_header = true;
        p.invert_delete = false;
    })
    .unwrap();
    assert_eq!(app.undo.depth().0, depth + 1, "多段删行须合并为单步撤销");

    // 删掉行 2 和行 4 后：0:表头, 1:正式-1(100), 2:正式-2(200), 3:SUM(B2:B3)=300
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("正式-1"));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("正式-2"));
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), Some("=SUM(B2:B3)"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Number(300.0));

    // 单步撤销恢复所有被删行和原公式
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("零额"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("零额-2"));
    assert_eq!(app.wb.sheet(0).formula_of(5, 1), Some("=SUM(B2:B5)"));
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), Some("=SUM(B2:B3)"));

    // XLSX 存盘重开
    let path = env.path("clean-delete.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheet(0).value(2, 0), Value::text("正式-2"));
    assert_eq!(loaded.sheet(0).formula_of(3, 1), Some("=SUM(B2:B3)"));

    // 反向删除 + 错误值 + 筛选隐藏行
    assert!(app.apply_undo(false));
    app.wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::Error(ErrKind::Na),
            formula: Some("=NA()".into()),
        },
    );
    app.wb.sheets[0].hidden_rows.insert(4);
    app.sel = (0, 0);
    app.sel_end = (4, 1);
    run(&mut app, |p| {
        p.mode = CleanMode::DeleteRows;
        p.delete_cond = DeleteCondKind::HiddenByFilter;
        p.delete_skip_header = true;
    })
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("正式-2"));
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("=SUM(B2:B4)"));

    // 删除错误值行
    app.sel = (0, 0);
    app.sel_end = (3, 1);
    run(&mut app, |p| {
        p.mode = CleanMode::DeleteRows;
        p.delete_cond = DeleteCondKind::ColError;
        p.delete_col = 1;
    })
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("正式-2"));

    // 文本匹配 + 反向删除（仅保留「正式-2」，跳过表头）
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    run(&mut app, |p| {
        p.mode = CleanMode::DeleteRows;
        p.delete_cond = DeleteCondKind::ColTextMatch;
        p.delete_col = 0;
        p.text_match_kind = TextMatchKind::EndsWith;
        p.match_needle = "-2".into();
        p.invert_delete = true;
        p.delete_skip_header = true;
    })
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("项目"));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("正式-2"));
}

#[test]
fn clean_rejects_protected_sheet_and_stale_previews_without_side_effects() {
    let _env = TestEnv::new("clean-protect-stale");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "金额"], &["研发", "10"], &["", "20"], &["市场", "30"]],
    );
    app.wb.dirty = false;
    app.sel = (0, 0);
    app.sel_end = (3, 0);

    // 1. 过期预览拦截：文档切换 / 选区变化 / 数据改动 / 选项改动 / 事后开启保护
    app.ribbon_action("RowColClean", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.clean.as_mut().unwrap();
    p.settle(&app.split_view(), 0, app.sel, &app.sel_rects());

    let msg = assert_unchanged(&mut app, |a| {
        a.commit_clean(d.document + 1, p).map_err(|e| e.to_string())
    });
    assert!(msg.contains("已切换"), "{msg}");

    app.sel_end = (3, 1);
    assert_unchanged(&mut app, |a| {
        a.commit_clean(d.document, p).map_err(|e| e.to_string())
    });
    app.sel_end = (3, 0);

    p.fill_strategy = FillStrategy::Up;
    assert_unchanged(&mut app, |a| {
        a.commit_clean(d.document, p).map_err(|e| e.to_string())
    });
    p.fill_strategy = FillStrategy::Down;

    app.wb.sheets[0].set(1, 0, wps_data::text_cell("改过"));
    app.wb.dirty = false;
    assert_unchanged(&mut app, |a| {
        a.commit_clean(d.document, p).map_err(|e| e.to_string())
    });

    // 2. 工作表保护拦截：三种模式在无权限时全部零副作用拒绝
    app.wb.sheets[0].protection = Some(SheetProtection {
        algorithm: String::new(),
        hash: String::new(),
        salt: String::new(),
        spin: 0,
        legacy: None,
        sheet: true,
        objects: false,
        scenarios: false,
        perms: ProtPerms::select_only(),
    });
    app.wb.dirty = false;

    let err_fill = assert_unchanged(&mut app, |a| {
        run(a, |p| {
            p.mode = CleanMode::FillBlanks;
            p.fill_strategy = FillStrategy::Down;
        })
    });
    assert!(err_fill.contains("保护") || err_fill.contains("锁定"), "{err_fill}");

    let err_ins = assert_unchanged(&mut app, |a| {
        run(a, |p| {
            p.mode = CleanMode::InsertRows;
            p.insert_mode = InsertSubMode::EveryNRows;
        })
    });
    assert!(err_ins.contains("保护"), "{err_ins}");

    let err_del = assert_unchanged(&mut app, |a| {
        run(a, |p| {
            p.mode = CleanMode::DeleteRows;
            p.delete_cond = DeleteCondKind::ColBlank;
            p.delete_col = 0;
        })
    });
    assert!(err_del.contains("保护"), "{err_del}");
}

#[test]
fn clean_collab_room_fill_blanks_and_delete_rows_converge_and_multi_insert_rejected() {
    let env = TestEnv::new("clean-collab-room");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        fill(
            &mut a.wb.sheets[0],
            0,
            &[
                &["部门", "金额"],
                &["研发", "10"],
                &["", "0"],
                &["市场", "20"],
                &["", "0"],
            ],
        );
    }

    // 1. 协作房间批量填充空单元格（纯值）-> 双方收敛，撤销也同步
    host.sel = (1, 0);
    host.sel_end = (4, 0);
    run(&mut host, |p| {
        p.mode = CleanMode::FillBlanks;
        p.fill_strategy = FillStrategy::Down;
        p.copy_number_format = false;
    })
    .unwrap();
    while !host.doc.collab.outbox.is_empty() {
        let _ = host.drain_collab_outbox_frame();
    }
    until(&mut host, &mut guest, |h, g| {
        g.wb.sheet(0).value(2, 0) == Value::text("研发")
            && g.wb.sheet(0).value(4, 0) == Value::text("市场")
            && g.wb.sheet(0).value(2, 0) == h.wb.sheet(0).value(2, 0)
    });
    assert!(host.apply_undo(false), "{}", host.status);
    while !host.doc.collab.outbox.is_empty() {
        let _ = host.drain_collab_outbox_frame();
    }
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(2, 0) == Value::Empty && g.wb.sheet(0).value(4, 0) == Value::Empty
    });

    // 2. 协作房间多处同时插行 -> 明确拒绝且双方均无半提交
    host.sel = (0, 0);
    host.sel_end = (4, 1);
    let err = run(&mut host, |p| {
        p.mode = CleanMode::InsertRows;
        p.insert_mode = InsertSubMode::EveryNRows;
        p.every_n = 1.0;
        p.insert_count_n = 1.0;
    })
    .unwrap_err();
    assert!(err.contains("协作"), "{err}");
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::text("市场"));

    // 3. 协作房间按条件批量删行（不连续两段区间 [(2,2), (4,4)]）-> 经 RoomTxPatch::DeleteRowIntervals 双方收敛
    host.sel = (0, 0);
    host.sel_end = (4, 1);
    run(&mut host, |p| {
        p.mode = CleanMode::DeleteRows;
        p.delete_cond = DeleteCondKind::ColZero;
        p.delete_col = 1;
        p.delete_skip_header = true;
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::text("市场")
            && g.wb.sheet(0).value(2, 0) == Value::text("市场")
            && g.wb.sheet(0).value(3, 0) == Value::Empty
    });
}

#[test]
fn clean_dialog_all_three_tabs_reachable_and_fit_window() {
    let _env = TestEnv::new("clean-tabs-ui");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "金额"], &["研发", "10"], &["", "20"], &["市场", "0"]],
    );
    app.sel = (0, 0);
    app.sel_end = (3, 1);
    app.ribbon_action("RowColClean", &ctx);
    frames_until(&mut app, &ctx, is_ready);
    click(&mut app, &ctx, "批量插行");
    frames_until(&mut app, &ctx, is_ready);
    assert_eq!(clean_panel(&mut app).mode, CleanMode::InsertRows);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t.contains("插入")), "{seen:?}");

    click(&mut app, &ctx, "按条件删行");
    assert_eq!(clean_panel(&mut app).mode, CleanMode::DeleteRows);
    clean_panel(&mut app).delete_cond = DeleteCondKind::ColZero;
    clean_panel(&mut app).delete_col = 1;
    frames_until(&mut app, &ctx, is_ready);
    let seen = draw(&mut app, &ctx);
    assert!(seen.iter().any(|t| t == "删除 1 行"), "{seen:?}");
    click(&mut app, &ctx, "删除 1 行");
    assert!(app.dialogs.data.wps_data_dialog.is_none(), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
}

#[test]
fn clean_small_screen_all_modes_keep_footer_visible() {
    let _env = TestEnv::new("clean-small-screen-dpi");
    let ctx = egui::Context::default();
    let mut app = app(&ctx);
    {
        let sh = &mut app.wb.sheets[0];
        sh.set(0, 0, wps_data::text_cell("部门名称超长列标题测试"));
        sh.set(0, 1, wps_data::text_cell("摘要说明"));
        for r in 1..=12u32 {
            let dept = if r % 2 == 1 {
                format!("华东大区第{r}事业部-超长财务核算中心名称展示")
            } else {
                String::new()
            };
            if !dept.is_empty() {
                sh.set(r, 0, wps_data::text_cell(&dept));
            }
            sh.set(
                r,
                1,
                wps_data::text_cell(format!("作废单据-{r:02}-超长业务流水说明文本用于验证截断与滚动条")),
            );
        }
    }
    app.sel = (0, 0);
    app.sel_end = (12, 1);

    fn find_label(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label(s, label)),
            _ => None,
        }
    }

    let check_viewport = |app: &mut SheetApp,
                          ctx: &egui::Context,
                          size: egui::Vec2,
                          expected_ok: &str,
                          tag: &str| {
        let mut draw_at = |a: &mut SheetApp| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            ctx.run(input, |ctx| a.show_wps_data_tools(ctx))
        };
        let _ = draw_at(app);
        let _ = draw_at(app);
        let out = draw_at(app);
        for btn in [expected_ok, "取消"] {
            let (pos, clip) = out
                .shapes
                .iter()
                .find_map(|s| find_label(&s.shape, btn).map(|p| (p, s.clip_rect)))
                .unwrap_or_else(|| {
                    panic!("[{tag} @ {}x{}] 找不到按钮「{btn}」", size.x, size.y)
                });
            assert!(
                clip.contains(pos)
                    && pos.x >= 0.0
                    && pos.y >= 0.0
                    && pos.x < size.x
                    && pos.y < size.y,
                "[{tag} @ {}x{}] 按钮「{btn}」被裁切：pos={pos:?}, clip={clip:?}",
                size.x,
                size.y
            );
        }
    };

    app.ribbon_action("RowColClean", &ctx);
    for (w, h) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        let size = egui::vec2(w, h);

        // 1. FillBlanks (6 preview samples + error banner)
        {
            let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
            let p = d.clean.as_mut().unwrap();
            p.mode = CleanMode::FillBlanks;
            p.fill_strategy = FillStrategy::Down;
            p.error = "示例错误提示：验证小屏高缩放下底部按钮不被裁切".into();
            p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
            app.dialogs.data.wps_data_dialog = Some(d);
        }
        check_viewport(&mut app, &ctx, size, "填充 6 格", "FillBlanks+err");

        // 2. InsertRows (OnKeyChange + 6 samples + error banner)
        {
            let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
            let p = d.clean.as_mut().unwrap();
            p.mode = CleanMode::InsertRows;
            p.insert_mode = InsertSubMode::OnKeyChange;
            p.insert_key_col = 0;
            p.insert_count_key = 1.0;
            p.error = "示例错误提示：验证小屏插行模式底部按钮可见".into();
            p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
            app.dialogs.data.wps_data_dialog = Some(d);
        }
        check_viewport(&mut app, &ctx, size, "插入 11 行", "InsertRows+err");

        // 3. DeleteRows (ColTextMatch — tallest form with condition + col + match + text + checkboxes + 6 samples + error banner)
        {
            let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
            let p = d.clean.as_mut().unwrap();
            p.mode = CleanMode::DeleteRows;
            p.delete_cond = DeleteCondKind::ColTextMatch;
            p.delete_col = 1;
            p.text_match_kind = TextMatchKind::StartsWith;
            p.match_needle = "作废单据".into();
            p.delete_skip_header = true;
            p.invert_delete = false;
            p.error = "示例错误提示：验证最复杂删行表单在小屏高缩放下底部按钮可见".into();
            p.settle(&app.split_view(), app.sheet_idx, app.sel, &app.sel_rects());
            app.dialogs.data.wps_data_dialog = Some(d);
        }
        check_viewport(&mut app, &ctx, size, "删除 12 行", "DeleteRows+ColTextMatch+err");
    }
}
