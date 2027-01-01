//! 「二维/一维表互转」从功能区入口到预览、提交、撤销、保存重开与真实 TCP 协作的端到端回归。

use super::reshape::{ReshapeMode, ReshapePanel, ReshapeTarget};
use super::split_tests::{click, draw, fill, frames_until};
use super::*;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Workbook};
use sheetcore::style::CellStyle;
use sheetcore::table_reshape::{AggFunc, BlankFill, ColumnOrder};

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn open_reshape(app: &mut SheetApp, ctx: &egui::Context) -> ToolsDialog {
    app.ribbon_action("TableReshape", ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    d.reshape.as_mut().unwrap().settle(&app.split_view());
    d
}

fn run_reshape(
    app: &mut SheetApp,
    ctx: &egui::Context,
    edit: impl FnOnce(&mut ReshapePanel),
) -> Result<(), String> {
    let mut d = open_reshape(app, ctx);
    let panel = d.reshape.as_mut().unwrap();
    edit(panel);
    panel.settle(&app.split_view());
    app.start_reshape(panel)?;
    let output = panel.job.take().unwrap().wait()?;
    app.commit_reshape(d.document, output)
        .map_err(|e| e.to_string())
}

fn panel(app: &SheetApp) -> &ReshapePanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .reshape
        .as_ref()
        .unwrap()
}

fn names(wb: &Workbook) -> Vec<&str> {
    wb.sheets.iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn reshape_unpivot_real_clicks_commits_single_undo_and_roundtrips_xlsx() {
    let env = TestEnv::new("reshape-unpivot-clicks");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "销售".into();
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["部门", "产品", "1月", "2月", "3月", "合计"],
            &["市场", "A", "100", "200", "300", "600"],
            &["市场", "B", "150", "", "250", "400"],
            &["研发", "A", "80", "90", "100", "270"],
            &["合计", "", "330", "290", "650", "1270"],
        ],
    );
    let money_sid = app.wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    for r in 1..=3 {
        for c in 2..=4 {
            app.wb.sheets[0].set_style(r, c, money_sid);
        }
    }
    let undo_before = app.undo.depth().0;

    app.ribbon_action("TableReshape", &ctx);
    frames_until(&mut app, &ctx, |a| panel(a).preview_ready(&a.split_view()));
    assert_eq!(panel(&app).id_cols, vec![0, 1]);
    let seen = draw(&mut app, &ctx);
    assert!(
        seen.iter().any(|t| t.contains("输出 8 行 × 4 列")),
        "missing unpivot preview summary: {seen:?}"
    );
    assert!(
        seen.iter().any(|t| t.contains("已排除末尾合计列")),
        "missing trailing total exclusion hint: {seen:?}"
    );

    click(&mut app, &ctx, "生成逆透视表");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());

    assert_eq!(names(&app.wb), ["销售", "销售-逆透视"]);
    assert_eq!(app.undo.depth().0, undo_before + 1);
    assert!(app.wb.dirty);

    let check = |wb: &Workbook| {
        let out = &wb.sheets[1];
        assert_eq!(out.used_bounds(), Some((0, 0, 8, 3)));
        assert_eq!(out.value(0, 0), Value::text("部门"));
        assert_eq!(out.value(0, 2), Value::text("项目"));
        assert_eq!(out.value(0, 3), Value::text("数值"));
        assert_eq!(out.value(1, 0), Value::text("市场"));
        assert_eq!(out.value(1, 2), Value::text("1月"));
        assert_eq!(
            sheetcore::style::format_cell_display(out, &wb.styles, wb.date_system, 1, 3),
            "100.00"
        );
        assert_eq!(out.freeze, Some((1, 0)));
        assert!(out.cols.size(0) >= 72.0);
    };
    check(&app.wb);

    // 单步撤销与重做
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    app.do_undo(true);
    assert_eq!(app.wb.sheets.len(), 2);
    check(&app.wb);

    // XLSX 保存重开往返
    let path = env.path("unpivot.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(names(&reopened), ["销售", "销售-逆透视"]);
    check(&reopened);
}

#[test]
fn reshape_pivot_expand_real_clicks_live_sum_formulas_and_join_text() {
    let env = TestEnv::new("reshape-pivot-clicks");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "流水".into();
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["部门", "科目", "金额", "经手人"],
            &["市场", "差旅", "100", "张三"],
            &["市场", "差旅", "200", "李四"],
            &["市场", "差旅", "300", "张三"],
            &["市场", "办公", "50", "王五"],
            &["研发", "办公", "80", "赵六"],
        ],
    );
    let undo_before = app.undo.depth().0;

    app.ribbon_action("TableReshape", &ctx);
    frames_until(&mut app, &ctx, |a| panel(a).preview_ready(&a.split_view()));
    click(&mut app, &ctx, "一维表转二维表（交叉展开）");
    frames_until(&mut app, &ctx, |a| {
        let p = panel(a);
        p.mode == ReshapeMode::PivotExpand && p.preview_ready(&a.split_view())
    });
    let seen = draw(&mut app, &ctx);
    assert!(
        seen.iter().any(|t| t.contains("2 行组 × 2 列")),
        "missing pivot preview summary: {seen:?}"
    );

    click(&mut app, &ctx, "生成交叉表");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());

    assert_eq!(names(&app.wb), ["流水", "流水-交叉表"]);
    assert_eq!(app.undo.depth().0, undo_before + 1);

    let check_sum = |wb: &Workbook| {
        let out = &wb.sheets[1];
        assert_eq!(out.value(0, 0), Value::text("部门"));
        assert_eq!(out.value(0, 1), Value::text("差旅"));
        assert_eq!(out.value(0, 2), Value::text("办公"));
        assert_eq!(out.value(0, 3), Value::text("合计"));
        assert_eq!(out.value(1, 1), Value::Number(600.0));
        assert_eq!(out.value(1, 3), Value::Number(650.0));
        assert_eq!(out.formula_of(1, 3), Some("=SUM(B2:C2)"));
        assert_eq!(out.value(3, 3), Value::Number(730.0));
        assert_eq!(out.formula_of(3, 3), Some("=SUM(D2:D3)"));
        assert_eq!(out.freeze, Some((1, 0)));
    };
    check_sum(&app.wb);

    // XLSX 保存重开保留公式与值
    let path = env.path("pivot_expand.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    check_sum(&reopened);

    // 文本拼接（去重）+ 按名称排序
    app.switch_sheet_view(0);
    run_reshape(&mut app, &ctx, |p| {
        p.mode = ReshapeMode::PivotExpand;
        p.agg = AggFunc::JoinText;
        p.value_field = Some(3);
        p.join_sep = "、".into();
        p.join_dedup = true;
        p.col_order = ColumnOrder::ByName;
        p.add_row_total = false;
        p.add_col_total = false;
        p.output_name = "经手人汇总".into();
    })
    .unwrap();
    let joined = app.wb.sheets.last().unwrap();
    assert_eq!(joined.name, "经手人汇总");
    assert_eq!(joined.value(1, 2), Value::text("张三、李四"));
    assert!(joined.formula_of(1, 2).is_none());

    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 2);
}

#[test]
fn reshape_to_new_workbook_opens_tab_and_leaves_source_untouched() {
    let _env = TestEnv::new("reshape-new-wb");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "1月", "2月"], &["市场", "10", "20"], &["研发", "30", "40"]],
    );
    app.wb.dirty = false;
    let (tabs, uid, depth) = (app.workspace.tabs.len(), app.doc_uid, app.undo.depth());

    run_reshape(&mut app, &ctx, |p| {
        p.target = ReshapeTarget::Workbook;
        p.output_name = "长表输出".into();
    })
    .unwrap();

    assert_eq!(app.workspace.tabs.len(), tabs + 1);
    assert_ne!(app.doc_uid, uid);
    assert_eq!(names(&app.wb), ["长表输出"]);
    assert_eq!(app.wb.sheets[0].used_bounds(), Some((0, 0, 4, 2)));
    assert!(app.wb.dirty && app.wb.path.is_none());

    // 切回源标签确认源工作簿完全未被修改。
    let _ = depth;
    crate::doc_io::tabs::switch_tab(&mut *app, 0);
    assert_eq!(app.doc_uid, uid);
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(!app.wb.dirty);
}

#[test]
fn reshape_rejects_protected_workbook_foreign_doc_and_preserves_concurrent_styles() {
    let _env = TestEnv::new("reshape-guards");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "1月", "2月"], &["市场", "10", "20"], &["研发", "30", "40"]],
    );

    // 先做一次成功转换并撤销，留下一条可重做历史，验证拒绝路径不破坏重做分支。
    run_reshape(&mut app, &ctx, |_| {}).unwrap();
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    let (depth_before, redo_top) = (app.undo.depth(), app.undo.top_redo_id());
    assert!(redo_top.is_some());

    // 1. 工作簿结构受保护 -> 拒绝启动，且不破坏历史/重做分支。
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection::new_with_password(
        "pw", true, false,
    ));
    let mut d = open_reshape(&mut app, &ctx);
    let p = d.reshape.as_mut().unwrap();
    let err = app.start_reshape(p).unwrap_err();
    assert!(!err.is_empty());
    assert!(p.job.is_none());
    assert_eq!((app.undo.depth(), app.undo.top_redo_id()), (depth_before, redo_top));
    app.wb.protection = None;

    // 2. 文档已切换 -> 拒绝提交旧文档结果。
    let mut d = open_reshape(&mut app, &ctx);
    let p = d.reshape.as_mut().unwrap();
    app.start_reshape(p).unwrap();
    let output = p.job.take().unwrap().wait().unwrap();
    let err = app.commit_reshape(d.document + 1, output).unwrap_err().to_string();
    assert!(err.contains("已切换"), "{err}");
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!((app.undo.depth(), app.undo.top_redo_id()), (depth_before, redo_top));

    // 3. 后台构建期间主工作簿新增了样式 -> 提交时按最新状态换算，绝不覆盖并发样式。
    let mut d = open_reshape(&mut app, &ctx);
    let p = d.reshape.as_mut().unwrap();
    app.start_reshape(p).unwrap();
    let concurrent_sid = app.wb.styles.intern(CellStyle {
        fill: Some([11, 22, 33]),
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 0, concurrent_sid);
    let output = p.job.take().unwrap().wait().unwrap();
    app.commit_reshape(d.document, output).unwrap();
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.styles.get(concurrent_sid).fill, Some([11, 22, 33]));
    assert_eq!(app.wb.sheet(0).style_of(0, 0), concurrent_sid);
}

#[test]
fn reshape_panel_invalidates_on_hidden_row_revisions_and_idle_frames_do_not_rescan() {
    let _env = TestEnv::new("reshape-cache-hidden");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["部门", "1月", "2月"],
            &["市场", "10", "20"],
            &["研发", "30", "40"],
            &["财务", "50", "60"],
        ],
    );
    let mut d = open_reshape(&mut app, &ctx);
    let p = d.reshape.as_mut().unwrap();
    p.visible_only = true;
    p.settle(&app.split_view());
    let initial_work = p.work_counts();

    app.dialogs.data.wps_data_dialog = Some(d);
    for _ in 0..20 {
        let _ = draw(&mut app, &ctx);
    }
    d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.reshape.as_mut().unwrap();
    assert_eq!(p.work_counts(), initial_work, "空闲帧不能重复扫描与统计");

    // 筛选隐藏第 2 行（研发）不推进 cell_revision，仍必须触发重算预览。
    let rev = app.wb.sheet(0).cell_revision();
    app.wb.sheet_mut(0).hidden_rows.insert(2);
    assert_eq!(app.wb.sheet(0).cell_revision(), rev);
    p.settle(&app.split_view());
    assert!(p.work_counts().0 > initial_work.0 && p.work_counts().1 > initial_work.1);
    let Some(Ok(sheetcore::table_reshape::ReshapePreview::Unpivot(prev))) = p.preview() else {
        panic!("expected unpivot preview");
    };
    assert_eq!((prev.input_rows, prev.skipped_hidden, prev.output_rows), (2, 1, 4));

    // 手动隐藏第 3 行（财务）同样必须失效缓存。
    let after_filter = p.work_counts();
    app.wb.sheet_mut(0).hidden_rows_user.insert(3);
    p.settle(&app.split_view());
    assert!(p.work_counts().0 > after_filter.0 && p.work_counts().1 > after_filter.1);
    let Some(Ok(sheetcore::table_reshape::ReshapePreview::Unpivot(prev))) = p.preview() else {
        panic!("expected unpivot preview");
    };
    assert_eq!((prev.input_rows, prev.skipped_hidden, prev.output_rows), (1, 2, 2));
}

#[test]
fn reshape_collab_room_syncs_unpivot_and_pivot_expand_with_undo_redo_and_room_limit() {
    let env = TestEnv::new("reshape-collab-tcp");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        a.wb.sheets[0].name = "数据".into();
        fill(
            &mut a.wb.sheets[0],
            0,
            &[
                &["部门", "1月", "2月"],
                &["市场", "10", "20"],
                &["研发", "30", "40"],
            ],
        );
        a.wb.dirty = false;
    }

    // 1. 房主执行逆透视 -> 双方同步新表，单步撤销与重做均同步。
    run_reshape(&mut host, &ctx, |p| {
        p.output_name = "逆透视表".into();
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.doc.collab.outbox.pending_ops() == 0
            && h.wb.sheets.len() == 2
            && g.wb.sheets.len() == 2
    });
    assert_eq!(guest.wb.sheets[1].name, "逆透视表");
    assert_eq!(guest.wb.sheets[1].value(1, 0), Value::text("市场"));
    assert_eq!(guest.wb.sheets[1].value(1, 2), Value::Number(10.0));
    assert_eq!(guest.wb.sheets[1].freeze, Some((1, 0)));

    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 1 && g.wb.sheets.len() == 1
    });
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });

    // 2. 成员在逆透视表上执行交叉表展开 -> 双方同步带实时 =SUM(...) 的二维表。
    guest.switch_sheet_view(1);
    run_reshape(&mut guest, &ctx, |p| {
        p.mode = ReshapeMode::PivotExpand;
        p.row_keys = vec![0];
        p.col_field = Some(1);
        p.value_field = Some(2);
        p.agg = AggFunc::Sum;
        p.blank_fill = BlankFill::Empty;
        p.add_row_total = true;
        p.add_col_total = true;
        p.output_name = "交叉汇总".into();
    })
    .unwrap();
    until(&mut host, &mut guest, |h, g| {
        g.doc.collab.outbox.pending_ops() == 0
            && h.wb.sheets.len() == 3
            && g.wb.sheets.len() == 3
    });
    for a in [&host, &guest] {
        let piv = &a.wb.sheets[2];
        assert_eq!(piv.name, "交叉汇总");
        assert_eq!(piv.value(1, 3), Value::Number(30.0));
        assert_eq!(piv.formula_of(1, 3), Some("=SUM(B2:C2)"));
        assert_eq!(piv.value(3, 3), Value::Number(100.0));
    }

    // 3. 超过协作房间 200,000 格上限时提前拦截本工作簿输出，但允许输出到新工作簿。
    let mut big = new_app(&ctx);
    let sh = &mut big.wb.sheets[0];
    sh.set(0, 0, wps_data::text_cell("ID"));
    for c in 1..=10u32 {
        sh.set(0, c, wps_data::text_cell(format!("M{c}")));
    }
    // 10,000 rows * 10 unpivot cols = 100,000 output rows * 3 cols = 300,000 cells > 200,000!
    for r in 1..=10_000u32 {
        sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
        for c in 1..=10u32 {
            sh.set(r, c, Cell { value: Value::Number(1.0), formula: None });
        }
    }
    let mut d = open_reshape(&mut big, &ctx);
    let p = d.reshape.as_mut().unwrap();
    let room_view = SplitView {
        room: true,
        ..big.split_view()
    };
    let err = p.start(&room_view).unwrap_err();
    assert!(err.contains("200,000") && err.contains("新工作簿"), "{err}");
    p.target = ReshapeTarget::Workbook;
    p.start(&room_view).unwrap();
    assert!(p.job.take().unwrap().wait().is_ok());
}

#[test]
fn reshape_small_screen_pivot_three_row_keys_join_text_keeps_footer_visible() {
    let _env = TestEnv::new("reshape-small-screen-dpi");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["大区", "部门", "城市", "科目", "经手人"],
            &["华东", "市场", "上海", "差旅", "张三"],
            &["华东", "市场", "上海", "差旅", "李四"],
            &["华南", "研发", "深圳", "办公", "王五"],
        ],
    );
    // 1. 默认 1280x800 桌面视口：Unpivot 整页（含「输出到」「表名」与底部按钮）无需滚动全部可见
    {
        let mut d = open_reshape(&mut app, &ctx);
        d.reshape.as_mut().unwrap().settle(&app.split_view());
        app.dialogs.data.wps_data_dialog = Some(d);
        let run_desktop = |app: &mut SheetApp| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            ctx.run(input, |ctx| app.show_wps_data_tools(ctx))
        };
        let _ = run_desktop(&mut app);
        let _ = run_desktop(&mut app);
        let out = run_desktop(&mut app);
        fn find_desktop_label(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_desktop_label(s, label)),
                _ => None,
            }
        }
        for label in ["本工作簿新工作表", "表名", "生成逆透视表", "取消"] {
            let (pos, clip) = out
                .shapes
                .iter()
                .find_map(|s| find_desktop_label(&s.shape, label).map(|p| (p, s.clip_rect)))
                .unwrap_or_else(|| panic!("1280x800 未找到「{label}」"));
            assert!(
                clip.contains(pos) && pos.y < 800.0 && pos.x < 1280.0,
                "「{label}」在 1280x800 下被裁切或掉到折叠线下：pos={pos:?}, clip={clip:?}"
            );
        }
    }

    // 2. 小屏高缩放（1366x768 @ 125% = 1092x614 与 1280x720 @ 150% = 853x480）+ 3 行标签 + JoinText + 错误条
    fn find_label(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label(s, label)),
            _ => None,
        }
    }

    let open_three_row_pivot = |app: &mut SheetApp| {
        app.dialogs.data.wps_data_dialog = None;
        // Complete initial schema detection first so subsequent settle/render cannot overwrite row_keys/col_field.
        let mut d = open_reshape(app, &ctx);
        {
            let p = d.reshape.as_mut().unwrap();
            p.mode = ReshapeMode::PivotExpand;
            p.row_keys = vec![0, 1, 2];
            p.col_field = Some(3);
            p.value_field = Some(4);
            p.agg = AggFunc::JoinText;
            p.error = "示例错误提示，验证小屏高缩放时底部按钮不被裁切".into();
            p.settle(&app.split_view());
            assert_eq!(p.row_keys, vec![0, 1, 2]);
            assert_eq!(p.col_field, Some(3));
            assert_eq!(p.value_field, Some(4));
            assert!(p.preview_ready(&app.split_view()));
        }
        app.dialogs.data.wps_data_dialog = Some(d);
    };

    let small_frame = |app: &mut SheetApp, w: f32, h: f32, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| app.show_wps_data_tools(ctx))
    };

    let click_small = |app: &mut SheetApp, w: f32, h: f32, out: &egui::FullOutput, btn: &str| {
        let (pos, clip) = out
            .shapes
            .iter()
            .find_map(|s| find_label(&s.shape, btn).map(|p| (p, s.clip_rect)))
            .unwrap_or_else(|| panic!("{w}x{h} 未找到按钮「{btn}」"));
        assert!(
            clip.contains(pos) && pos.y < h && pos.x < w,
            "按钮「{btn}」在 {w}x{h} 下被裁切：pos={pos:?}, clip={clip:?}"
        );
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = small_frame(app, w, h, vec![egui::Event::PointerMoved(pos)]);
        let _ = small_frame(app, w, h, vec![press(true)]);
        let _ = small_frame(app, w, h, vec![press(false)]);
    };

    app.dialogs.data.wps_data_dialog = None;
    let _ = small_frame(&mut app, 1280.0, 800.0, vec![egui::Event::PointerGone]);

    for (w, h) in [(1092.0f32, 614.0f32), (853.0, 480.0)] {
        // 2a. Configure 3 row keys + col_field=3 after initial detection, verify before & after render, click Cancel.
        open_three_row_pivot(&mut app);
        assert_eq!(panel(&app).row_keys, vec![0, 1, 2]);
        assert_eq!(panel(&app).col_field, Some(3));
        let _ = small_frame(&mut app, w, h, vec![]);
        let _ = small_frame(&mut app, w, h, vec![]);
        let out = small_frame(&mut app, w, h, vec![]);
        assert_eq!(
            panel(&app).row_keys,
            vec![0, 1, 2],
            "{w}x{h} 渲染后 3 个行标签不得被自动识别覆盖"
        );
        assert_eq!(
            panel(&app).col_field,
            Some(3),
            "{w}x{h} 渲染后列标题列不得被自动识别覆盖"
        );
        for btn in ["生成交叉表", "取消"] {
            let (pos, clip) = out
                .shapes
                .iter()
                .find_map(|s| find_label(&s.shape, btn).map(|p| (p, s.clip_rect)))
                .unwrap_or_else(|| panic!("{w}x{h} 未找到按钮「{btn}」"));
            assert!(
                clip.contains(pos) && pos.y < h && pos.x < w,
                "按钮「{btn}」在 {w}x{h} 下被裁切：pos={pos:?}, clip={clip:?}"
            );
        }
        click_small(&mut app, w, h, &out, "取消");
        assert!(
            app.dialogs.data.wps_data_dialog.is_none(),
            "{w}x{h} 真实指针点击「取消」应关闭弹窗"
        );
        assert_eq!(app.wb.sheets.len(), 1);
        let _ = small_frame(&mut app, w, h, vec![egui::Event::PointerGone]);

        // 2b. Reopen 3-row-key JoinText config, verify before & after render, click Generate and verify output.
        open_three_row_pivot(&mut app);
        assert_eq!(panel(&app).row_keys, vec![0, 1, 2]);
        assert_eq!(panel(&app).col_field, Some(3));
        let _ = small_frame(&mut app, w, h, vec![]);
        let _ = small_frame(&mut app, w, h, vec![]);
        let out = small_frame(&mut app, w, h, vec![]);
        assert_eq!(panel(&app).row_keys, vec![0, 1, 2]);
        assert_eq!(panel(&app).col_field, Some(3));
        click_small(&mut app, w, h, &out, "生成交叉表");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while app.dialogs.data.wps_data_dialog.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "{w}x{h} 点击「生成交叉表」后等待提交超时：{}",
                app.status
            );
            let _ = small_frame(&mut app, w, h, vec![]);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            app.wb.sheets.len(),
            2,
            "{w}x{h} 真实指针点击「生成交叉表」应生成新交叉表"
        );
        let generated = &app.wb.sheets[1];
        assert_eq!(generated.value(0, 0), Value::text("大区"));
        assert_eq!(generated.value(0, 1), Value::text("部门"));
        assert_eq!(generated.value(0, 2), Value::text("城市"));
        assert_eq!(generated.value(0, 3), Value::text("差旅"));
        assert_eq!(generated.value(0, 4), Value::text("办公"));
        assert_eq!(generated.value(1, 3), Value::text("张三、李四"));
        assert_eq!(generated.value(2, 4), Value::text("王五"));

        app.do_undo(false);
        assert_eq!(app.wb.sheets.len(), 1);
        app.switch_sheet_view(0);
        let _ = small_frame(&mut app, w, h, vec![egui::Event::PointerGone]);
    }
}

#[cfg(test)]
mod m5p2a_r;
