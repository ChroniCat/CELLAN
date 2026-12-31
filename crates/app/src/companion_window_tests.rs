//! 不锁表格的窗口、选项窗口布局与图表功能区的真实操作回归。
use crate::{SheetApp, i18n, test_env::TestEnv, theme};
use eframe::egui::{self, Key, Pos2, Rect, Vec2, accesskit::Role};
use sheetcore::cf::{CfBlock, CfKind, CfRule};

struct Harness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    time: f64,
    screen: Vec2,
}

impl Harness {
    fn new() -> Self {
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        theme::set_current_theme(theme::AppTheme::Light);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        let mut h = Self { ctx, app, frame: eframe::Frame::_new_kittest(), time: 1.0, screen: Vec2::new(1440.0, 900.0) };
        h.settle();
        h
    }

    fn run(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.time += 0.2;
        let Self { ctx, app, frame, time, screen } = self;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, *screen)),
                time: Some(*time),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app.as_mut(), ctx, frame),
        )
    }

    fn settle(&mut self) -> egui::FullOutput {
        for _ in 0..3 {
            let _ = self.run(vec![]);
        }
        self.run(vec![])
    }

    fn click(&mut self, pos: Pos2) -> egui::FullOutput {
        let _ = self.run(vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = self.run(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        self.settle()
    }

    fn key(&mut self, key: Key) -> egui::FullOutput {
        let _ = self.run(vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        self.settle()
    }

    fn rules(&self) -> usize {
        self.app.wb.sheet(0).cf.blocks.iter().map(|b| b.rules.len()).sum()
    }
}

fn node(out: &egui::FullOutput, role: Role, label: &str) -> Option<(Rect, bool)> {
    let tree = out.platform_output.accesskit_update.as_ref()?;
    let n = tree.nodes.iter().map(|(_, n)| n).find(|n| n.role() == role && n.label() == Some(label))?;
    let b = n.bounds()?;
    let rect = Rect::from_min_max(
        Pos2::new(b.x0 as f32, b.y0 as f32),
        Pos2::new(b.x1 as f32, b.y1 as f32),
    );
    Some((rect, n.is_disabled()))
}

fn button(out: &egui::FullOutput, label: &str) -> Pos2 {
    node(out, Role::Button, label).unwrap_or_else(|| panic!("找不到按钮 {label}")).0.center()
}

fn has_text(out: &egui::FullOutput, needle: &str) -> bool {
    fn visit(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Text(t) => t.galley.text().contains(needle),
            egui::Shape::Vec(v) => v.iter().any(|s| visit(s, needle)),
            _ => false,
        }
    }
    out.shapes.iter().any(|s| visit(&s.shape, needle))
}

/// 表格左侧、任何窗口之外的一处单元格。
const GRID: Pos2 = Pos2::new(260.0, 520.0);

#[test]
fn rule_manager_leaves_grid_usable_and_delete_follows_the_last_click() {
    let _env = TestEnv::new("companion-cf-manager");
    let mut h = Harness::new();
    let rule = |v: &str| CfBlock {
        ranges: vec![(0, 0, 9, 0)],
        rules: vec![CfRule {
            kind: CfKind::Expr { formula: format!("A1>{v}"), dxf: 0 },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    };
    h.app.wb.sheet_mut(0).cf.blocks = vec![rule("1"), rule("2")];
    h.app.ribbon_action("CFManager", &h.ctx.clone());
    let out = h.settle();
    assert!(!crate::ui_kit::is_dialog_blocking(&h.ctx), "管理器不应锁住表格");
    let (new_rule, _) = node(&out, Role::Button, "新建规则").expect("管理器已打开");
    assert!(new_rule.left() > 720.0, "管理器应靠右停放，露出左侧数据：{new_rule:?}");

    let before = h.app.sel;
    let _ = h.click(GRID);
    assert_ne!(h.app.sel, before, "管理器打开时仍可点选单元格");
    assert!(h.app.dialogs.cell_sheet.cf_mgr, "点表格不应关掉管理器");
    let picked = h.app.sel;
    let _ = h.key(Key::Delete);
    assert_eq!(h.rules(), 2, "点回表格后按 Delete 不得删除规则");
    let _ = h.key(Key::ArrowDown);
    assert_eq!(h.app.sel, (picked.0 + 1, picked.1), "点回表格后方向键归表格");

    // 点回管理器空白处，按键重新归管理器。
    let sel = h.app.sel;
    let _ = h.click(Pos2::new(new_rule.left() + 200.0, new_rule.top() - 58.0));
    assert_eq!(h.app.sel, sel, "点窗口不得改动选区");
    let _ = h.key(Key::Delete);
    assert_eq!(h.rules(), 1, "管理器激活时 Delete 删除所选规则");
    assert_eq!(h.app.sel, sel);
    let _ = h.key(Key::Escape);
    assert!(!h.app.dialogs.cell_sheet.cf_mgr, "管理器激活时 Esc 关闭窗口");
}

#[test]
fn rule_manager_locks_while_a_rule_is_being_edited() {
    let _env = TestEnv::new("companion-cf-rule-editor");
    let mut h = Harness::new();
    h.app.ribbon_action("CFManager", &h.ctx.clone());
    let out = h.settle();
    let _ = h.click(button(&out, "新建规则"));
    assert!(h.app.dialogs.cell_sheet.cf_rule_dlg.is_some());
    assert!(crate::ui_kit::is_dialog_blocking(&h.ctx), "编辑规则时须锁住管理器和表格");
}

#[test]
fn validation_window_keeps_its_target_when_selection_or_sheet_changes() {
    let _env = TestEnv::new("companion-dv-target");
    let mut h = Harness::new();
    h.app.wb.sheets.push(sheetcore::Sheet::new("明细"));
    h.app.sel = (1, 0);
    h.app.sel_end = (4, 0);
    h.app.open_dv_dialog();
    h.app.dialogs.data.dv_edit.as_mut().unwrap().kind = sheetcore::dv::DvKind::List;
    h.app.dialogs.data.dv_edit.as_mut().unwrap().f1 = "是,否".into();
    let out = h.settle();
    assert!(has_text(&out, "A2:A5"), "窗口须写明规则应用到哪里");
    assert!(node(&out, Role::Button, "改用当前选区").is_none(), "选区未变时不显示多余按钮");

    let out = h.click(GRID);
    assert_ne!(h.app.sel, (1, 0), "窗口打开时仍可点选");
    assert!(has_text(&out, "A2:A5"), "点别处查看数据不得改变应用区域");
    assert!(node(&out, Role::Button, "改用当前选区").is_some());

    assert!(h.app.switch_sheet_view(1));
    let out = h.settle();
    assert!(has_text(&out, "Sheet1!A2:A5") || has_text(&out, "!A2:A5"), "切表后须带上原表名");
    let _ = h.click(button(&out, "确定"));
    assert!(h.app.dialogs.data.dv_edit.is_none(), "确定后关闭窗口");
    assert_eq!(h.app.sheet_idx, 0, "提交后回到应用区域所在的表");
    assert_eq!(h.app.wb.sheet(0).dv.len(), 1);
    assert_eq!(h.app.wb.sheet(0).dv[0].ranges, vec![(1, 0, 4, 0)]);
    assert!(h.app.wb.sheet(1).dv.is_empty(), "不得写到正在查看的表");
    h.app.do_undo(false);
    assert!(h.app.wb.sheet(0).dv.is_empty(), "一次撤销即可还原");
}

#[test]
fn validation_window_refuses_a_target_shifted_by_row_changes() {
    let _env = TestEnv::new("companion-dv-stale");
    let mut h = Harness::new();
    h.app.sel = (5, 0);
    h.app.sel_end = (8, 0);
    h.app.open_dv_dialog();
    h.app.dialogs.data.dv_edit.as_mut().unwrap().kind = sheetcore::dv::DvKind::Whole;
    h.app.dialogs.data.dv_edit.as_mut().unwrap().f1 = "1".into();
    h.app.dialogs.data.dv_edit.as_mut().unwrap().f2 = "9".into();
    let _ = h.settle();
    h.app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 2 });
    let out = h.settle();
    assert!(has_text(&out, "原应用区域已失效"));
    let (ok, disabled) = node(&out, Role::Button, "确定").unwrap();
    assert!(disabled, "坐标已变时不得提交");
    let _ = h.click(ok.center());
    assert!(h.app.wb.sheet(0).dv.is_empty());

    h.app.sel = (7, 0);
    h.app.sel_end = (10, 0);
    let out = h.settle();
    let out = h.click(button(&out, "改用当前选区"));
    assert!(!has_text(&out, "原应用区域已失效"));
    let _ = h.click(button(&out, "确定"));
    assert_eq!(h.app.wb.sheet(0).dv[0].ranges, vec![(7, 0, 10, 0)]);
    assert_eq!(h.app.wb.sheet(0).dv[0].f1, "1", "改区域不得丢掉已填写的规则");
}

#[test]
fn options_window_uses_side_categories_and_keeps_its_size() {
    let _env = TestEnv::new("options-side-categories");
    let mut h = Harness::new();
    h.app.dialogs.collab_chart_app.options_dlg_open = true;
    let out = h.settle();
    let labels = ["常规与主题", "保存与恢复", "公式", "更新与协作", "错误检查"];
    let tabs: Vec<Rect> =
        labels.iter().map(|l| node(&out, Role::Tab, l).unwrap_or_else(|| panic!("缺少 {l}")).0).collect();
    assert!(tabs.windows(2).all(|w| w[0].left() == w[1].left() && w[0].bottom() <= w[1].top()));
    let done = node(&out, Role::Button, "完成").unwrap().0;
    let out = h.click(tabs[2].center());
    assert_eq!(h.app.dialogs.collab_chart_app.options_dlg_tab, 2);
    assert_eq!(node(&out, Role::Button, "完成").unwrap().0, done, "切换分类时窗口不应跳动");
    let _ = h.key(Key::ArrowDown);
    assert_eq!(h.app.dialogs.collab_chart_app.options_dlg_tab, 3, "上下键切换分类");
    let _ = h.key(Key::Escape);
    assert!(!h.app.dialogs.collab_chart_app.options_dlg_open);
}

#[test]
fn chart_tab_changes_type_theme_and_elements_with_undo() {
    use sheetcore::charts::{Chart, ChartKind, ChartThemeId, Series};
    let _env = TestEnv::new("ribbon-chart-elements");
    let mut h = Harness::new();
    let ctx = h.ctx.clone();
    let chart = Chart {
        kind: ChartKind::Column,
        title: "销售".into(),
        legend: true,
        anchor: (1, 1, 14, 7),
        series: vec![Series { name: "一".into(), vals: vec![1.0, 2.0], ..Default::default() }],
        ..Default::default()
    };
    assert_eq!(h.app.insert_chart_in_memory(chart), Some(0));
    let ch = |h: &Harness| h.app.wb.sheet(0).charts[0].clone();
    assert!(h.app.ctl_state("ChartKind:column").checked);

    h.app.ribbon_action("ChartKind:line", &ctx);
    assert_eq!(ch(&h).kind, ChartKind::Line);
    assert!(h.app.ctl_state("ChartKind:line").checked);
    h.app.do_undo(false);
    assert_eq!(ch(&h).kind, ChartKind::Column);

    h.app.ribbon_action("ChartTheme:morandi", &ctx);
    assert_eq!(ch(&h).style.theme, ChartThemeId::Morandi);
    h.app.ribbon_action("ChartTheme:nope", &ctx);
    assert_eq!(ch(&h).style.theme, ChartThemeId::Morandi, "未知代码不得落到默认主题");

    for (id, read) in [
        ("ChartToggleLegend", (|c| c.legend) as fn(&Chart) -> bool),
        ("ChartToggleTitle", |c| !c.title.is_empty()),
        ("ChartToggleGridlines", |c| c.y_axis.show_major_grid),
    ] {
        let was = read(&ch(&h));
        assert_eq!(h.app.ctl_state(id).checked, was, "{id}");
        h.app.ribbon_action(id, &ctx);
        assert_eq!(read(&ch(&h)), !was, "{id}");
        assert_eq!(h.app.ctl_state(id).checked, !was, "{id}");
        h.app.do_undo(false);
        assert_eq!(read(&ch(&h)), was, "{id} 应可撤销");
    }

    // 不适用的元素置灰，不留点了没反应的按钮。
    h.app.ribbon_action("ChartKind:pie", &ctx);
    assert!(!h.app.ctl_state("ChartToggleTrendline").enabled);
    assert!(!h.app.ctl_state("ChartToggleGridlines").enabled);
    h.app.wb.sheet_mut(0).charts[0].is_chartex = true;
    for id in ["ChartTypeMenu", "ChartThemeMenu", "ChartToggleTitle", "ChartToggleLegend"] {
        assert!(!h.app.ctl_state(id).enabled, "只读图表应置灰 {id}");
    }
}

/// 与 `text` 完全相同的可见文字的左上角；被裁掉的不算。
fn text_at(out: &egui::FullOutput, text: &str) -> Vec<Pos2> {
    fn visit(shape: &egui::Shape, clip: Rect, text: &str, found: &mut Vec<Pos2>) {
        match shape {
            egui::Shape::Text(t)
                if t.galley.text() == text && clip.contains_rect(t.visual_bounding_rect().shrink(1.0)) =>
            {
                found.push(t.pos);
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, clip, text, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    out.shapes.iter().for_each(|s| visit(&s.shape, s.clip_rect, text, &mut found));
    found
}

/// 列表里的单元格链接。egui 把可选中的链接登记为文字角色。
fn cell_link(out: &egui::FullOutput, cell: &str) -> Rect {
    node(out, Role::Label, cell).unwrap_or_else(|| panic!("找不到链接 {cell}")).0
}

/// 列表第一行里的按钮（功能区也有同名的“删除”，按表头以下取最靠上的一个）。
fn first_row_button(out: &egui::FullOutput, label: &str) -> Pos2 {
    let header = text_at(out, "引用位置")[0];
    let tree = out.platform_output.accesskit_update.as_ref().unwrap();
    tree.nodes
        .iter()
        .filter(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
        .filter_map(|(_, n)| n.bounds())
        .map(|b| Pos2::new((b.x0 + b.x1) as f32 / 2.0, (b.y0 + b.y1) as f32 / 2.0))
        .filter(|p| p.y > header.y && p.x > header.x)
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .unwrap_or_else(|| panic!("列表里找不到 {label}"))
}

fn name(i: usize) -> (String, Option<usize>, String) {
    (format!("名称_{i:02}"), None, format!("Sheet1!$A${}", i + 1))
}

#[test]
fn name_manager_fits_its_rows_and_keeps_header_and_close_visible() {
    let _env = TestEnv::new("list-name-manager-layout");
    let mut window_heights = Vec::new();
    for (rows, screen) in [
        (4, Vec2::new(1440.0, 900.0)),
        (60, Vec2::new(1440.0, 900.0)),
        (60, Vec2::new(1024.0, 600.0)),
    ] {
        let mut h = Harness::new();
        h.screen = screen;
        h.app.wb.names = (0..rows).map(name).collect();
        h.app.ribbon_action("NameManager", &h.ctx.clone());
        let out = h.settle();
        let header = text_at(&out, "引用位置");
        assert_eq!(header.len(), 1, "{rows} 行、{screen:?}：表头须可见");
        let first = text_at(&out, "Sheet1!$A$1");
        assert_eq!(first.len(), 1, "第一行须可见");
        assert_eq!(first[0].x, header[0].x, "表头与内容左对齐");
        assert_eq!(text_at(&out, "名称_01")[0].x, text_at(&out, "名称")[0].x);
        let close = node(&out, Role::Button, "关闭").unwrap().0;
        assert!(close.bottom() + 12.0 <= screen.y, "关闭按钮须完整可见：{close:?}");
        window_heights.push(close.bottom() - header[0].y);

        if rows > 10 {
            // 滚动列表时表头和关闭按钮都不动。
            let _ = h.run(vec![egui::Event::PointerMoved(first[0] + Vec2::new(10.0, 5.0))]);
            for _ in 0..12 {
                let _ = h.run(vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -400.0),
                    modifiers: egui::Modifiers::NONE,
                }]);
            }
            let out = h.settle();
            assert_eq!(text_at(&out, "名称_59").len(), 1, "应能滚到最后一行");
            assert_eq!(text_at(&out, "引用位置"), header);
            assert_eq!(node(&out, Role::Button, "关闭").unwrap().0, close);
        }
    }
    assert!(window_heights[0] < 520.0, "名称少时窗口应紧凑：{window_heights:?}");
}

#[test]
fn editing_a_defined_name_keeps_the_other_sheets_scope_and_rejects_stale_rows() {
    let _env = TestEnv::new("remote-sheet-name-edit");
    let mut h = Harness::new();
    h.app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    h.app.wb.names = vec![("LocalTax".into(), Some(1), "Other!$A$1".into()), name(2)];
    h.app.ribbon_action("NameManager", &h.ctx.clone());
    let out = h.settle();
    let _ = h.click(first_row_button(&out, "编辑"));
    h.app.dialogs.formula.name_refers = "Other!$B$3".into();
    let out = h.settle();
    // 快速访问工具栏也有“保存”。只点名称管理器表头右下方的按钮。
    let _ = h.click(first_row_button(&out, "保存"));
    assert_eq!(h.app.wb.names[0], ("LocalTax".into(), Some(1), "Other!$B$3".into()));
    let out = h.settle();
    let _ = h.click(first_row_button(&out, "编辑"));
    h.app.wb.names.remove(0);
    let survivors = h.app.wb.names.clone();
    let out = h.settle();
    let _ = h.click(first_row_button(&out, "保存"));
    assert_eq!(h.app.wb.names, survivors);
}

#[test]
fn compact_dialogs_keep_actions_visible_and_enter_respects_cancel_focus() {
    let _env = TestEnv::new("compact-dialog-actions");
    for (cmd, label) in [
        ("delete", "取消"), ("fx", "取消"), ("protect", "确定"),
        ("dedup", "执行"), ("Solver", "关闭"), ("SplitTable", "取消"),
    ] {
        let mut h = Harness::new();
        h.screen = Vec2::new(910.0, 512.0);
        for r in 0..4 {
            h.app.wb.sheet_mut(0).set(r, 0, sheetcore::Cell {
                value: sheetcore::Value::Text(format!("item{r}").into()), formula: None,
            });
        }
        match cmd {
            "delete" => h.app.dialogs.cell_sheet.shift_cells_dlg = Some(crate::ShiftCellsDlg { insert: false, choice: 1 }),
            "fx" => h.app.open_fn_wizard(),
            "protect" => h.app.open_protect_sheet_dialog(),
            "dedup" => h.app.open_dedup_dialog(),
            "SplitTable" => h.app.open_data_tool(cmd),
            _ => h.app.ribbon_action(cmd, &h.ctx.clone()),
        }
        let out = h.settle();
        let (rect, _) = node(&out, Role::Button, label).unwrap_or_else(|| panic!("{cmd}: missing {label}"));
        assert!(Rect::from_min_size(Pos2::ZERO, h.screen).contains_rect(rect), "{cmd} {rect:?}");
        if matches!(cmd, "delete" | "fx") {
            let id = h.ctx.viewport(|v| v.prev_pass.widgets.layers()
                .flat_map(|(_, items)| items)
                .find(|w| w.sense.is_focusable() && w.rect.contains(rect.center()) && w.rect.width() < 180.0)
                .map(|w| w.id)).expect("focusable Cancel");
            h.ctx.memory_mut(|m| m.request_focus(id));
            let before = h.app.undo.depth();
            let _ = h.key(Key::Enter);
            assert!(h.app.dialogs.formula.fn_wizard.is_none());
            assert!(h.app.dialogs.cell_sheet.shift_cells_dlg.is_none());
            assert!(h.app.editing.is_none());
            assert_eq!(h.app.undo.depth(), before);
            assert_eq!(h.app.wb.display_cell(0, 0, 0), "item0");
        }
    }
}

#[test]
fn name_manager_asks_before_deleting_and_keeps_the_edited_entry() {
    let _env = TestEnv::new("list-name-manager-delete");
    let mut h = Harness::new();
    h.app.wb.names = (0..3).map(name).collect();
    h.app.ribbon_action("NameManager", &h.ctx.clone());
    let out = h.settle();
    let out = h.click(first_row_button(&out, "删除"));
    assert_eq!(h.app.wb.names.len(), 3, "第一次点击只要求确认");
    let out = h.click(button(&out, "取消"));
    assert!(node(&out, Role::Button, "确认删除").is_none());
    assert_eq!(h.app.wb.names.len(), 3);

    // 关闭窗口后不保留待确认状态。
    let _ = h.click(first_row_button(&out, "删除"));
    let _ = h.key(Key::Escape);
    assert!(!h.app.dialogs.formula.name_mgr);
    h.app.ribbon_action("NameManager", &h.ctx.clone());
    let out = h.settle();
    assert!(node(&out, Role::Button, "确认删除").is_none(), "重新打开须重新确认");

    // 正在编辑第三个名称时删除第一个，编辑对象不得错位。
    h.app.dialogs.formula.name_edit_idx = Some(2);
    h.app.dialogs.formula.name_new = "名称_02".into();
    h.app.dialogs.formula.name_refers = "Sheet1!$C$9".into();
    let out = h.click(first_row_button(&out, "删除"));
    let _ = h.click(button(&out, "确认删除"));
    let left: Vec<_> = h.app.wb.names.iter().map(|n| n.0.as_str()).collect();
    assert_eq!(left, ["名称_01", "名称_02"]);
    assert_eq!(h.app.dialogs.formula.name_edit_idx, Some(1));
    h.app.do_undo(false);
    assert_eq!(h.app.wb.names.len(), 3, "删除可撤销");
}

#[test]
fn watch_window_columns_line_up_and_scroll_under_a_fixed_header() {
    let _env = TestEnv::new("list-watch-window");
    let mut h = Harness::new();
    for r in 0..80u32 {
        let cell = sheetcore::Cell {
            value: sheetcore::Value::Number(f64::from(r) + 1000.0),
            formula: Some(format!("={r}+1000").into()),
        };
        h.app.wb.sheet_mut(0).set(r, 25, cell);
    }
    h.app.ribbon_action("WatchWindow", &h.ctx.clone());
    let out = h.settle();
    assert!(!crate::ui_kit::is_dialog_blocking(&h.ctx));
    let (formula, value) = (text_at(&out, "公式"), text_at(&out, "值"));
    // “公式”也是功能区页签名，取窗口里最靠下的一处。
    let formula = formula.iter().max_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
    for (f, v) in [("=0+1000", "1000"), ("=3+1000", "1003")] {
        assert_eq!(text_at(&out, f)[0].x, formula.x, "公式列 {f}");
        assert_eq!(text_at(&out, v)[0].x, value[0].x, "值列 {v}");
    }
    let _ = h.run(vec![egui::Event::PointerMoved(text_at(&out, "=3+1000")[0])]);
    for _ in 0..12 {
        let _ = h.run(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -400.0),
            modifiers: egui::Modifiers::NONE,
        }]);
    }
    let out = h.settle();
    assert_eq!(text_at(&out, "=79+1000").len(), 1, "应能滚到最后一行");
    // 半行内容只能露在表头下方。
    let header_bottom = value[0].y + 14.0;
    for s in &out.shapes {
        if let egui::Shape::Text(t) = &s.shape
            && t.galley.text().ends_with("+1000")
            && t.pos.x == formula.x
        {
            assert!(s.clip_rect.top() >= header_bottom, "{:?}", s.clip_rect);
        }
    }
    assert_eq!(text_at(&out, "值"), value);
    let _ = h.click(cell_link(&out, "Z80").center());
    assert_eq!(h.app.sel, (79, 25));
    assert!(h.app.dialogs.formula.watch_open, "跳转后窗口保持打开");
}

#[test]
fn accessibility_checker_stays_open_beside_a_usable_grid() {
    let _env = TestEnv::new("list-a11y-window");
    let mut h = Harness::new();
    h.app.wb.sheets.push(sheetcore::Sheet::new("明细"));
    h.app.wb.sheet_mut(1).merges.push((4, 1, 5, 2));
    h.app.ribbon_action("A11yChecker", &h.ctx.clone());
    let out = h.settle();
    assert!(!crate::ui_kit::is_dialog_blocking(&h.ctx), "检查器不应锁住表格");
    let header = text_at(&out, "建议");
    assert_eq!(header.len(), 1);
    let link = cell_link(&out, "B5");
    assert!(link.left() > 720.0, "应靠右停放：{link:?}");

    let before = h.app.sel;
    let _ = h.click(GRID);
    assert_ne!(h.app.sel, before, "检查器打开时可点选单元格");
    let _ = h.click(link.center());
    assert_eq!((h.app.sheet_idx, h.app.sel), (1, (4, 1)), "点位置跳到对应工作表");
    assert!(h.app.dialogs.review.a11y_open);

    // 增删行后提醒位置可能不准，重新检查后更新。
    h.app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 2 });
    let out = h.settle();
    assert!(has_text(&out, "请重新检查"));
    let out = h.click(button(&out, "重新检查"));
    assert!(!has_text(&out, "请重新检查"));
    let link = cell_link(&out, "B7");

    // 工作表不在了就说明原因，不跳到别的表。
    h.app.wb.sheet_mut(1).name = "改名".into();
    let sel = h.app.sel;
    let _ = h.click(link.center());
    assert_eq!(h.app.sel, sel);
    assert!(h.app.status.contains("已不存在"), "{}", h.app.status);
}

#[test]
fn name_dialog_rejects_incomplete_syntax_without_losing_user_input() {
    let env = TestEnv::new("name-manager-grammar");
    env.sc("SC_AUTO_SHARE", "0");
    struct Restore(i18n::AppLang, theme::AppTheme);
    impl Drop for Restore {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
            theme::set_current_theme(self.1);
        }
    }
    let _restore = Restore(i18n::current_lang(), theme::current_theme());
    for prior in [false, true] {
        for (n, (raw, ok)) in [
            ("=SUM(1+)", false),
            ("=SUM(A1:)", false),
            ("Unknown!$A$1", false),
            ("=SUM(1,,2)", true),
            ("={1;2}", true),
            ("'O''Brien'!$A$1", true),
            ("=$A$1", true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut h = Harness::new();
            h.app.app.autosave = false;
            h.app.doc.collab.auto_share = false;
            h.app.wb.sheets.push(sheetcore::Sheet::new("O'Brien"));
            if prior {
                h.app
                    .wb
                    .names
                    .push(("TotalPrice".into(), None, "Sheet1!$A$1".into()));
                h.app.wb.names_dirty = true;
            }
            let path = env.path(&format!("before-{prior}-{n}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &h.app.wb).unwrap();
            let original = std::fs::read(&path).unwrap();
            h.app.wb = sheetcore::xlsx::load(&path).unwrap();
            let names = h.app.wb.names.clone();
            let before = (h.app.undo.depth(), h.app.wb.dirty);
            h.app.ribbon_action("NameManager", &h.ctx.clone());
            let out = h.settle();
            if prior {
                let _ = h.click(first_row_button(&out, "编辑"));
            }
            h.app.dialogs.formula.name_new = "TotalPrice".into();
            h.app.dialogs.formula.name_refers = raw.into();
            let out = h.settle();
            let submit = if prior { first_row_button(&out, "保存") } else { button(&out, "新建") };
            let _ = h.click(submit);
            assert_eq!(std::fs::read(&path).unwrap(), original);
            let draft = &h.app.dialogs.formula;
            if !ok {
                assert!(!draft.name_err.is_empty(), "{raw}");
                assert_eq!(draft.name_refers, raw);
                assert_eq!(draft.name_new, "TotalPrice");
                assert_eq!(h.app.wb.names, names);
                assert_eq!((h.app.undo.depth(), h.app.wb.dirty), before);
                continue;
            }
            assert!(
                draft.name_err.is_empty() && draft.name_refers.is_empty(),
                "{raw}: {}",
                draft.name_err
            );
            assert_eq!(h.app.undo.depth().0, before.0.0 + 1);
            assert!(h.app.wb.dirty);
            assert_eq!(h.app.wb.names.len(), 1);
            assert_ne!(h.app.wb.names, names);
            assert_eq!(h.app.wb.names[0].0, "TotalPrice");
            h.app.do_undo(false);
            assert_eq!(h.app.wb.names, names);
        }
    }
}

#[test]
fn formula_bar_f4_does_not_lock_a_prefix_of_a_qualified_identifier() {
    use sheetcore::{Cell, Value, xlsx};
    let env = TestEnv::new("fxbar-dotted-name");
    env.sc("SC_AUTO_SHARE", "0");
    struct Restore(i18n::AppLang, theme::AppTheme);
    impl Drop for Restore {
        fn drop(&mut self) {
            i18n::set_current_lang(self.0);
            theme::set_current_theme(self.1);
        }
    }
    let _restore = Restore(i18n::current_lang(), theme::current_theme());
    for (i, (expr, left, f4, after)) in [
        ("=A1.rate", 5, true, "=A1.rate"),
        ("=A1.rate", 5, false, "=A1.rate"),
        ("=A1_rate", 5, true, "=A1_rate"),
        ("=A1", 0, true, "=$A$1"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut h = Harness::new();
        h.app.app.autosave = false;
        h.app.doc.collab.auto_share = false;
        h.app.workspace.has_open_workbook = true;
        h.app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(918.),
                formula: None,
            },
        );
        for n in ["A1.rate", "A1_rate"] {
            assert!(SheetApp::valid_defined_name(n));
            h.app.wb.names.push((n.into(), None, "Sheet1!$A$1".into()));
        }
        h.app.wb.names_dirty = true;
        h.app.sel = (6, 5);
        h.app.sel_end = (6, 5);
        let out = h.settle();
        let pos = out
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .find_map(|(_, node)| {
                if node.label() != Some("编辑栏") {
                    return None;
                }
                let b = node.bounds()?;
                Some(egui::pos2(
                    ((b.x0 + b.x1) / 2.) as f32,
                    ((b.y0 + b.y1) / 2.) as f32,
                ))
            })
            .expect("active formula bar");
        let _ = h.click(pos);
        let _ = h.run(vec![egui::Event::Text(expr.into())]);
        let _ = h.settle();
        for _ in 0..left {
            let _ = h.key(Key::ArrowLeft);
        }
        let draft = h.app.editing.as_ref().unwrap();
        assert_eq!(draft.buf, expr);
        assert_eq!(draft.caret, 3);
        if f4 {
            let _ = h.key(Key::F4);
        }
        assert_eq!(h.app.editing.as_ref().unwrap().buf, after);
        let _ = h.key(Key::Enter);
        assert!(h.app.editing.is_none());
        let p = env.path(&format!("bar-{i}.xlsx"));
        xlsx::save_atomic(&p, &h.app.wb).unwrap();
        let mut b = xlsx::load(&p).unwrap();
        assert_eq!(b.sheet(0).formula_of(6, 5), Some(after));
        assert_eq!(b.sheet(0).value(6, 5), Value::Number(918.));
        sheetcore::formula::recalc_all_force(&mut b);
        assert_eq!(b.sheet(0).value(6, 5), Value::Number(918.));
    }
    for (before, expected, changed) in [("=A1.rate", "=A1.rate", false), ("=A1#", "=$A$1#", true)] {
        let mut draft = before.to_string();
        let caret = crate::formula_edit::references::cycle_formula_ref_at(&mut draft, 3);
        assert_eq!(caret.is_some(), changed);
        assert_eq!(draft, expected);
    }
}

struct NameBoxTestPrefs(i18n::AppLang, theme::AppTheme);
impl Drop for NameBoxTestPrefs {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
        theme::set_current_theme(self.1);
    }
}

fn reopen_name_box_case(env: &TestEnv, local: bool) -> Harness {
    use sheetcore::{Cell, Sheet, Value, Workbook, xlsx};
    let mut w = Workbook::new_blank();
    w.sheets.push(Sheet::new("Other"));
    for c in 0..4 {
        w.sheet_mut(0).set(
            0,
            c,
            Cell {
                value: Value::Number((c + 1) as f64),
                formula: None,
            },
        );
    }
    w.names.push(("Prices".into(), None, "Sheet1!$A$1".into()));
    if local {
        w.names
            .push(("Prices".into(), Some(0), "Sheet1!$B$1".into()));
    }
    w.names
        .push(("solver_test".into(), Some(0), "Sheet1!$C$1".into()));
    w.names
        .push(("hiddenTest".into(), None, "Sheet1!$D$1".into()));
    w.mark_name_hidden("hiddenTest", None);
    w.names_dirty = true;
    let p = env.path(&format!("name-{local}.xlsx"));
    xlsx::save_atomic(&p, &w).unwrap();
    let mut h = Harness::new();
    h.app.app.autosave = false;
    h.app.doc.collab.auto_share = false;
    h.app.workspace.has_open_workbook = true;
    h.app.wb = xlsx::load(&p).unwrap();
    assert!(h.app.wb.is_name_hidden("hiddenTest", None));
    assert!(h.app.wb.is_name_hidden("solver_test", Some(0)));
    h
}

#[test]
fn name_box_hides_explicit_and_solver_names_without_unshadowing_globals() {
    let env = TestEnv::new("name-visibility-cache");
    env.sc("SC_AUTO_SHARE", "0");
    let _prefs = NameBoxTestPrefs(i18n::current_lang(), theme::current_theme());
    let mut h = reopen_name_box_case(&env, true);
    let listed = |a: &SheetApp| {
        crate::frame_pipeline::visible_name_box_entries(&a.wb, a.sheet_idx)
            .into_iter()
            .map(|entry| entry.0)
            .collect::<Vec<_>>()
    };
    let check = |h: &mut Harness, c, label: &str| {
        h.app.sel = (0, c);
        h.app.sel_end = (0, c);
        let _ = h.settle();
        assert_eq!(h.app.editor.name_buf, label);
    };
    let entries = listed(&h.app);
    assert!(
        entries
            .iter()
            .any(|n| n.contains("Prices") && n.contains("$B$1"))
    );
    assert!(
        entries
            .iter()
            .all(|n| !n.contains("hiddenTest") && !n.contains("solver_test"))
    );
    check(&mut h, 1, "Prices");
    let builds = || crate::NAME_BOX_BUILDS.with(|n| n.get());
    let before = builds();
    check(&mut h, 2, "C1");
    check(&mut h, 3, "D1");
    assert_eq!(builds(), before);
    h.app.wb.mark_name_hidden("Prices", Some(0));
    h.app.doc_gen += 1;
    assert!(listed(&h.app).iter().all(|n| !n.contains("Prices")));
    check(&mut h, 1, "B1");
    check(&mut h, 0, "A1");
    assert_eq!(
        builds(),
        before + 1,
        "visibility-only change invalidates the old match once"
    );
    assert!(h.app.switch_sheet_view(1));
    assert!(
        listed(&h.app)
            .iter()
            .any(|n| n.contains("Prices") && n.contains("$A$1"))
    );
    assert!(listed(&h.app).iter().all(|n| !n.contains("hiddenTest")));
    assert!(h.app.switch_sheet_view(0));
    check(&mut h, 2, "C1");
    check(&mut h, 3, "D1");
}

#[test]
fn unchanged_name_box_enter_returns_to_the_exact_displayed_cell() {
    let env = TestEnv::new("name-shadow-enter");
    env.sc("SC_AUTO_SHARE", "0");
    let _prefs = NameBoxTestPrefs(i18n::current_lang(), theme::current_theme());
    for local in [true, false] {
        let mut h = reopen_name_box_case(&env, local);
        for (c, label) in [
            (0, if local { "A1" } else { "Prices" }),
            (1, if local { "Prices" } else { "B1" }),
        ] {
            h.app.sel = (0, c);
            h.app.sel_end = (0, c);
            let out = h.settle();
            let before = h.app.editor.name_buf.clone();
            let pos = out
                .platform_output
                .accesskit_update
                .unwrap()
                .nodes
                .into_iter()
                .find_map(|(_, node)| {
                    if node.label() != Some("名称框") {
                        return None;
                    }
                    let b = node.bounds()?;
                    Some(egui::pos2(
                        ((b.x0 + b.x1) / 2.) as f32,
                        ((b.y0 + b.y1) / 2.) as f32,
                    ))
                })
                .expect("name field");
            let _ = h.click(pos);
            assert!(h.app.editor.name_edit);
            let _ = h.key(Key::Enter);
            assert_eq!(
                (h.app.sheet_idx, h.app.sel, h.app.sel_end),
                (0, (0, c), (0, c)),
                "{before}"
            );
            assert_eq!(before, label);
        }
    }
}
