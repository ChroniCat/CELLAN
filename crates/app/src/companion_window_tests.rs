//! 不锁表格的窗口、选项窗口布局与图表功能区的真实操作回归。
use crate::{SheetApp, i18n, test_env::TestEnv, theme};
use eframe::egui::{self, Key, Pos2, Rect, Vec2, accesskit::Role};
use sheetcore::cf::{CfBlock, CfKind, CfRule};

struct Harness {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    time: f64,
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
        let mut h = Self { ctx, app, frame: eframe::Frame::_new_kittest(), time: 1.0 };
        h.settle();
        h
    }

    fn run(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.time += 0.2;
        let Self { ctx, app, frame, time } = self;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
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
