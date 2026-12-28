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
