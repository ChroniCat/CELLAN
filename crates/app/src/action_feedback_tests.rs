use super::*;
use crate::{SheetApp, i18n, test_env::TestEnv, theme};
use eframe::egui::{self, Pos2, Rect, Vec2};

#[test]
fn refused_actions_are_never_classified_as_plain_info() {
    for text in [
        "请先选中一个数据透视表",
        "剪贴板是空的",
        "工作表受保护：选中区域含锁定单元格，只能在未锁定区域编辑",
        "工作表保护未允许设置所选行或列的格式",
        "粘贴内容过大（单次最多支持 50 万个单元格）",
        "选区内没有可见单元格（筛选隐藏行已保留）",
        "目标条件格式已更改，请重新粘贴",
        "协作主持人版本较旧，请升级后重试",
        "正在后台构建公式依赖索引，请稍后再试",
        "正在编辑单元格，已取消后台粘贴",
        "拒绝：删除行",
        "至少保留一张工作表",
        "区域太小，无法筛选",
        "工作表已受保护，该单元格已锁定，无法编辑",
        "李四 正在编辑 C5，请稍后",
        "先把光标放在表格里",
    ] {
        assert_eq!(classify(text), StatusLevel::Warn, "{text}");
    }
}

#[test]
fn successes_mentioning_errors_are_not_red() {
    for text in [
        "已清除 3 个错误值单元格",
        "已重置本表忽略的错误",
        "已隐藏「导入失败清单」；视图 → 取消隐藏 可以恢复",
        "已设置 A1:A9 拒绝录入重复值",
        "已取消保存",
        "已删除 2 个空列（协作期间不支持结构撤销）",
        "正在等待宿主确认插删操作",
        "格式刷（连续）：点选或拖选目标区域，Esc 结束",
        "重算结果已过期（期间有单元格值编辑），已丢弃",
        "文档已切换，格式刷已取消",
        "正在后台导出 SVG，请稍候…",
        "在线 3 人",
    ] {
        assert_eq!(classify(text), StatusLevel::Info, "{text}");
    }
    assert_eq!(classify("导出失败：磁盘已满"), StatusLevel::Error);
    assert_eq!(classify("无法读取原图片数据"), StatusLevel::Error);
}

struct Harness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
}

impl Harness {
    fn new() -> Self {
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        theme::set_current_theme(theme::AppTheme::Light);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        Self { ctx, app, frame: eframe::Frame::_new_kittest() }
    }

    fn run(&mut self, time: f64, events: Vec<egui::Event>) -> egui::FullOutput {
        let Self { ctx, app, frame } = self;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app.as_mut(), ctx, frame),
        )
    }

    /// 只看表格上方的弹出提示，不算状态栏里的同一条文字。
    fn toast(out: &egui::FullOutput) -> Option<(String, Pos2)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, Pos2)>) {
            match shape {
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos)),
                egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        out.shapes.iter().for_each(|s| visit(&s.shape, &mut texts));
        texts.into_iter().find(|(t, p)| t.contains("请先选中") && p.y < 725.0)
    }
}

fn key_press() -> Vec<egui::Event> {
    vec![egui::Event::Key {
        key: egui::Key::F24,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]
}

#[test]
fn refused_command_shows_toast_every_time_and_background_message_does_not() {
    let _env = TestEnv::new("action-feedback-toast");
    let mut h = Harness::new();
    let _ = h.run(1.0, vec![]);

    // 没有用户操作时，后台消息只进状态栏。
    h.app.status = "请先选中一个数据透视表".into();
    assert!(Harness::toast(&h.run(2.0, vec![])).is_none());
    h.app.status = "就绪".into();
    let _ = h.run(3.0, vec![]);

    let ctx = h.ctx.clone();
    let _ = h.run(10.0, key_press());
    h.app.ribbon_action("RefreshPivot", &ctx);
    assert_eq!(h.app.status, "请先选中一个数据透视表");
    let _ = h.run(10.1, vec![]);
    assert!(Harness::toast(&h.run(10.6, vec![])).is_some(), "没有执行的命令要在表格上方说明原因");
    assert!(Harness::toast(&h.run(20.0, vec![])).is_none(), "提示到时自动消失");

    // 同样的操作再来一次，文字没变也要重新提示。
    let _ = h.run(30.0, key_press());
    h.app.ribbon_action("RefreshPivot", &ctx);
    let _ = h.run(30.1, vec![]);
    assert!(Harness::toast(&h.run(30.6, vec![])).is_some(), "重复触发也要有反应");
}

/// 快捷键处理完会从事件列表移除，帧末仍要认得出这是用户操作。
#[test]
fn refused_shortcut_shows_toast_even_though_its_key_was_consumed() {
    let _env = TestEnv::new("action-feedback-shortcut");
    let mut h = Harness::new();
    let si = h.app.sheet_idx;
    h.app.wb.sheets[si].set(0, 0, sheetcore::Cell { value: sheetcore::Value::Number(1.0), formula: None });
    h.app.wb.sheets[si].protection = Some(Default::default());
    for i in 0..4 {
        let _ = h.run(1.0 + f64::from(i) * 0.1, vec![]);
    }
    let mut delete = key_press();
    if let egui::Event::Key { key, .. } = &mut delete[0] {
        *key = egui::Key::Delete;
    }
    let _ = h.run(20.0, delete);
    assert!(h.app.status.contains("受保护"), "{}", h.app.status);
    let _ = h.run(20.1, vec![]);
    let out = h.run(20.6, vec![]);
    let shown = out.shapes.iter().any(|s| {
        matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "撤销保护…")
    });
    assert!(shown, "按 Delete 被拒绝时要弹出提示和下一步按钮");
}

#[test]
fn next_step_only_offered_when_it_can_help() {
    let mut sheet = sheetcore::Sheet::new("Sheet1");
    let protected = "工作表受保护，无法更改数据验证";
    assert_eq!(next_step(protected, &sheet), None);
    sheet.protection = Some(Default::default());
    assert_eq!(next_step(protected, &sheet), Some(UNPROTECT));
    assert_eq!(next_step("工作簿结构受保护，无法新建工作表", &sheet), None);
    let filtered = "目标区域包含筛选隐藏行，请先取消筛选后再执行分列";
    assert_eq!(next_step(filtered, &sheet), None);
    sheet.hidden_rows.insert(4);
    assert_eq!(next_step(filtered, &sheet), Some(CLEAR_FILTER));
}

#[test]
fn background_output_text_never_offers_actions_on_the_current_sheet() {
    let env = TestEnv::new("output-no-action");
    let _display_guard = env.chinese_controls();
    for (filename, action) in [("清除筛选前.pdf", "清除筛选"), ("工作表受保护.pdf", "撤销保护…")] {
        let mut h = Harness::new();
        let _ = h.run(1.0, vec![]);
        let uid = h.app.doc_uid;
        let (tx, rx) = std::sync::mpsc::channel();
        h.app.app.outputs.register_pdf(uid, &h.app.wb, env.path(filename), rx).unwrap();
        h.app.open_in_new_tab(Default::default());
        assert_ne!(uid, h.app.doc_uid);
        use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
        for (row, value) in [(1, 30.), (2, 8.)] {
            h.app.wb.sheet_mut(0).set(row, 0, sheetcore::Cell {
                value: sheetcore::Value::Number(value), formula: None,
            });
        }
        let mut filter = Filter::new(0, 0, 2, 0);
        filter.criteria.insert(0, Criterion::new(CmpOp::Gt, "15"));
        h.app.wb.apply_filter_for_range(0, filter.range, Some(filter)).unwrap();
        assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 1);
        h.app.wb.sheet_mut(0).protection = Some(Default::default());
        h.app.sel = (1, 0);
        h.app.sel_end = h.app.sel;
        let _ = h.run(2.0, key_press());
        tx.send(Err("输出目标已变化".into())).unwrap();
        h.app.poll_async_ui_jobs();
        assert!(h.app.status.contains(filename));
        assert!(next_step(&h.app.status, h.app.wb.sheet(0)).is_some());
        let _ = h.run(2.1, vec![]);
        let has_button = |out: &egui::FullOutput| out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == action)
        });
        let out = h.run(2.6, vec![]);
        assert!(!has_button(&out), "action inferred from {filename}");
        assert!(h.app.app.status_history.iter().any(|x| x.text.contains(filename)));
        assert_eq!(h.app.undo.depth(), (0, 0));
        let _ = h.run(3.0, key_press());
        h.app.set_status_warn(if action == "撤销保护…" {
            "工作表受保护，无法更改数据验证"
        } else {
            "目标区域包含筛选隐藏行，请先取消筛选后再执行分列"
        });
        let _ = h.run(3.1, vec![]);
        assert!(has_button(&h.run(3.6, vec![])));
    }
}

#[test]
fn toast_next_step_button_opens_the_existing_command_without_touching_the_grid() {
    let _env = TestEnv::new("action-feedback-next-step");
    let mut h = Harness::new();
    let _ = h.run(1.0, vec![]);
    let si = h.app.sheet_idx;
    h.app.wb.sheets[si].protection = Some(Default::default());
    let sel = h.app.sel;
    let _ = h.run(2.0, key_press());
    h.app.status = "工作表受保护，无法更改数据验证".into();
    let _ = h.run(2.1, vec![]);
    let out = h.run(2.6, vec![]);
    let pos = out
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == "撤销保护…" => {
                Some(Rect::from_min_size(t.pos, t.galley.size()).center())
            }
            _ => None,
        })
        .last()
        .expect("受保护提示要带下一步按钮");
    let _ = h.run(2.7, vec![egui::Event::PointerMoved(pos)]);
    for (time, pressed) in [(2.8, true), (2.9, false)] {
        let _ = h.run(time, vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }]);
    }
    assert_eq!(h.app.sel, sel, "点按钮不能改动背后的选区");
    assert!(
        h.app.dialogs.security.protect_dlg.as_ref().is_some_and(|d| d.unprotect),
        "应打开撤销保护窗口"
    );
}

#[test]
fn refused_messages_are_english_in_english_ui() {
    let _env = TestEnv::new("action-feedback-en");
    i18n::set_current_lang(i18n::AppLang::EnUs);
    let has_cjk = |s: &str| s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    for text in [
        "请先选中一个数据透视表",
        "剪贴板是空的",
        "工作表「销售」受保护：目标区域含锁定单元格，不能清除内容",
        "工作表已受保护，不允许插入行",
        "工作簿结构受保护，无法新建工作表",
        "选区内没有可见单元格（筛选隐藏行已保留）",
        "已打开并自动同步外部链接：a.xlsx（共 12 个非空单元格）",
        "已打开并重算完成（12 个非空单元格）",
    ] {
        assert!(!has_cjk(&i18n::tr_status(text)), "{text}");
    }
    i18n::set_current_lang(i18n::AppLang::ZhCn);
}

#[cfg(test)]
#[test]
fn chart_insert_uses_the_visible_current_range_or_refuses() {
    use sheetcore::{Cell, Value, charts::ChartKind};
    let env = TestEnv::new("translated-wizard");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for (n, mode) in [
        "direct",
        "reanalyze",
        "invalid",
        "invalid-reanalyze",
        "untouched",
    ]
    .into_iter()
    .enumerate()
    {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        let sh = h.app.wb.sheet_mut(0);
        for (c, a, b) in [(0, "Revenue", 300.), (3, "Refunds", 12.)] {
            sh.set(
                0,
                c,
                Cell {
                    value: Value::text("Month"),
                    formula: None,
                },
            );
            sh.set(
                0,
                c + 1,
                Cell {
                    value: Value::text(a),
                    formula: None,
                },
            );
            for r in 1..=2 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::text(if r == 1 { "Jan" } else { "Feb" }),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    c + 1,
                    Cell {
                        value: Value::Number(b * r as f64),
                        formula: None,
                    },
                );
            }
        }
        h.app.sel = (0, 0);
        h.app.sel_end = (2, 1);
        let mut t = 0.;
        let mut draw = |h: &mut Harness, v: Vec<egui::Event>| {
            t += 0.035;
            let modifiers = if let Some(egui::Event::Key { modifiers, .. }) = v.first() {
                *modifiers
            } else {
                egui::Modifiers::NONE
            };
            h.ctx.run(
                egui::RawInput {
                    time: Some(t),
                    modifiers,
                    events: v,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1620., 1000.))),
                    ..Default::default()
                },
                |c| eframe::App::update(h.app.as_mut(), c, &mut h.frame),
            )
        };
        for _ in 0..4 {
            let _ = draw(&mut h, vec![]);
        }
        h.app.open_chart_create_wizard(Some(ChartKind::Column));
        let find = |o: &egui::FullOutput, label: &str| {
            o.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .last()
        };
        let point = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let state = |h: &Harness, label: &str| {
            let wizard = h
                .app
                .chart_studio
                .wizard
                .as_ref()
                .map(|w| (&w.source_text, w.source_rect, &w.preview_chart.source_range));
            println!(
                "{mode} {label} wizard={wizard:?} status={} history={:?}",
                h.app.status,
                h.app.undo.depth()
            );
        };
        for _ in 0..10 {
            let _ = draw(&mut h, vec![]);
        }
        state(&h, "open");
        if mode != "untouched" {
            let o = draw(&mut h, vec![]);
            let pos = find(&o, "A1:B3").expect("focus range input");
            let _ = draw(&mut h, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(&mut h, point(pos, pressed));
            }
            for pressed in [true, false] {
                let _ = draw(
                    &mut h,
                    vec![egui::Event::Key {
                        key: egui::Key::A,
                        physical_key: None,
                        modifiers: egui::Modifiers {
                            command: true,
                            ctrl: true,
                            ..Default::default()
                        },
                        repeat: false,
                        pressed,
                    }],
                );
            }
            let new = if mode.starts_with("invalid") {
                "badrange"
            } else {
                "D1:E3"
            };
            let _ = draw(&mut h, vec![egui::Event::Text(new.to_string())]);
            let o = draw(&mut h, vec![]);
            assert!(find(&o, new).is_some());
            assert_eq!(h.app.chart_studio.wizard.as_ref().unwrap().source_text, new);
            state(&h, "edited");
            if mode.ends_with("reanalyze") {
                let p = find(&o, "重新分析").unwrap();
                let _ = draw(&mut h, vec![egui::Event::PointerMoved(p)]);
                for pressed in [true, false] {
                    let _ = draw(&mut h, point(p, pressed));
                }
                state(&h, "analyzed");
            }
        }
        let o = draw(&mut h, vec![]);
        let p = find(&o, "插入图表").expect("insert action");
        let dirty = h.app.wb.dirty;
        let history = h.app.undo.depth();
        let _ = draw(&mut h, vec![egui::Event::PointerMoved(p)]);
        for pressed in [true, false] {
            let _ = draw(&mut h, point(p, pressed));
        }
        for _ in 0..5 {
            let _ = draw(&mut h, vec![]);
        }
        state(&h, "insert");

        let invalid = mode.starts_with("invalid");
        let check = |wb: &sheetcore::Workbook| {
            let charts = &wb.sheet(0).charts;
            if invalid {
                assert!(charts.is_empty());
                return;
            }
            assert_eq!(charts.len(), 1);
            let chart = &charts[0];
            assert_eq!(chart.series.len(), 1);
            let series = &chart.series[0];
            let (name, source, values, amounts) = if mode == "untouched" {
                ("Revenue", "!$A$1:$B$3", "!$B$2:$B$3", [300., 600.])
            } else {
                ("Refunds", "!$D$1:$E$3", "!$E$2:$E$3", [12., 24.])
            };
            assert!(
                chart.source_range.ends_with(source),
                "{}",
                chart.source_range
            );
            assert_eq!(series.name, name);
            assert!(series.val_ref.ends_with(values));
            assert_eq!(series.vals, amounts);
        };
        check(&h.app.wb);
        if invalid {
            assert_eq!((h.app.undo.depth(), h.app.wb.dirty), (history, dirty));
            assert_eq!(
                h.app.chart_studio.wizard.as_ref().unwrap().source_text,
                "badrange"
            );
        } else {
            assert_eq!(h.app.undo.depth(), (history.0 + 1, 0));
            assert!(h.app.chart_studio.wizard.is_none());
            h.app.do_undo(false);
            assert!(h.app.wb.sheet(0).charts.is_empty());
            h.app.do_undo(true);
            check(&h.app.wb);
        }
        let path = env.path(&format!("chart-{n}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &h.app.wb).unwrap();
        check(&sheetcore::xlsx::load(&path).unwrap());
    }
}

fn clear_filter_button(out: &egui::FullOutput) -> Option<Pos2> {
    out.shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Text(t)
                if t.galley.text() == i18n::pick("清除筛选", "Clear Filter") && t.pos.y > 490. =>
            {
                Some(Rect::from_min_size(t.pos, t.galley.size()).center())
            }
            _ => None,
        })
        .last()
}

struct RestoreAppearance(i18n::AppLang, theme::AppTheme);
impl Drop for RestoreAppearance {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
        theme::set_current_theme(self.1);
    }
}

#[test]
fn session_edge_filter_toast_cannot_clear_another_table_on_the_same_sheet() {
    use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
    use sheetcore::table::Table;
    let env = TestEnv::new("toast-table-target");
    env.sc("SC_AUTO_SHARE", "0");
    let _restore = RestoreAppearance(i18n::current_lang(), theme::current_theme());
    for action in ["switch", "same", "other-table", "changed-table", "advanced"] {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        for top in [0, 7] {
            let sh = h.app.wb.sheet_mut(0);
            for (i, v) in [0., 25., 10., 30., 50.].into_iter().enumerate() {
                sh.set(top + i as u32, 0, sheetcore::Cell { value: sheetcore::Value::Number(v), formula: None });
            }
            let mut f = Filter::new(top, 0, top + 4, 1);
            if top == 7 {
                sh.tables.push(Table {
                    name: "Records".into(),
                    display: "Records".into(),
                    range: f.range,
                    columns: vec!["amount".into(), "key".into()],
                    header_row: true,
                    filter: Some(Box::new(f.clone())),
                    ..Default::default()
                });
            } else if action == "advanced" {
                continue;
            }
            f.criteria.insert(0, Criterion::new(CmpOp::Gt, "15"));
            h.app.wb.apply_filter_for_range(0, f.range, Some(f)).unwrap();
        }
        if action == "advanced" {
            let sh = h.app.wb.sheet_mut(0);
            sh.in_place_advanced_filter = true;
            sh.hidden_rows.insert(2);
        }
        assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 2);
        let row = if action.contains("table") { 8 } else { 1 };
        h.app.sel = (row, 0);
        h.app.sel_end = (row + 2, 0);
        for i in 0..4 {
            h.run(1. + i as f64 / 10., vec![]);
        }
        h.run(2., key_press());
        h.app.ribbon_action("MergeCells", &h.ctx);
        h.run(2.1, vec![]);
        let pos = clear_filter_button(&h.run(2.5, vec![]))
            .unwrap_or_else(|| panic!("{action}: {}", h.app.status));
        let depth = h.app.undo.depth();
        if action == "changed-table" {
            // Identical visible rows, same generation, different applied criterion.
            let table = &mut h.app.wb.sheet_mut(0).tables[0];
            table.filter.as_mut().unwrap().criteria.insert(0, Criterion::new(CmpOp::Gt, "18"));
        } else {
            let dest = if action == "switch" { "A9" } else if row == 8 { "B9" } else { "B2" };
            h.app.goto_ref_from_dialog(dest).unwrap();
        }
        h.run(2.7, vec![egui::Event::PointerMoved(pos)]);
        for (time, pressed) in [(2.8, true), (2.9, false)] {
            h.run(time, vec![egui::Event::PointerButton {
                pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
            }]);
        }
        h.run(3., vec![]);
        let sh = h.app.wb.sheet(0);
        let reject = matches!(action, "switch" | "changed-table");
        assert_eq!(sh.hidden_rows.len(), if reject { 2 } else { 1 }, "{action}");
        assert_eq!(sh.hidden_rows.contains(&9), action != "other-table", "{action}");
        assert_eq!(h.app.undo.depth().0, depth.0 + usize::from(!reject), "{action}");
        if !reject {
            h.app.do_undo(false);
            assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 2);
        }
    }
}

#[test]
fn filter_toast_action_expires_when_the_target_or_criteria_change() {
    let _env = TestEnv::new("ocr-toast08");
    let _restore = RestoreAppearance(i18n::current_lang(), theme::current_theme());
    for case in ["current", "sheet", "book", "changed", "same-mask"] {
        let mut h = Harness::new();
        let ctx = h.ctx.clone();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        if h.app.wb.sheets.len() < 2 {
            h.app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        }
        for i in 0..2 {
            let sh = h.app.wb.sheet_mut(i);
            for (r, val) in [0., 10., 30., 50.].into_iter().enumerate() {
                sh.set(
                    r as u32,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(val),
                        formula: None,
                    },
                );
            }
            let mut f = sheetcore::sort_filter::Filter::new(0, 0, 3, 0);
            f.criteria.insert(
                0,
                sheetcore::sort_filter::Criterion::new(
                    sheetcore::sort_filter::CmpOp::Gt,
                    if i == 0 { "15" } else { "35" },
                ),
            );
            sh.filter = Some(f.clone());
            sh.hidden_rows = f.hidden_rows(sh).into();
        }
        h.app.sel = (1, 0);
        h.app.sel_end = (3, 0);
        for j in 0..5 {
            let _ = h.run(1. + j as f64 * 0.1, vec![]);
        }
        let _ = h.run(2., key_press());
        h.app.ribbon_action("MergeCells", &ctx);
        let _ = h.run(2.1, vec![]);
        let _ = h.run(2.4, vec![]);

        assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 1);
        assert_eq!(h.app.wb.sheet(1).hidden_rows.len(), 2);
        assert!(clear_filter_button(&h.run(2.5, vec![])).is_some(), "{}", h.app.status);
        let original = h.app.doc_uid;
        if case == "sheet" {
            let cmd = egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            };
            let _ = h.run(
                2.6,
                vec![egui::Event::Key {
                    key: egui::Key::PageDown,
                    pressed: true,
                    physical_key: None,
                    repeat: false,
                    modifiers: cmd,
                }],
            );
            assert_eq!(h.app.sheet_idx, 1);
        } else if case == "book" {
            h.app.open_in_new_tab(std::path::PathBuf::new());
            assert_ne!(h.app.doc_uid, original);
            let sh = h.app.wb.sheet_mut(0);
            for (r, val) in [0., 10., 30., 50.].into_iter().enumerate() {
                sh.set(
                    r as u32,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(val),
                        formula: None,
                    },
                );
            }
            let mut f = sheetcore::sort_filter::Filter::new(0, 0, 3, 0);
            f.criteria.insert(
                0,
                sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "35"),
            );
            sh.filter = Some(f.clone());
            sh.hidden_rows = f.hidden_rows(sh).into();
        } else if case == "same-mask" {
            // The criterion changes but the hidden rows and edit counters
            // stay the same. The action must still check its exact filter.
            let sh = h.app.wb.sheet_mut(0);
            sh.filter.as_mut().unwrap().criteria.insert(
                0,
                sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "18"),
            );
        } else if case == "changed" {
            let sh = h.app.wb.sheet_mut(0);
            let before = sh.filter.clone();
            let hidden = sh.hidden_rows.clone();
            let dirty = sh.filter_dirty;
            let mut f = before.clone().unwrap();
            f.criteria.insert(
                0,
                sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "35"),
            );
            sh.filter = Some(f.clone());
            sh.hidden_rows = f.hidden_rows(sh).into();
            assert!(
                h.app
                    .record_sheet_filter_undo("更改筛选", before, hidden, dirty, false)
            );
        }
        let depth = h.app.undo.depth();
        let _ = h.run(2.7, vec![]);
        let out = h.run(2.8, vec![]);
        if let Some(pos) = clear_filter_button(&out) {
            let _ = h.run(2.9, vec![egui::Event::PointerMoved(pos)]);
            for (tm, pressed) in [(3., true), (3.1, false)] {
                let _ = h.run(
                    tm,
                    vec![egui::Event::PointerButton {
                        pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            let _ = h.run(3.3, vec![]);
        }
        let n = h.app.wb.sheet(h.app.sheet_idx).hidden_rows.len();
        if case == "current" {
            assert_eq!(n, 0);
            assert_eq!(h.app.undo.depth().0, depth.0 + 1);
            h.app.do_undo(false);
            assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 1);
        } else if case == "same-mask" {
            assert_eq!(n, 1);
            assert_eq!(h.app.undo.depth(), depth);
            assert_eq!(
                h.app.wb.sheet(0).filter.as_ref().unwrap().criteria[&0],
                sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "18"),
            );
        } else {
            assert_eq!(n, 2, "{case}");
            assert_eq!(h.app.undo.depth(), depth);
            if case == "book" {
                h.app.switch_tab(0);
                assert_eq!(h.app.doc_uid, original);
            }
            if case != "changed" {
                assert_eq!(h.app.wb.sheet(0).hidden_rows.len(), 1);
            }
        }
        assert_eq!(h.app.wb.sheet(1).hidden_rows.len(), 2);
    }
}

#[cfg(test)]
mod preserve {
    use super::*;
    use crate::audit_history_tests as h;
    use crate::test_env::FixtureSheets;
    use sheetcore::{Value, Workbook, xlsx};
    use std::path::Path;

    fn click(
        a: &mut SheetApp,
        ctx: &egui::Context,
        paint: fn(&mut SheetApp, &egui::Context),
        labels: &[&str],
    ) {
        use egui::Event as E;
        fn find(s: &egui::Shape, names: &[&str]) -> Option<Pos2> {
            match s {
                egui::Shape::Text(t) if names.iter().any(|name| t.galley.text() == *name) => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                egui::Shape::Vec(v) => v.iter().find_map(|x| find(x, names)),
                _ => None,
            }
        }
        let mut frame = |events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1800., 1300.))),
                    events,
                    ..Default::default()
                },
                |ctx| paint(a, ctx),
            )
        };
        for _ in 0..6 {
            let _ = frame(vec![]);
        }
        let o = frame(vec![]);
        let p = o
            .shapes
            .iter()
            .find_map(|s| find(&s.shape, labels))
            .expect("dialog button");
        let _ = frame(vec![E::PointerMoved(p)]);
        for pressed in [true, false] {
            let _ = frame(vec![
                E::PointerMoved(p),
                E::PointerButton {
                    pos: p,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
    }

    fn local(a: &mut SheetApp) {
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.prefs.name_onboarded = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
    }

    #[test]
    fn numeric_and_annual_1482_no_change_retains_exclusion_total_and_history() {
        use sheetcore::pivot::{Agg, GroupBy};
        use sheetcore::pivot_engine::{PivotTableModel, source_member_key};
        use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
        let env = TestEnv::new("preserve-1482");
        env.sc("SC_AUTO_SHARE", "0");
        let _guard = env.chinese_controls();
        for date in [false, true] {
            for confirm in [false, true] {
                let p = env.path(&format!("group-{date}-{confirm}.xlsx"));
                let mut h = Harness::new();
                let a = &mut h.app;
                local(a);
                a.wb = Workbook::new_blank();
                a.wb.sheets.push(sheetcore::Sheet::new("Report"));
                a.sheet_idx = 1;
                let style = a.wb.styles.intern(sheetcore::style::CellStyle {
                    format: "yyyy-mm-dd".into(),
                    ..Default::default()
                });
                let sh = a.wb.fixture_sheet_mut(0);
                sh.name = "Data".into();
                for (i, name) in ["Region", "Item", "Amount"].into_iter().enumerate() {
                    sh.set(0, i as u32, sheetcore::wps_data::text_cell(name));
                }
                for i in 0..4 {
                    let r = i as u32 + 1;
                    let v = if date {
                        [45292., 45293., 45658., 46023.][i]
                    } else {
                        [2., 5., 12., 25.][i]
                    };
                    sh.set(r, 0, h::num(v));
                    if date {
                        sh.set_style(r, 0, style);
                    }
                    sh.set(r, 1, h::num(r as f64));
                    sh.set(r, 2, h::num(1.));
                }
                let group = if date {
                    GroupBy::Year
                } else {
                    GroupBy::BoundedBucket {
                        start: 0.,
                        end: 30.,
                        step: 10.,
                        auto_start: false,
                        auto_end: false,
                    }
                };
                let mut field = AxisField::plain(0);
                field.group = group.clone();
                let spec = PivotSpec2 {
                    source: (0, 0, 4, 2),
                    rows: vec![field],
                    cols: vec![],
                    values: vec![ValueField {
                        col: 2,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    filters: vec![],
                    layout: PivotLayout::default(),
                };
                let mut model = PivotTableModel::new(
                    "Amounts".into(),
                    "Data".into(),
                    Some(a.wb.sheet(0).identity),
                    1,
                    (0, 0),
                    spec,
                );
                model.options.auto_refresh = false;
                model.options.auto_expand_source = false;
                model.ensure_ext_synced();
                let hidden = source_member_key(a.wb.sheet(0), &a.wb.styles, 4, 0, &group);
                model.options.row_ext[0].hidden_items = vec![hidden.clone()];
                let id = model.id;
                a.wb.pivots.push(model);
                let settle = |a: &mut SheetApp| {
                    h::wait(
                        a,
                        "pivot refresh",
                        |a| a.pivot_ui.bg_rx.is_some(),
                        |a| {
                            a.poll_pivot_model_bg();
                        },
                    )
                };
                assert!(a.recompute_pivot_by_id_checked(id, "seed", false));
                settle(a);
                let check = |w: &Workbook| {
                    let m = &w.pivots[0];
                    assert_eq!(
                        m.options.row_ext[0].hidden_items.as_slice(),
                        std::slice::from_ref(&hidden)
                    );
                    assert_eq!(
                        w.sheet(m.target_sheet).value(m.rect.2, m.rect.3),
                        Value::Number(3.)
                    );
                };
                check(&a.wb);
                a.wb.dirty = false;
                let depth = a.undo.depth();
                a.pivot_ui.active_pivot_id = Some(id);
                a.sel = (0, 0);
                a.sel_end = a.sel;
                a.run_pivot_command("PivotGroupField");
                assert!(a.pivot_ui.group_dialog.is_some());
                click(
                    a,
                    &h.ctx,
                    SheetApp::draw_pivot_group_dialog,
                    if confirm {
                        &["确定", "OK"]
                    } else {
                        &["取消", "Cancel"]
                    },
                );
                settle(a);
                assert!(a.pivot_ui.group_dialog.is_none());
                assert!(!a.wb.dirty);
                assert_eq!(a.undo.depth(), depth);
                check(&a.wb);
                xlsx::save_atomic(&p, &a.wb).unwrap();
                let mut reopened = h::open(&p, "Synthetic");
                local(&mut reopened);
                check(&reopened.wb);
                let id = reopened.wb.pivots[0].id;
                assert!(reopened.recompute_pivot_by_id_checked(id, "after open", false));
                settle(&mut reopened);
                check(&reopened.wb);
            }
        }
    }

    #[test]
    fn edit_1501_does_not_repartition_sparse_reversed_or_shared_sparkline_sources() {
        let env = TestEnv::new("preserve-1501");
        env.sc("SC_AUTO_SHARE", "0");
        let _guard = env.chinese_controls();
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mapping = |w: &Workbook| {
            let mut m = w
                .sheet(0)
                .sparklines
                .iter()
                .map(|s| {
                    (
                        s.r,
                        s.c,
                        s.source_sheet.clone(),
                        s.rect,
                        crate::spark_view::values(w, 0, s),
                    )
                })
                .collect::<Vec<_>>();
            m.sort_by_key(|s| (s.0, s.1));
            m
        };
        for mode in ["plain", "reverse", "shared", "gap", "cancel", "high"] {
            let path = env.path(&format!("spark-{mode}.xlsx"));
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).name = "Sales".into();
            for r in 0..3 {
                for c in 0..3 {
                    w.fixture_sheet_mut(0)
                        .set(r, c, h::num([25., -300., 104.][r as usize]));
                }
            }
            xlsx::save_atomic(&path, &w).unwrap();
            let mut a = h::open(&path, "Synthetic");
            local(&mut a);
            for i in 0..2 {
                let (dest, sr) = match mode {
                    "plain" => (i + 1, i + 1),
                    "shared" => (i + 1, 1),
                    "gap" => (1 + 2 * i, 1 + 2 * i),
                    _ => (i + 1, 2 - i),
                };
                a.ribbon_action("SparkWinLoss", &ctx);
                let mut d = a.dialogs.cell_sheet.spark_dlg.take().unwrap();
                d.source = format!("A{sr}:C{sr}");
                d.location = format!("D{dest}");
                a.spark_commit(&d).unwrap();
            }
            h::save(&mut a);
            assert!(!a.wb.dirty);
            drop(a);
            let mut a = h::open(&path, "Synthetic");
            local(&mut a);
            let prior = mapping(&a.wb);
            assert_eq!(prior.len(), 2);
            if matches!(mode, "reverse" | "cancel" | "high") {
                assert_eq!((prior[0].4[0], prior[1].4[0]), (Some(-300.), Some(25.)));
            }
            let history = a.undo.depth();
            a.sel = (0, 3);
            a.sel_end = (if mode == "gap" { 2 } else { 1 }, 3);
            a.ribbon_action("SparkEdit", &ctx);
            if mode == "high" {
                a.dialogs.cell_sheet.spark_dlg.as_mut().unwrap().high = true;
            }
            click(
                &mut a,
                &ctx,
                SheetApp::spark_dialog,
                if mode == "cancel" {
                    &["取消", "Cancel"]
                } else {
                    &["确定", "OK"]
                },
            );
            assert!(a.dialogs.cell_sheet.spark_dlg.is_none());
            assert_eq!(mapping(&a.wb), prior);
            if mode == "high" {
                assert!(a.wb.sheet(0).sparklines.iter().all(|s| s.high));
                assert_eq!(a.undo.depth().0, history.0 + 1);
            } else {
                assert!(!a.wb.dirty);
                assert_eq!(a.undo.depth(), history);
                h::type_in(&mut a, 8, 8, "17");
            }
            h::save(&mut a);
            assert!(!a.wb.dirty);
            let saved = xlsx::load(&path).unwrap();
            assert_eq!(mapping(&saved), prior);
            if mode == "high" {
                assert!(saved.sheet(0).sparklines.iter().all(|s| s.high));
            }
        }
    }

    #[test]
    fn untouched_1541_title_preserves_redo_and_the_existing_plot_area() {
        verify_title_1541(&["cancel", "confirm"]);
    }

    #[test]
    fn changed_1541_title_writes_the_new_value_without_losing_the_plot_area() {
        verify_title_1541(&["changed"]);
    }

    fn verify_title_1541(modes: &[&str]) {
        use crate::chart_ctx_menu::ChartCtxAction;
        use sheetcore::{chart_engine::build_smart_chart, charts::ChartKind};
        let env = TestEnv::new("preserve-1541");
        env.sc("SC_AUTO_SHARE", "0");
        let _guard = env.chinese_controls();
        let read = |p: &Path, name: &str| {
            String::from_utf8(sheetcore::fixups::read_part_file(p, name).unwrap()).unwrap()
        };
        for undo in [false, true] {
            for &mode in modes {
                let p = env.path(&format!("title-{undo}-{mode}.xlsx"));
                let mut w = Workbook::new_blank();
                let sh = w.fixture_sheet_mut(0);
                sh.name = "Monthly".into();
                sh.set(0, 1, sheetcore::wps_data::text_cell("Revenue"));
                for (r, m) in ["Month", "Jan", "Feb", "Mar"].into_iter().enumerate() {
                    sh.set(r as u32, 0, sheetcore::wps_data::text_cell(m));
                    if r != 0 {
                        sh.set(r as u32, 1, h::num([500., 1200., 333.][r - 1]));
                    }
                }
                let chart = build_smart_chart(
                    w.sheet(0),
                    "Monthly",
                    (0, 0, 3, 1),
                    "Revenue by month",
                    ChartKind::Column,
                    false,
                    Some(&w.styles),
                    w.date_system,
                );
                w.fixture_sheet_mut(0).charts.push(chart);
                w.fixture_sheet_mut(0).charts_dirty = true;
                xlsx::save_atomic(&p, &w).unwrap();
                let part = xlsx::load(&p).unwrap().sheet(0).charts[0].part.clone();
                let raw = read(&p, &part);
                let layout = r#"<c:manualLayout><c:x val="0.12"/><c:y val="0.24"/><c:w val="0.72"/><c:h val="0.44"/></c:manualLayout>"#;
                let table =
                    r#"<c:dTable><c:showHorzBorder val="1"/><c:showKeys val="1"/></c:dTable>"#;
                let raw = raw
                    .replace(
                        "<c:plotArea><c:layout/>",
                        &format!("<c:plotArea><c:layout>{layout}</c:layout>"),
                    )
                    .replace("</c:plotArea>", &format!("{table}</c:plotArea>"));
                assert!(raw.contains(layout) && raw.contains(table));
                sheetcore::patch::append_entry(&p, &part, raw.as_bytes()).unwrap();
                let mut frame = Harness::new();
                frame.app = h::open(&p, "Synthetic");
                local(&mut frame.app);
                frame
                    .app
                    .set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
                let mut time = 0.;
                let mut draw = |frame: &mut Harness, ev| {
                    time += 0.04;
                    frame.run(time, ev)
                };
                for _ in 0..6 {
                    let _ = draw(&mut frame, vec![]);
                }
                if undo {
                    frame
                        .app
                        .apply_chart_ctx_action(0, ChartCtxAction::ToggleLegend);
                    assert!(frame.app.apply_undo(false));
                    assert!(frame.app.undo.depth().1 > 0);
                }
                let state = |a: &SheetApp| {
                    let sh = a.wb.sheet(0);
                    (
                        a.undo.depth(),
                        a.wb.dirty,
                        sh.charts_dirty,
                        sh.charts[0].content_dirty,
                        sh.charts[0].title.clone(),
                    )
                };
                let before = state(&frame.app);
                assert_eq!(before.4, "Revenue by month");
                frame
                    .app
                    .apply_chart_ctx_action(0, ChartCtxAction::EditTitleModal);
                for _ in 0..9 {
                    let _ = draw(&mut frame, vec![]);
                }
                assert!(frame.app.chart_studio.inline_title_modal.is_some());
                if mode == "changed" {
                    let _ = draw(&mut frame, vec![egui::Event::Text(" revised".to_owned())]);
                }
                let out = draw(&mut frame, vec![]);
                let label = if mode == "cancel" { "取消" } else { "确定" };
                let pos = out
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == label => {
                            Some(t.pos + t.galley.size() * 0.5)
                        }
                        _ => None,
                    })
                    .last()
                    .unwrap();
                let _ = draw(&mut frame, vec![egui::Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    let _ = draw(
                        &mut frame,
                        vec![egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        }],
                    );
                }
                for _ in 0..6 {
                    let _ = draw(&mut frame, vec![]);
                }
                assert!(frame.app.chart_studio.inline_title_modal.is_none());
                let current = state(&frame.app);
                if mode == "changed" {
                    assert_ne!(current.4, before.4);
                    assert_eq!(current.0.0, before.0.0 + 1);
                    assert_eq!(current.0.1, 0);
                } else {
                    assert_eq!(current, before);
                    // Force a real save when nothing in the dialog changed.
                    h::type_in(&mut frame.app, 7, 8, "12");
                }
                h::save(&mut frame.app);
                assert!(!frame.app.wb.dirty, "{}", frame.app.status);
                let saved = xlsx::load(&p).unwrap();
                let ch = &saved.sheet(0).charts[0];
                assert_eq!(ch.title, current.4);
                assert_eq!(ch.series[0].vals, vec![500., 1200., 333.]);
                let after = read(&p, &ch.part);
                assert!(after.contains(layout) && after.contains(table));
                if mode != "changed" {
                    assert_eq!(saved.sheet(0).value(7, 8), Value::Number(12.));
                }
            }
        }
    }
}

use crate::test_env::FixtureSheets as _;

#[test]
fn chart_analytics_rejects_nonfinite_band_and_forecast_before_history_or_save() {
    use egui::{Event as E, Modifiers as M};
    use sheetcore::{
        Cell, Value,
        charts::{ChartKind, RefLineMode},
        xlsx,
    };
    let env = TestEnv::new("m2-chart-analytics-finite");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, (band, txt, valid)) in [
        (true, "1e309", false),
        (true, "NaN", false),
        (true, "185", true),
        (false, "NaN", false),
        (false, "1e309", false),
        (false, "7", true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.app.autosave = false;
        h.app.doc.collab.auto_share = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        let s = h.app.wb.fixture_sheet_mut(0);
        for (r, label, val) in [
            (0, "Month", Value::text("Revenue")),
            (1, "Jan", Value::Number(150.)),
            (2, "Feb", Value::Number(300.)),
            (3, "Mar", Value::Number(400.)),
        ] {
            s.set(
                r,
                0,
                Cell {
                    formula: None,
                    value: Value::text(label),
                },
            );
            s.set(
                r,
                1,
                Cell {
                    formula: None,
                    value: val,
                },
            );
        }
        h.app.sel = (0, 0);
        h.app.sel_end = (3, 1);
        let mut t = 0.;
        let mut render = |h: &mut Harness, v: Vec<E>| {
            t += 0.04;
            let modifiers = if let Some(E::Key { modifiers, .. }) = v.first() {
                *modifiers
            } else {
                M::NONE
            };
            h.ctx.run(
                egui::RawInput {
                    time: Some(t),
                    events: v,
                    modifiers,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1620., 1600.))),
                    ..Default::default()
                },
                |ctx| eframe::App::update(h.app.as_mut(), ctx, &mut h.frame),
            )
        };
        for _ in 0..4 {
            let _ = render(&mut h, vec![]);
        }
        h.app.open_chart_create_wizard(Some(ChartKind::Column));
        let chart = h.app.chart_studio.wizard.take().unwrap().preview_chart;
        h.app.insert_chart_in_memory(chart);
        for _ in 0..5 {
            let _ = render(&mut h, vec![]);
        }
        h.app.chart_studio.active_tab = crate::chart_ui::ChartStudioTab::Analytics;
        for _ in 0..8 {
            let _ = render(&mut h, vec![]);
        }
        let find = |o: &egui::FullOutput, needle: &str| {
            o.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.pos.x > 1200. && t.galley.text() == needle => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .last()
                .unwrap_or_else(|| panic!("missing analytics widget: {needle}"))
        };
        let pointer = |pos: Pos2, pressed: bool| E::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: M::NONE,
        };
        let out = render(&mut h, vec![]);
        let label = find(&out, if band { "~" } else { "前推" });
        let pos = label + Vec2::new(if band { 25. } else { 33. }, 0.);
        let _ = render(&mut h, vec![E::PointerMoved(pos)]);
        for down in [true, false] {
            let _ = render(&mut h, vec![pointer(pos, down)]);
        }
        for pressed in [true, false] {
            let _ = render(
                &mut h,
                vec![E::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed,
                    modifiers: M::COMMAND | M::CTRL,
                    repeat: false,
                }],
            );
        }
        let out = render(&mut h, vec![E::Text(txt.into())]);
        let input = if band {
            &h.app.chart_studio.new_ref_high
        } else {
            &h.app.chart_studio.new_tl_forward
        };
        assert_eq!(input, txt);
        let ok = find(&out, if band { "+ 警示带" } else { "+ 添加" });
        let before = (h.app.doc_gen, h.app.undo.depth());
        let _ = render(&mut h, vec![E::PointerMoved(ok)]);
        for down in [true, false] {
            let _ = render(&mut h, vec![pointer(ok, down)]);
        }
        for _ in 0..4 {
            let _ = render(&mut h, vec![]);
        }
        let check = |w: &sheetcore::Workbook, applied: bool| {
            assert_eq!(w.sheet(0).charts.len(), 1);
            let c = &w.sheet(0).charts[0];
            assert_eq!(c.ref_lines.len(), usize::from(band && applied));
            assert_eq!(c.series[0].trendlines.len(), usize::from(!band && applied));
            if applied && band {
                assert!(
                    matches!(c.ref_lines[0].mode,RefLineMode::Band{low,high} if low==80. && high==185.)
                );
            } else if applied {
                assert_eq!(c.series[0].trendlines[0].forward, 7.);
            }
        };
        check(&h.app.wb, valid);
        if !valid {
            assert_eq!((h.app.doc_gen, h.app.undo.depth()), before);
        }
        let p = env.path(&format!("analytic-{i}.xlsx"));
        xlsx::save_atomic(&p, &h.app.wb).unwrap();
        check(&xlsx::load(&p).unwrap(), valid);
        if valid {
            h.app.do_undo(false);
            check(&h.app.wb, false);
            h.app.do_undo(true);
            check(&h.app.wb, true);
        }
    }
}

#[test] // #1547
fn dropped_cell_images_follow_actual_visible_rows_and_preserve_hidden_formulas() {
    use sheetcore::{Cell, Value, Workbook, cell_images::resolve, xlsx};
    let env = TestEnv::new("m2x04-drop");
    env.sc("SC_AUTO_SHARE", "0");
    let paths = [env.path("red.png"), env.path("green.png")];
    let colors = [[250u8, 60, 10, 255], [20, 125, 31, 255]];
    for (path, color) in paths.iter().zip(colors) {
        image::RgbaImage::from_pixel(80, 40, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    for mode in ["normal", "manual", "filter", "zero", "merge", "floating"] {
        let mut h = Harness::new();
        h.app.workspace.has_open_workbook = true;
        h.app.workspace.show_start = false;
        h.app.app.autosave = false;
        h.app.app.prefs.autorecover = false;
        h.app.app.prefs.backup_enabled = false;
        h.app.doc.collab.auto_share = false;
        let sh = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut h.app.wb, 0);
        sh.cols.set(1, 125.);
        for r in 1..=4 {
            sh.rows.set(r, 72.);
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        let keep = matches!(mode, "manual" | "filter" | "zero" | "floating");
        if keep {
            sh.set(
                2,
                1,
                Cell {
                    value: Value::Number(875.),
                    formula: Some("=5*175".into()),
                },
            );
        }
        match mode {
            "manual" => {
                sh.hidden_rows_user.insert(2);
            }
            "filter" => {
                use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
                let mut f = Filter::new(0, 0, 4, 1);
                f.criteria.insert(0, Criterion::new(CmpOp::Ne, "2"));
                sh.hidden_rows = f.hidden_rows(sh).into();
                sh.filter = Some(f);
            }
            "zero" => {
                sh.rows.set(2, 0.);
            }
            "merge" => {
                sh.merge_range(1, 1, 2, 1);
            }
            _ => {}
        }
        crate::cell_shift_band_tests::select(&mut h.app, (1, 1, 1, 1));
        for j in 0..4 {
            let _ = h.run(1. + 0.05 * j as f64, vec![]);
        }
        let mut raw = egui::RawInput {
            time: Some(1.5),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 760.))),
            ..Default::default()
        };
        raw.modifiers.shift = mode != "floating";
        for path in &paths {
            raw.dropped_files.push(egui::DroppedFile {
                path: Some(path.clone()),
                ..Default::default()
            });
        }
        let _ = h.ctx.run(raw, |c| {
            eframe::App::update(h.app.as_mut(), c, &mut h.frame)
        });
        for j in 0..3 {
            let _ = h.run(1.6 + 0.05 * j as f64, vec![]);
        }
        let verify = |w: &Workbook| {
            let sh = w.sheet(0);
            if keep {
                assert_eq!(
                    sh.formula_of(2, 1).unwrap().trim_start_matches('='),
                    "5*175",
                    "{mode}"
                );
                assert_eq!(sh.value(2, 1), Value::Number(875.));
            }
            if mode == "floating" {
                assert_eq!(sh.pictures.len(), 2);
                assert!(sh.formula_of(1, 1).is_none());
                return;
            }
            let second = if mode == "normal" { 2 } else { 3 };
            for (r, expected) in [1, second].into_iter().zip(colors) {
                let f = sh.formula_of(r, 1).unwrap();
                let id = resolve(w, 0, r, 1, f).unwrap().source;
                let img = image::load_from_memory(&w.cell_images[&id].data)
                    .unwrap()
                    .to_rgba8();
                assert_eq!(img.get_pixel(0, 0).0, expected, "{mode} r={r}");
            }
        };
        verify(&h.app.wb);
        let path = env.path(&format!("drop-{mode}.xlsx"));
        xlsx::save_atomic(&path, &h.app.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", path.file_stem().unwrap().to_str().unwrap()),
            &path,
        );
        verify(&xlsx::load(&path).unwrap());
        if mode != "floating" {
            assert_eq!(h.app.undo.depth(), (1, 0));
            assert!(h.app.apply_undo(false));
            assert!(h.app.wb.sheet(0).formula_of(1, 1).is_none());
            if keep {
                assert_eq!(h.app.wb.sheet(0).value(2, 1), Value::Number(875.));
            }
        }
    }
}

#[test] // #1576
fn rotated_embed_preflights_the_visual_cell_before_consuming_the_picture() {
    use sheetcore::{Cell, Value};
    let env = TestEnv::new("m2x04-embed");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    let path = env.path("banner.png");
    image::RgbaImage::from_pixel(80, 20, image::Rgba([0u8, 150, 220, 255]))
        .save(&path)
        .unwrap();
    for (rotated, occupied) in [(false, false), (true, false), (true, true)] {
        let mut h = Harness::new();
        let a = &mut h.app;
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let r = if rotated { 6 } else { 8 };
        if occupied {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                r,
                2,
                Cell {
                    value: Value::Number(42.),
                    formula: Some("=6*7".into()),
                },
            );
        }
        crate::cell_shift_band_tests::select(a, (8, 2, 8, 2));
        a.insert_picture_file(&path);
        if rotated {
            a.pic_rotate_90(0);
        }
        let sh = a.wb.sheet(0);
        let shown = sh.pictures[0].shown_cells(sh);
        assert_eq!((shown.0, shown.1), (r, 2));
        let before = (a.undo.depth(), a.doc_gen, a.wb.cell_images.len());
        if !rotated {
            // Preserve a deterministic direct command control. The overlay can occlude its own
            // unrotated button at this geometry, so do not count an inert frame as a rejection.
            a.pic_embed_in_cell(0);
        } else {
            let mut t = 0.;
            let mut draw = |h: &mut Harness, ev| {
                t += 0.06;
                h.run(t, ev)
            };
            for _ in 0..5 {
                let _ = draw(&mut h, vec![]);
            }
            let labels = |out: &egui::FullOutput| {
                out.shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(text) => Some((
                            text.galley.text().to_owned(),
                            text.pos + text.galley.size() * 0.5,
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let pos = labels(&draw(&mut h, vec![]))
                .into_iter()
                .filter(|(s, _)| s == "嵌入单元格")
                .map(|(_, p)| p)
                .last()
                .unwrap();
            let _ = draw(&mut h, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(
                    &mut h,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            if occupied {
                for _ in 0..4 {
                    let _ = draw(&mut h, vec![]);
                }
                let rendered = labels(&draw(&mut h, vec![]));
                let msg = rendered
                    .iter()
                    .map(|(s, _)| s.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    msg.contains("C7") && msg.contains("6*7"),
                    "no evidence of an overwrite prompt: {msg}"
                );
                let cancel = rendered.iter().find(|(s, _)| s == "取消").unwrap().1;
                let _ = draw(&mut h, vec![egui::Event::PointerMoved(cancel)]);
                for pressed in [true, false] {
                    let _ = draw(
                        &mut h,
                        vec![egui::Event::PointerButton {
                            pos: cancel,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        }],
                    );
                }
                let after = labels(&draw(&mut h, vec![]));
                assert!(!after.iter().any(|(s, _)| s == "取消"));
            }
        }
        let a = &mut h.app;
        if occupied {
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.cell_images.len()), before);
            assert_eq!(a.wb.sheet(0).pictures.len(), 1);
            assert_eq!(
                a.wb.sheet(0)
                    .formula_of(r, 2)
                    .unwrap()
                    .trim_start_matches('='),
                "6*7"
            );
        } else {
            assert!(a.wb.sheet(0).pictures.is_empty());
            assert!(
                a.wb.sheet(0)
                    .formula_of(r, 2)
                    .is_some_and(|f| f.contains("DISPIMG"))
            );
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).pictures.len(), 1);
            assert_eq!(a.wb.sheet(0).value(r, 2), Value::Empty);
        }
    }
}

#[test]
fn picture_acceptance_uses_only_the_unchanged_visual_anchor_and_rechecks_the_picture() {
    use sheetcore::{Cell, Value};
    let env = TestEnv::new("m2x04-picture-accept");
    let _language = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("band.png");
    image::RgbaImage::from_pixel(80, 20, image::Rgba([0u8, 150, 220, 255]))
        .save(&path)
        .unwrap();
    for change in ["none", "new-input", "new-picture"] {
        let mut h = Harness::new();
        let a = &mut h.app;
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
            6,
            2,
            Cell {
                value: Value::Number(42.),
                formula: Some("=6*7".into()),
            },
        );
        crate::cell_shift_band_tests::select(a, (8, 2, 8, 2));
        a.insert_picture_file(&path);
        a.pic_rotate_90(0);
        let prior = (a.undo.depth(), a.doc_gen, a.wb.cell_images.len());
        a.request_pic_embed(0);
        assert!(a.dialogs.collab_chart_app.embed_prompt.is_some());
        let mut t = 0.;
        let mut frame = |h: &mut Harness, events| {
            t += 0.06;
            h.run(t, events)
        };
        for _ in 0..5 {
            let _ = frame(&mut h, vec![]);
        }
        let accept = frame(&mut h, vec![])
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "覆盖" => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("occupied target requires explicit acceptance");
        let _ = frame(&mut h, vec![egui::Event::PointerMoved(accept)]);
        let _ = frame(
            &mut h,
            vec![egui::Event::PointerButton {
                pos: accept,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        // Fixture change between press/release without an artificial generation bump.
        if change == "new-input" {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut h.app.wb, 0).set(
                6,
                2,
                Cell {
                    value: Value::Number(91.),
                    formula: None,
                },
            );
        }
        if change == "new-picture" {
            let mut pictures = h.app.wb.sheet(0).pictures.clone();
            pictures[0].name.push_str(" changed");
            h.app.wb.preview_sheet_pictures(0, pictures);
        }
        let _ = frame(
            &mut h,
            vec![egui::Event::PointerButton {
                pos: accept,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let a = &mut h.app;
        assert!(a.dialogs.collab_chart_app.embed_prompt.is_none());
        if change == "none" {
            assert_eq!(a.undo.depth().0, prior.0.0 + 1);
            assert!(a.wb.sheet(0).pictures.is_empty());
            assert!(
                a.wb.sheet(0)
                    .formula_of(6, 2)
                    .is_some_and(|f| f.contains("DISPIMG"))
            );
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).pictures.len(), 1);
            assert_eq!(
                a.wb.sheet(0)
                    .formula_of(6, 2)
                    .unwrap()
                    .trim_start_matches('='),
                "6*7"
            );
        } else {
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.cell_images.len()), prior);
            assert_eq!(a.wb.sheet(0).pictures.len(), 1);
            if change == "new-input" {
                assert_eq!(a.wb.sheet(0).value(6, 2), Value::Number(91.));
            } else {
                assert!(a.wb.sheet(0).pictures[0].name.ends_with(" changed"));
                assert_eq!(
                    a.wb.sheet(0)
                        .formula_of(6, 2)
                        .unwrap()
                        .trim_start_matches('='),
                    "6*7"
                );
            }
        }
    }
}
