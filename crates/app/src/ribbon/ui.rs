//! 通用功能区渲染：XML 里的结构 → egui 控件。
//!
//! 只认 MS-CUSTOMUI 的控件种类；具体长什么样沿用 `ui_kit` 里照 Excel 实测
//! 尺寸做的那套：大按钮 76 高、常规按钮 24 高、分组 102 高。
//! 少数 Excel 内置控件（字体框、字号框、B/I/U、颜色按钮）按 id 给出专用外观，
//! 这正是 idMso 语义（Font/FontSize/Bold/FillColor…）。

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Vec2};

use super::{Ctl, Group, Item, LabelCtl, Menu, MenuNode, Node, Size};
use crate::ui_icons::Icon;
use crate::{ui_kit, SheetApp};

/// 弹出层内容：菜单或下拉项。
#[derive(Clone, Debug)]
pub enum PopupKind {
    Menu(Menu),
    Items(Vec<Item>),
}

#[derive(Clone, Debug)]
pub struct Popup {
    pub kind: PopupKind,
    pub pos: egui::Pos2,
    /// 打开时刻：同一帧的这次点击不能立刻把弹层关掉
    pub opened_at: f64,
}

/// 第 2 排「文件 ▾」绿色下拉胶囊按钮（独立渲染以接入自动保存与快速访问栏）。
pub fn tab_file(app: &mut SheetApp, ui: &mut egui::Ui) {
    let Some(t) = app.chrome.ribbon.tabs.first() else { return };
    let disp = crate::i18n::tr_ribbon_label(&t.id, &t.label, false);
    let owned_label;
    let label: &str = if disp == "文件" {
        "文件   "
    } else if disp == "File" {
        "File   "
    } else {
        owned_label = format!("{disp}   ");
        &owned_label
    };
    let keytip_ch = if app.chrome.keytips && app.chrome.keytip_tab.is_none() {
        t.keytip.chars().next()
    } else {
        None
    };
    let layout = ui_kit::layout_tab(ui, label, true);
    let resp = ui_kit::tab_ex(ui, layout, false, true);
    ui_kit::a11y_name(&resp, disp.trim(), true, Some(app.chrome.file_menu_open));
    ui_kit::focus_ring(ui, &resp, resp.rect, 4.0);
    ui_kit::caret(
        ui,
        egui::pos2(resp.rect.right() - 11.0, resp.rect.center().y + 0.5),
        crate::theme::palette().accent,
    );
    if let Some(ch) = keytip_ch {
        let pal = crate::theme::palette();
        let r = resp.rect;
        let b = Rect::from_center_size(
            egui::pos2(r.center().x, r.bottom() - 3.0),
            Vec2::new(16.0, 14.0),
        );
        let fill = if pal.theme == crate::theme::AppTheme::HighContrast {
            pal.text
        } else {
            Color32::from_rgb(38, 43, 52)
        };
        let ink = if pal.theme == crate::theme::AppTheme::HighContrast {
            pal.page_bg
        } else {
            Color32::WHITE
        };
        ui.painter().rect(
            b,
            3.0,
            fill,
            egui::Stroke::new(1.0_f32, pal.card_border),
            egui::StrokeKind::Inside,
        );
        let mut buf = [0u8; 4];
        ui.painter().text(
            b.center(),
            Align2::CENTER_CENTER,
            ch.encode_utf8(&mut buf),
            FontId::proportional(10.0),
            ink,
        );
    }
    if resp.clicked() {
        app.chrome.file_menu_anchor = Some(resp.rect.left_bottom());
        app.chrome.file_menu_open = !app.chrome.file_menu_open;
        app.chrome.ribbon_popup = None;
        app.chrome.ribbon_sub = None;
    }
}

/// 零堆分配借用保护：绘制期间暂移只读 `Ribbon` 到栈字段，利用结构体字段拆分借用消除每帧 `Tab::clone()`，
/// 并在作用域结束（含提前 `return`）时由 `Drop` 无条件归还至 `app.ribbon`。
struct RibbonGuard<'a> {
    app: &'a mut SheetApp,
    ribbon: super::Ribbon,
}

impl<'a> RibbonGuard<'a> {
    #[inline]
    fn new(app: &'a mut SheetApp) -> Self {
        let ribbon = std::mem::take(&mut app.chrome.ribbon);
        Self { app, ribbon }
    }
}

impl Drop for RibbonGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.app.chrome.ribbon = std::mem::take(&mut self.ribbon);
    }
}

/// 上下文功能区页签的统一可见性判定（功能区标签栏、命令主体与命令搜索面板共用，与单一 `CanvasFocus` 真源完全对齐）。
///
/// 当画布上已选中浮层对象（图表 / 形状 / 图片）时，必须隐藏单元格级上下文页签（表工具、迷你图、透视表设计）；
/// 仅当选中的是联动透视图且处于透视表上下文时保留「透视表分析」。
pub(crate) fn context_tab_visible(app: &SheetApp, set_id: &str) -> bool {
    let chart_sel = app.chart_at_sel();
    let chart_selected = chart_sel.is_some();
    let shape_selected = app.shape_at_sel().is_some();
    let pic_selected = app.picture_at_sel().is_some();
    let object_selected = chart_selected || shape_selected || pic_selected;
    let pivot = app.active_pivot().is_some();
    let ext_pivot = !pivot && app.canvas_focus().is_grid() && app.external_pivot_at(app.sel).is_some();
    match set_id {
        "TabSetTableTools" => !object_selected && app.table_at_sel().is_some(),
        "TabSetChartTools" => chart_selected,
        "TabSetSparklineTools" => !object_selected && app.spark_at_sel().is_some(),
        // active_pivot resolves the chart's own binding and rejects stale links.
        "TabSetPivotAnalyze" => (pivot || ext_pivot) && !shape_selected && !pic_selected,
        "TabSetPivotDesign" => !object_selected && pivot,
        "TabSetDrawingTools" => shape_selected,
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RibbonDisplay {
    Full,
    SingleLine,
    TabsOnly,
}

/// 与折叠箭头共用当前状态。仅显示页签时，保留用户上一次展开的布局。
pub(crate) fn display_menu(
    ui: &mut egui::Ui,
    collapsed: bool,
    single_line: bool,
    short_label: bool,
) -> Option<RibbonDisplay> {
    use crate::i18n::pick;
    use RibbonDisplay::*;

    let choices = [
        (Full, pick("完整功能区", "Full ribbon")),
        (SingleLine, pick("单行精简", "Single line")),
        (TabsOnly, pick("仅显示页签", "Tabs only")),
    ];
    let current = if collapsed { 2 } else { usize::from(single_line) };
    let label = if short_label { pick("功能区", "Ribbon") } else { choices[current].1 };
    // 各模式预留相同宽度，避免切换时右上角的其余按钮左右跳动。
    let width = if short_label {
        measure(ui, label, ui_kit::T_BODY)
    } else {
        choices.iter().map(|(_, name)| measure(ui, name, ui_kit::T_BODY)).fold(0.0, f32::max)
    }.ceil() + 30.0;
    let mut picked = None;
    let resp = ui_kit::combo_box_custom(ui, "ribbon_display_mode", label, width, |ui, close| {
        for (mode, name) in choices {
            if ui_kit::combo_option_row(ui, name, mode == choices[current].0, 110.0).clicked() {
                picked = Some(mode);
                *close = true;
            }
        }
    });
    ui_kit::a11y_role(
        &resp,
        pick("功能区显示方式", "Ribbon display"),
        egui::accesskit::Role::ComboBox,
        None,
    );
    resp.on_hover_text(pick(
        "选择功能区显示方式。按 Ctrl+F1 或双击页签可折叠或展开。",
        "Choose a ribbon layout. Press Ctrl+F1 or double-click a tab to collapse or expand.",
    ));
    picked
}

/// Lay out ordinary and contextual tabs in the space left by the two toolbars.
pub fn tabs(app: &mut SheetApp, ui: &mut egui::Ui) {
    // Ctrl+F1 hides the body entirely. The tab row still runs and can release its popups.
    if app.chrome.ribbon_collapsed || app.app.prefs.compact_ribbon {
        track_folded_popup(ui, None);
    }
    if app.chrome.ribbon_collapsed && dismiss_inactive_group(ui, None) {
        app.chrome.ribbon_popup = None;
        app.chrome.ribbon_sub = None;
    }
    let guard = RibbonGuard::new(app);
    let ribbon = &guard.ribbon;
    let app = &mut *guard.app;
    let mut tabs: Vec<_> = ribbon.tabs.iter().enumerate().skip(1).collect();
    for (id, index) in [
        ("TabSetTableTools", 100),
        ("TabSetChartTools", 101),
        ("TabSetSparklineTools", 102),
        ("TabSetPivotAnalyze", 103),
        ("TabSetPivotDesign", 104),
        ("TabSetDrawingTools", 105),
    ] {
        if context_tab_visible(app, id) {
            if let Some(context) = ribbon.context.iter().find(|c| c.set_id == id) {
                tabs.push((index, &context.tab));
            }
        }
    }

    let mut layouts: Vec<_> = tabs.iter()
        .map(|(index, tab)| {
            let lbl = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
            ui_kit::layout_tab(ui, lbl, *index == app.chrome.ribbon_tab)
        })
        .collect();
    let available = ui.available_width();
    // 先把页签两侧各 10pt 的留白匀减至 6pt，再将放不下的页签移入菜单。
    let total = layouts.iter().map(|(_, width)| width).sum::<f32>();
    if total > available && !layouts.is_empty() {
        let trim = ((total - available) / layouts.len() as f32).ceil().min(8.0);
        for (_, width) in &mut layouts {
            *width -= trim;
        }
    }
    let overflow = layouts.iter().map(|(_, width)| width).sum::<f32>() > available;
    let active_width = tabs.iter().position(|(i, _)| *i == app.chrome.ribbon_tab).map_or(0.0, |i| layouts[i].1);
    let mut remaining = available - 28.0 - active_width;
    let mut hidden = Vec::new();
    let mut active_pill: Option<Rect> = None;
    let mut table_ctx_rect: Option<Rect> = None;
    let mut chart_ctx_rect: Option<Rect> = None;
    let mut spark_ctx_rect: Option<Rect> = None;
    let mut pivot_ctx_rect: Option<Rect> = None;
    let mut draw_ctx_rect: Option<Rect> = None;
    for ((i, tab), layout) in tabs.into_iter().zip(layouts) {
        let (_, width) = &layout;
        let active = i == app.chrome.ribbon_tab;
        if overflow && ((active && available < width + 28.0) || (!active && *width > remaining)) {
            hidden.push((i, tab));
            continue;
        }
        if !active {
            remaining -= width;
        }
        let resp = ui
            .push_id(i, |ui| {
                ui_kit::tab_ex_with_indicator(ui, layout, active, !active && i >= 100, false)
            })
            .inner;
        if active {
            active_pill = Some(resp.rect.shrink2(Vec2::new(2.0, 3.0)));
        }
        match i {
            100 => table_ctx_rect = Some(resp.rect),
            101 => chart_ctx_rect = Some(resp.rect),
            102 => spark_ctx_rect = Some(resp.rect),
            103 | 104 => {
                pivot_ctx_rect = Some(match pivot_ctx_rect {
                    Some(r) => r.union(resp.rect),
                    None => resp.rect,
                });
            }
            105 => draw_ctx_rect = Some(resp.rect),
            _ => {}
        }
        let tab_disp = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
        ui_kit::a11y_role(&resp, tab_disp, egui::accesskit::Role::Tab, Some(active));
        ui_kit::tab_focus_ring(ui, &resp, resp.rect.shrink2(Vec2::new(2.0, 3.0)), 5.0, active);
        if app.chrome.keytips && app.chrome.keytip_tab.is_none() {
            if let Some(ch) = tab.keytip.chars().next() {
                let pal = crate::theme::palette();
                let b = Rect::from_center_size(
                    egui::pos2(resp.rect.center().x, resp.rect.bottom() - 3.0),
                    Vec2::new(16.0, 14.0),
                );
                let fill = if pal.theme == crate::theme::AppTheme::HighContrast {
                    pal.text
                } else {
                    Color32::from_rgb(38, 43, 52)
                };
                let ink = if pal.theme == crate::theme::AppTheme::HighContrast {
                    pal.page_bg
                } else {
                    Color32::WHITE
                };
                ui.painter().rect(
                    b,
                    3.0,
                    fill,
                    egui::Stroke::new(1.0_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
                let mut buf = [0u8; 4];
                ui.painter().text(b.center(), Align2::CENTER_CENTER, ch.encode_utf8(&mut buf), FontId::proportional(10.0), ink);
            }
        }
        if resp.clicked() {
            let prior = resp.id.with("collapsed_before_click");
            // egui also counts rapid clicks on adjacent tabs as a double click.
            // The first click of a real double click has already activated this tab.
            let collapse = if resp.double_clicked() && app.chrome.ribbon_tab == i {
                !ui.data(|d| d.get_temp::<bool>(prior)).unwrap_or(app.chrome.ribbon_collapsed)
            } else {
                ui.data_mut(|d| d.insert_temp(prior, app.chrome.ribbon_collapsed));
                false
            };
            select_tab(app, i, collapse);
        }
    }
    // 活动页签底部滑动强调条（阻尼弹簧水平滑行；高对比 / SC_SHOT / 静态单帧测试瞬达；溢出隐藏时清空不误画）
    #[derive(Clone, Copy, Default)]
    struct RibbonTabBarAnim {
        cx: f32,
        vx: f32,
        w: f32,
        vw: f32,
    }
    let pal_tabs = crate::theme::palette();
    let ind_id = ui.make_persistent_id("ribbon_active_tab_indicator");
    if pal_tabs.theme != crate::theme::AppTheme::HighContrast {
        if let Some(pill) = active_pill {
            let target_cx = pill.center().x;
            let target_w = (pill.width() - 14.0).max(12.0);
            let mut anim = ui
                .ctx()
                .data(|d| d.get_temp::<RibbonTabBarAnim>(ind_id))
                .unwrap_or(RibbonTabBarAnim {
                    cx: target_cx,
                    vx: 0.0,
                    w: target_w,
                    vw: 0.0,
                });
            if (anim.cx - target_cx).abs() > 1600.0 {
                anim = RibbonTabBarAnim {
                    cx: target_cx,
                    vx: 0.0,
                    w: target_w,
                    vw: 0.0,
                };
            } else {
                ui_kit::anim_spring(ui.ctx(), &mut anim.cx, &mut anim.vx, target_cx, 28.0, 0.88);
                ui_kit::anim_spring(ui.ctx(), &mut anim.w, &mut anim.vw, target_w, 28.0, 0.88);
            }
            ui.ctx().data_mut(|d| d.insert_temp(ind_id, anim));
            let bar = Rect::from_center_size(
                egui::pos2(anim.cx, pill.bottom() - 1.5),
                Vec2::new(anim.w.max(12.0), 2.0),
            );
            ui.painter().rect_filled(bar, 1.0, pal_tabs.accent);
        } else {
            ui.ctx().data_mut(|d| d.remove_temp::<RibbonTabBarAnim>(ind_id));
        }
    } else {
        ui.ctx().data_mut(|d| d.remove_temp::<RibbonTabBarAnim>(ind_id));
    }
    // 全部 6 组上下文页签顶部细强调条（表工具 100 / 图表工具 101 / 迷你图 102 / 透视表分析+设计 103-104 / 绘图工具 105，含高对比主题）
    for cr in [
        table_ctx_rect,
        chart_ctx_rect,
        spark_ctx_rect,
        pivot_ctx_rect,
        draw_ctx_rect,
    ]
    .into_iter()
    .flatten()
    {
        let bar = Rect::from_min_max(
            egui::pos2(cr.left() + 4.0, cr.top()),
            egui::pos2(cr.right() - 4.0, cr.top() + 2.5),
        );
        ui.painter().rect_filled(bar, 1.25, pal_tabs.accent);
    }
    let menu_id = ui.make_persistent_id("tab_overflow");
    if hidden.is_empty() {
        if ui.memory(|m| m.is_popup_open(menu_id)) {
            ui.memory_mut(|m| m.close_popup());
        }
        return;
    }
    let (_, rect) = ui.allocate_space(Vec2::new(28.0, 24.0));
    let resp = ui.interact(rect, menu_id.with("button"), Sense::click());
    let pal = crate::theme::palette();
    let active_hidden = hidden.iter().find(|(i, _)| *i == app.chrome.ribbon_tab);
    let title = active_hidden.map(|(_, tab)| {
        let lbl = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
        if crate::i18n::is_en() {
            format!("More tabs, current: {lbl}")
        } else {
            format!("更多选项卡，当前页为{lbl}")
        }
    });
    let title = title
        .as_deref()
        .unwrap_or_else(|| crate::i18n::pick("更多选项卡", "More tabs"));
    let resp = resp.on_hover_text(title);
    ui_kit::a11y_name(&resp, title, true, None);
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(menu_id));
    }
    let (selected_fill, selected_ink) = ui_kit::active_tab_colors(pal);
    let ov_hov = ui_kit::anim_hover(
        ui.ctx(),
        resp.id.with("ov_hov"),
        active_hidden.is_none() && (resp.hovered() || ui.memory(|m| m.is_popup_open(menu_id))),
    );
    if active_hidden.is_some() {
        ui.painter().rect_filled(rect, 4.0, selected_fill);
    } else {
        let bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover_on_page, ov_hov);
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 4.0, bg);
        }
    }
    ui_kit::caret(ui, rect.center(), if active_hidden.is_some() { selected_ink } else { pal.text });
    ui_kit::tab_focus_ring(ui, &resp, rect, 4.0, active_hidden.is_some());
    egui::popup_below_widget(ui, menu_id, &resp, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_width(132.0);
        let (popup_fill, popup_ink) = ui_kit::active_dialog_tab_colors(pal);
        ui.visuals_mut().selection.bg_fill = popup_fill;
        ui.visuals_mut().selection.stroke.color = popup_ink;
        for (i, tab) in hidden {
            let active = i == app.chrome.ribbon_tab;
            let disp = crate::i18n::tr_ribbon_label(&tab.id, &tab.label, false);
            let mut label = egui::RichText::new(disp);
            if active {
                label = label.font(ui_kit::medium_in(ui.ctx(), 12.0)).color(popup_ink);
            }
            if ui_kit::selectable_item(ui, active, label).clicked() {
                select_tab(app, i, false);
                ui.memory_mut(|m| m.close_popup());
            }
        }
    });
}

fn select_tab(app: &mut SheetApp, index: usize, collapsed: bool) {
    app.chrome.ribbon_tab = index;
    app.chrome.ribbon_collapsed = collapsed;
    app.chrome.file_menu_open = false;
    app.chrome.ribbon_popup = None;
    app.chrome.ribbon_sub = None;
}

#[derive(Clone, Copy)]
struct RibbonFrameCtx<'a> {
    cur: &'a sheetcore::style::CellStyle,
    a11y: bool,
    mid: bool,
    /// 窄窗密度：小按钮改用最短标签，仍保留文字。
    narrow: bool,
    /// 小图标网格中不画文字，同组保持一致。
    icons_only: bool,
    style_width: Option<f32>,
    font_mixed: bool,
    size_mixed: bool,
}

/// 当前页签的功能区主体。
pub fn body(app: &mut SheetApp, ui: &mut egui::Ui) {
    let commands = egui::UiStackInfo::default().with_tag(crate::ui_icons::RIBBON_COMMANDS);
    ui.scope_builder(egui::UiBuilder::new().ui_stack_info(commands), |ui| command_groups(app, ui));
}

/// 仅允许单行布局复用当前页的原始渲染入口。页签和上下文权限仍由统一功能区决定。
pub trait ActiveRibbonTabHost {
    fn draw_active_ribbon_tab(&mut self, ui: &mut egui::Ui);
}

impl<T: crate::frame_pipeline::FramePipelineHost> ActiveRibbonTabHost for T {
    fn draw_active_ribbon_tab(&mut self, ui: &mut egui::Ui) {
        self.draw_ribbon_body(ui);
    }
}

/// 单行精简功能区所需的窄宿主能力接口（遵循 M6 边界约束，只暴露必要的只读状态与受控动作入口）。
pub trait CompactRibbonHost: ActiveRibbonTabHost {
    fn compact_current_style(&self) -> sheetcore::style::CellStyle;
    fn compact_font_size_mixed(&self) -> (bool, bool) {
        (false, false)
    }
    fn compact_restore_editor_focus(&mut self) {}
    fn compact_ctl_state(&self, id: &str, cur: &sheetcore::style::CellStyle) -> super::CtlState;
    fn compact_is_frozen(&self) -> bool;
    fn compact_is_ai_open(&self, ctx: &egui::Context) -> bool;
    fn compact_run_action(&mut self, action: &str, ctx: &egui::Context);
    fn compact_toggle_ai(&mut self, ctx: &egui::Context);
    fn compact_toggle_color_popup(&mut self, want_font: bool, pos: egui::Pos2);
    fn compact_font_combo_state_mut(&mut self) -> (&mut String, &mut bool, &mut bool);
    fn compact_size_combo_state_mut(&mut self) -> (&mut String, &mut bool, &mut bool);
    fn compact_set_font(&mut self, font: String);
    fn compact_set_font_size(&mut self, size: f32);
}

const SINGLE_LINE_RIBBON: &str = "cellan_single_line_ribbon";

/// 「开始」保留常用工具。其余页签和完整功能区共用 XML 分组、上下文可见性和命令分发。
pub fn draw_compact_ribbon_bar(host: &mut impl CompactRibbonHost, ui: &mut egui::Ui) {
    let mode = egui::UiStackInfo::default().with_tag(SINGLE_LINE_RIBBON);
    ui.scope_builder(egui::UiBuilder::new().ui_stack_info(mode), |ui| {
        host.draw_active_ribbon_tab(ui);
    });
}

#[allow(dead_code)]
fn compact_ribbon_sep(ui: &mut egui::Ui, pal: crate::theme::ThemePalette) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(7.0, 24.0), Sense::hover());
    ui.painter().vline(
        r.center().x,
        (r.top() + 3.0)..=(r.bottom() - 3.0),
        egui::Stroke::new(crate::tokens::stroke::HAIR, pal.chrome_separator()),
    );
}

#[allow(dead_code)]
fn compact_ribbon_icon_btn(
    host: &mut impl CompactRibbonHost,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    state_id: &str,
    action: &str,
    icon: Icon,
    toggle: bool,
    tip: &str,
) {
    let st = host.compact_ctl_state(state_id, rc.cur);
    let enabled = st.enabled;
    let on = toggle && st.checked;
    let resp = ui
        .add_enabled_ui(enabled, |ui| {
            let r = ui_kit::small_on(ui, icon, on, "");
            ui_kit::focus_ring(ui, &r, r.rect, 3.0);
            if r.hovered() || r.contains_pointer() {
                if let Some(dyn_tip) = st.tip.as_deref() {
                    let tr = crate::i18n::tr_dynamic_label(dyn_tip);
                    if !tr.is_empty() {
                        return r.on_hover_text(tr);
                    }
                }
                if !tip.is_empty() {
                    return r.on_hover_text(tip);
                }
            }
            r
        })
        .inner;
    if rc.a11y {
        ui_kit::a11y_name(&resp, tip, enabled, toggle.then_some(on));
        if let Some(dyn_tip) = st.tip.as_deref() {
            let tr = crate::i18n::tr_dynamic_label(dyn_tip);
            if !tr.is_empty() && tr != tip {
                let _ = ui.ctx().accesskit_node_builder(resp.id, |node| node.set_description(tr));
            }
        }
    }
    if resp.clicked() && enabled {
        host.compact_run_action(action, ui.ctx());
    }
}

#[allow(dead_code)]
fn compact_ribbon_color_split(
    host: &mut impl CompactRibbonHost,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    id: &str,
    icon: Icon,
    want_font: bool,
    tip: &str,
) {
    let st = host.compact_ctl_state(id, rc.cur);
    let enabled = st.enabled;
    let swatch = st.swatch.unwrap_or(Color32::from_rgb(128, 128, 128));
    let (mr, ar) = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let main = ui
                .add_enabled_ui(enabled, |ui| ui_kit::color_button(ui, icon, swatch, tip))
                .inner;
            let arrow = ui
                .add_enabled_ui(enabled, |ui| {
                    let r = ui_kit::arrow_glyph_button(
                        ui,
                        Vec2::new(12.0, 24.0),
                        crate::theme::palette().text_weak,
                    );
                    ui_kit::focus_ring(ui, &r, r.rect, 3.0);
                    r
                })
                .inner;
            if enabled && (main.hovered() || arrow.hovered()) {
                let pair = main.rect.union(arrow.rect);
                let pal = crate::theme::palette();
                ui.painter().rect_stroke(
                    pair,
                    4.0,
                    egui::Stroke::new(1.0_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
                ui.painter().line_segment(
                    [
                        egui::pos2(arrow.rect.left(), pair.top() + 3.0),
                        egui::pos2(arrow.rect.left(), pair.bottom() - 3.0),
                    ],
                    egui::Stroke::new(1.0_f32, pal.card_border),
                );
            }
            (main, arrow)
        })
        .inner;
    if rc.a11y {
        ui_kit::a11y_name(&mr, tip, enabled, None);
        let opt = if crate::i18n::is_en() {
            format!("{tip} options")
        } else {
            format!("{tip} 选项")
        };
        ui_kit::a11y_name(&ar, &opt, enabled, None);
    }
    if mr.clicked() && enabled {
        host.compact_run_action(id, ui.ctx());
    }
    if ar.clicked() && enabled {
        host.compact_toggle_color_popup(want_font, ar.rect.left_bottom());
    }
}

#[allow(dead_code)]
fn compact_ribbon_bar_inner(host: &mut impl CompactRibbonHost, ui: &mut egui::Ui) {
    let cur_style = host.compact_current_style();
    let (font_mixed, size_mixed) = host.compact_font_size_mixed();
    let a11y_active = ui_kit::is_accesskit_active(ui.ctx());
    let rc = RibbonFrameCtx {
        cur: &cur_style,
        a11y: a11y_active,
        mid: true,
        style_width: None,
        font_mixed,
        size_mixed,
        narrow: false,
        icons_only: false,
    };
    let pal = crate::theme::palette();
    let row_w = ui.available_width().max(120.0);
    let (bar_rect, _) =
        ui.allocate_exact_size(Vec2::new(row_w, ui_kit::COMPACT_RIBBON_H), Sense::hover());
    let inner_rect = bar_rect.shrink2(Vec2::new(8.0, 0.0));
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row.set_clip_rect(inner_rect.intersect(ui.clip_rect()));
    row.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);

    let reserve_more = 32.0;
    let right_limit = inner_rect.right();
    let mut overflow_groups: Vec<u8> = Vec::new();
    let can_fit = |cur_ui: &egui::Ui, needed: f32, is_last: bool| -> bool {
        let rem = right_limit - cur_ui.cursor().left();
        rem >= needed + if is_last { 0.0 } else { reserve_more }
    };

    // 1. 剪贴板与撤销/重做（Paste / Undo / Redo）
    compact_ribbon_icon_btn(
        host,
        &mut row,
        rc,
        "Paste",
        "Paste",
        Icon::Paste,
        false,
        crate::i18n::pick("粘贴 (Ctrl+V)", "Paste (Ctrl+V)"),
    );
    compact_ribbon_icon_btn(
        host,
        &mut row,
        rc,
        "Undo",
        "Undo",
        Icon::Undo,
        false,
        crate::i18n::pick("撤销 (Ctrl+Z)", "Undo (Ctrl+Z)"),
    );
    compact_ribbon_icon_btn(
        host,
        &mut row,
        rc,
        "Redo",
        "Redo",
        Icon::Redo,
        false,
        crate::i18n::pick("重做 (Ctrl+Y)", "Redo (Ctrl+Y)"),
    );

    // 2. 字体与样式（Font / Size / B / I / U / Fill / TextColor）
    if can_fit(&row, 314.0, false) {
        compact_ribbon_sep(&mut row, pal);
        font_combo_with_host(host, &mut row, rc, 102.0);
        row.add_space(2.0);
        size_combo_with_host(host, &mut row, rc, 46.0);
        row.add_space(2.0);
        for (id, lbl, strong, italic, underline, tip) in [
            (
                "Bold",
                "B",
                true,
                false,
                false,
                crate::i18n::pick("加粗 (Ctrl+B)", "Bold (Ctrl+B)"),
            ),
            (
                "Italic",
                "I",
                false,
                true,
                false,
                crate::i18n::pick("倾斜 (Ctrl+I)", "Italic (Ctrl+I)"),
            ),
            (
                "Underline",
                "U",
                false,
                false,
                true,
                crate::i18n::pick("下划线 (Ctrl+U)", "Underline (Ctrl+U)"),
            ),
        ] {
            let st = host.compact_ctl_state(id, rc.cur);
            let r = row
                .add_enabled_ui(st.enabled, |ui| {
                    ui_kit::text_toggle(ui, lbl, st.checked, tip, strong, italic, underline)
                })
                .inner;
            if rc.a11y {
                ui_kit::a11y_name(&r, tip, st.enabled, Some(st.checked));
            }
            if r.clicked() && st.enabled {
                host.compact_run_action(id, row.ctx());
            }
        }
        compact_ribbon_color_split(
            host,
            &mut row,
            rc,
            "FillColor",
            Icon::Fill,
            false,
            crate::i18n::pick("填充颜色", "Fill Color"),
        );
        compact_ribbon_color_split(
            host,
            &mut row,
            rc,
            "FontColor",
            Icon::FontColor,
            true,
            crate::i18n::pick("字体颜色", "Font Color"),
        );
    } else {
        overflow_groups.push(2);
    }

    // 3. 对齐 / 自动换行 / 合并居中
    if overflow_groups.is_empty() && can_fit(&row, 138.0, false) {
        compact_ribbon_sep(&mut row, pal);
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "AlignLeft",
            "AlignLeft",
            Icon::AlignL,
            true,
            crate::i18n::pick("左对齐", "Align Left"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "AlignCenter",
            "AlignCenter",
            Icon::AlignC,
            true,
            crate::i18n::pick("水平居中", "Align Center"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "AlignRight",
            "AlignRight",
            Icon::AlignR,
            true,
            crate::i18n::pick("右对齐", "Align Right"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "WrapText",
            "WrapText",
            Icon::Wrap,
            true,
            crate::i18n::pick("自动换行", "Wrap Text"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "MergeCenter",
            "MergeCenter",
            Icon::Merge,
            true,
            crate::i18n::pick("合并后居中", "Merge & Center"),
        );
    } else {
        overflow_groups.push(3);
    }

    // 4. 数字格式（% / , / 增加小数 / 减少小数）
    if overflow_groups.is_empty() && can_fit(&row, 112.0, false) {
        compact_ribbon_sep(&mut row, pal);
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "PercentStyle",
            "PercentStyle",
            Icon::Percent,
            false,
            crate::i18n::pick("百分比样式", "Percent Style"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "CommaStyle",
            "CommaStyle",
            Icon::Comma,
            false,
            crate::i18n::pick("千位分隔样式", "Comma Style"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "IncreaseDecimal",
            "IncreaseDecimal",
            Icon::DecInc,
            false,
            crate::i18n::pick("增加小数位数", "Increase Decimal"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "DecreaseDecimal",
            "DecreaseDecimal",
            Icon::DecDec,
            false,
            crate::i18n::pick("减少小数位数", "Decrease Decimal"),
        );
    } else {
        overflow_groups.push(4);
    }

    // 5. 数据与分析（筛选 / 升序 / 降序 / 数据透视表 / 图表）
    if overflow_groups.is_empty() && can_fit(&row, 138.0, false) {
        compact_ribbon_sep(&mut row, pal);
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "DataFilter",
            "Filter",
            Icon::Filter,
            true,
            crate::i18n::pick("筛选 (Ctrl+Shift+L)", "Filter (Ctrl+Shift+L)"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "SortAscending",
            "SortAscending",
            Icon::SortAsc,
            false,
            crate::i18n::pick("升序排序", "Sort Ascending"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "SortDescending",
            "SortDescending",
            Icon::SortDesc,
            false,
            crate::i18n::pick("降序排序", "Sort Descending"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "InsertPivot",
            "InsertPivot",
            Icon::Pivot,
            false,
            crate::i18n::pick("插入数据透视表", "Insert PivotTable"),
        );
        compact_ribbon_icon_btn(
            host,
            &mut row,
            rc,
            "ChartWizard",
            "ChartWizard",
            Icon::Chart,
            false,
            crate::i18n::pick("插入图表", "Insert Chart"),
        );
    } else {
        overflow_groups.push(5);
    }

    // 6. 视图（聚光灯 / 冻结窗格）
    let frozen = host.compact_is_frozen();
    if overflow_groups.is_empty() && can_fit(&row, 74.0, false) {
        compact_ribbon_sep(&mut row, pal);
        let spot_st = host.compact_ctl_state("ToggleSpotlight", rc.cur);
        let spot_tip = crate::i18n::pick(
            "聚光灯阅读模式（点击开关，点击箭头或右键自定义颜色）",
            "Reading Spotlight (click to toggle, arrow or right-click to customize color)",
        );
        let (spot_mr, spot_ar) = row
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let mr = ui_kit::small_on(ui, Icon::Spotlight, spot_st.checked, spot_tip);
                if let Some(sw) = spot_st.swatch {
                    let bar_r = Rect::from_min_size(
                        egui::pos2(mr.rect.left() + 5.0, mr.rect.bottom() - 3.5),
                        Vec2::new((mr.rect.width() - 10.0).max(8.0), 2.0),
                    );
                    ui.painter().rect_filled(bar_r, 1.0, sw);
                }
                ui_kit::focus_ring(ui, &mr, mr.rect, 3.0);
                let ar = ui_kit::arrow_glyph_button(
                    ui,
                    Vec2::new(12.0, 24.0),
                    pal.text_weak,
                );
                ui_kit::focus_ring(ui, &ar, ar.rect, 3.0);
                if mr.hovered() || ar.hovered() {
                    let pair = mr.rect.union(ar.rect);
                    ui.painter().rect_stroke(
                        pair,
                        4.0,
                        egui::Stroke::new(1.0_f32, pal.card_border),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().line_segment(
                        [
                            egui::pos2(ar.rect.left(), pair.top() + 3.0),
                            egui::pos2(ar.rect.left(), pair.bottom() - 3.0),
                        ],
                        egui::Stroke::new(1.0_f32, pal.card_border),
                    );
                }
                (mr, ar)
            })
            .inner;
        if rc.a11y {
            ui_kit::a11y_name(
                &spot_mr,
                crate::i18n::pick("聚光灯阅读模式", "Reading Spotlight"),
                spot_st.enabled,
                Some(spot_st.checked),
            );
            ui_kit::a11y_name(
                &spot_ar,
                crate::i18n::pick("聚光灯颜色与样式", "Spotlight color & style"),
                spot_st.enabled,
                None,
            );
        }
        if spot_mr.clicked() && spot_st.enabled {
            host.compact_run_action("ToggleSpotlight", row.ctx());
        } else if (spot_mr.secondary_clicked() || spot_ar.clicked()) && spot_st.enabled {
            crate::frame_pipeline::close_status_appearance_popover(row.ctx());
            crate::frame_pipeline::close_status_zoom_popover(row.ctx());
            crate::spotlight::toggle_popover(
                row.ctx(),
                spot_mr.rect.union(spot_ar.rect),
                crate::spotlight::PopoverPlacement::BelowLeft,
                crate::spotlight::PopoverSource::CompactRibbon,
            );
        }
        let freeze_tip = if frozen {
            crate::i18n::pick("取消冻结窗格", "Unfreeze Panes")
        } else {
            crate::i18n::pick("冻结窗格", "Freeze Panes")
        };
        let freeze_resp = ui_kit::small_on(&mut row, Icon::Freeze, frozen, freeze_tip);
        ui_kit::focus_ring(&row, &freeze_resp, freeze_resp.rect, 3.0);
        if rc.a11y {
            ui_kit::a11y_name(&freeze_resp, freeze_tip, true, Some(frozen));
        }
        if freeze_resp.clicked() {
            host.compact_run_action(if frozen { "Unfreeze" } else { "FreezePanes" }, row.ctx());
        }
    } else {
        overflow_groups.push(6);
    }

    // 7. AI 助手快捷入口
    if overflow_groups.is_empty() && can_fit(&row, 70.0, true) {
        compact_ribbon_sep(&mut row, pal);
        let active = host.compact_is_ai_open(row.ctx());
        let ai_resp = ui_kit::top_bar_action_pill(
            &mut row,
            "compact_ribbon_ai",
            crate::i18n::pick("AI", "AI"),
            ui_kit::TopBarPillStyle::AiBrand {
                active,
            },
            crate::i18n::pick("打开/收起 AI 助手", "Toggle AI Assistant"),
        );
        if ai_resp.clicked() {
            host.compact_toggle_ai(row.ctx());
        }
    } else {
        overflow_groups.push(7);
    }

    // 窄视口尾部溢出菜单
    let more_id = row.make_persistent_id("compact_ribbon_more");
    let more_pass = more_id.with("pass");
    if !overflow_groups.is_empty() {
        let (btn_r, btn_resp) = row.allocate_exact_size(Vec2::new(26.0, 24.0), Sense::click());
        let is_open = row.memory(|m| m.is_popup_open(more_id));
        let hov_t = ui_kit::anim_hover(row.ctx(), btn_resp.id.with("hov"), btn_resp.hovered() || is_open);
        let bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t);
        if bg != Color32::TRANSPARENT {
            row.painter().rect_filled(btn_r, 4.0, bg);
        }
        for dx in [-4.0_f32, 0.0, 4.0] {
            row.painter()
                .circle_filled(btn_r.center() + Vec2::new(dx, 0.0), 1.3, pal.text_weak);
        }
        ui_kit::focus_ring(&row, &btn_resp, btn_r, 4.0);
        let more_lbl = crate::i18n::pick("更多精简工具", "More Compact Commands");
        if rc.a11y {
            ui_kit::a11y_name(&btn_resp, more_lbl, true, Some(is_open));
        }
        if btn_resp.on_hover_text(more_lbl).clicked() {
            row.memory_mut(|m| m.toggle_popup(more_id));
            ui_kit::clear_popup_dismiss_pass(row.ctx(), more_pass);
        }
        if row.memory(|m| m.is_popup_open(more_id)) {
            row.ctx().data_mut(|d| d.insert_temp(single_line_owner(), (1usize, more_id)));
            let screen = row.ctx().screen_rect();
            let pop_w = 196.0_f32;
            let px = btn_r
                .left()
                .clamp(screen.left() + 6.0, (screen.right() - pop_w - 6.0).max(6.0));
            let py = (btn_r.bottom() + 4.0).min((screen.bottom() - 220.0).max(6.0));
            let mut fire_action: Option<&'static str> = None;
            let mut toggle_ai = false;
            let area = egui::Area::new(more_id.with("area"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(px, py))
                .show(row.ctx(), |ui| {
                    ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                        ui.set_width(pop_w - 12.0);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let mut item = |ui: &mut egui::Ui, lbl: &str, state_id: Option<&str>, act: &'static str| {
                            let enabled = state_id.map_or(true, |sid| host.compact_ctl_state(sid, rc.cur).enabled);
                            if ui_kit::popup_item(ui, lbl, enabled, pop_w - 16.0).clicked() && enabled {
                                fire_action = Some(act);
                            }
                        };
                        for &grp in &overflow_groups {
                            match grp {
                                2 => {
                                    item(ui, crate::i18n::pick("加粗", "Bold"), Some("Bold"), "Bold");
                                    item(ui, crate::i18n::pick("倾斜", "Italic"), Some("Italic"), "Italic");
                                    item(ui, crate::i18n::pick("下划线", "Underline"), Some("Underline"), "Underline");
                                }
                                3 => {
                                    item(ui, crate::i18n::pick("自动换行", "Wrap Text"), Some("WrapText"), "WrapText");
                                    item(ui, crate::i18n::pick("合并后居中", "Merge & Center"), Some("MergeCenter"), "MergeCenter");
                                }
                                4 => {
                                    item(ui, crate::i18n::pick("百分比样式", "Percent Style"), Some("PercentStyle"), "PercentStyle");
                                    item(ui, crate::i18n::pick("千位分隔样式", "Comma Style"), Some("CommaStyle"), "CommaStyle");
                                    item(ui, crate::i18n::pick("增加小数位数", "Increase Decimal"), Some("IncreaseDecimal"), "IncreaseDecimal");
                                    item(ui, crate::i18n::pick("减少小数位数", "Decrease Decimal"), Some("DecreaseDecimal"), "DecreaseDecimal");
                                }
                                5 => {
                                    item(ui, crate::i18n::pick("筛选", "Filter"), Some("DataFilter"), "Filter");
                                    item(ui, crate::i18n::pick("升序排序", "Sort Ascending"), Some("SortAscending"), "SortAscending");
                                    item(ui, crate::i18n::pick("降序排序", "Sort Descending"), Some("SortDescending"), "SortDescending");
                                    item(ui, crate::i18n::pick("插入数据透视表", "Insert PivotTable"), Some("InsertPivot"), "InsertPivot");
                                    item(ui, crate::i18n::pick("插入图表", "Insert Chart"), Some("ChartWizard"), "ChartWizard");
                                }
                                6 => {
                                    item(ui, crate::i18n::pick("聚光灯阅读模式", "Reading Spotlight"), Some("ToggleSpotlight"), "ToggleSpotlight");
                                    item(ui, crate::i18n::pick("聚光灯颜色与样式…", "Spotlight Color & Style…"), None, "SpotlightSettings");
                                    item(
                                        ui,
                                        if frozen {
                                            crate::i18n::pick("取消冻结窗格", "Unfreeze Panes")
                                        } else {
                                            crate::i18n::pick("冻结窗格", "Freeze Panes")
                                        },
                                        None,
                                        if frozen { "Unfreeze" } else { "FreezePanes" },
                                    );
                                }
                                7 => {
                                    if ui_kit::popup_item(
                                        ui,
                                        crate::i18n::pick("AI 助手", "AI Assistant"),
                                        true,
                                        pop_w - 16.0,
                                    )
                                    .clicked()
                                    {
                                        toggle_ai = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                    });
                });
            let close_now = fire_action.is_some() || toggle_ai;
            if let Some(act) = fire_action {
                host.compact_run_action(act, row.ctx());
            }
            if toggle_ai {
                host.compact_toggle_ai(row.ctx());
            }
            if close_now || ui_kit::should_dismiss_popup(row.ctx(), more_pass, &[btn_r, area.response.rect]) {
                row.memory_mut(|m| m.close_popup());
                ui_kit::clear_popup_dismiss_pass(row.ctx(), more_pass);
            }
        } else {
            ui_kit::clear_popup_dismiss_pass(row.ctx(), more_pass);
        }
    } else if row.memory(|m| m.is_popup_open(more_id)) {
        row.memory_mut(|m| m.close_popup());
        ui_kit::clear_popup_dismiss_pass(row.ctx(), more_pass);
    }
}

fn single_line_owner() -> egui::Id {
    egui::Id::new("single_line_group_owner")
}

/// Close only the popup belonging to the old single-line group. Other dialogs may
/// have opened their own popup while the command group was disappearing.
fn dismiss_inactive_group(ui: &egui::Ui, active_tab: Option<usize>) -> bool {
    ui.memory_mut(|m| {
        let key = single_line_owner();
        let Some((tab, id)) = m.data.get_temp::<(usize, egui::Id)>(key) else { return false };
        if active_tab == Some(tab) { return false; }
        if m.is_popup_open(id) || (tab == 104 && m.is_popup_open(egui::Id::new("pivot_style_gallery_pop"))) {
            m.close_popup();
        }
        m.data.remove::<(usize, egui::Id)>(key);
        true
    })
}

/// 外框固定 38 点，组名沿用 XML 翻译。弹层直接绘制原组，保留拆分按钮、子菜单和上下文权限。
fn single_line_groups(
    ui: &mut egui::Ui,
    tab: &super::Tab,
    tab_index: usize,
    mut draw_group: impl FnMut(&mut egui::Ui, &Group),
) {
    let (bar, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), ui_kit::COMPACT_RIBBON_H),
        Sense::hover(),
    );
    let inner = bar.shrink2(Vec2::new(8.0, 0.0));
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(&tab.id)
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row.set_clip_rect(inner.intersect(ui.clip_rect()));
    row.spacing_mut().item_spacing.x = 4.0;
    let more_id = row.make_persistent_id("more_groups");
    let more_label = crate::i18n::pick("更多", "More");
    let more_galley = layout_text(&row, more_label, 12.0);
    let more_w = more_galley.size().x + MENU_BUTTON_PADDING;
    let mut first_hidden = tab.groups.len();
    let mut anchor = Rect::NOTHING;
    for (i, g) in tab.groups.iter().enumerate() {
        let label = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
        let galley = layout_text(&row, label, 12.0);
        let w = galley.size().x + MENU_BUTTON_PADDING;
        let reserve = if i + 1 < tab.groups.len() { more_w + 4.0 } else { 0.0 };
        if row.available_width() < w + reserve {
            first_hidden = i;
            break;
        }
        let id = row.make_persistent_id(&g.id);
        let resp = group_trigger(&mut row, id, first_group_icon(&g.children), galley, w);
        if row.memory(|m| m.is_popup_open(id)) || pivot_picker_open(&row, g) {
            anchor = resp.rect;
        }
    }

    let ctx = row.ctx().clone();
    let bounds = ctx.screen_rect().shrink(5.0);
    let frame = ui_kit::popup_frame(row.style());
    let max_size = (bounds.size() - frame.total_margin().sum()).max(Vec2::splat(1.0));
    if first_hidden < tab.groups.len() {
        let more = group_trigger(&mut row, more_id, Icon::PivotOptions, more_galley, more_w);
        if ctx.memory(|m| m.is_popup_open(more_id)) {
            ctx.data_mut(|d| d.insert_temp(single_line_owner(), (tab_index, more_id)));
            let area = egui::Area::new(more_id.with("list"))
                .order(egui::Order::Foreground)
                .fixed_pos(more.rect.left_bottom() + Vec2::new(0.0, 4.0))
                .constrain_to(bounds)
                .show(&ctx, |ui| {
                    frame.show(ui, |ui| {
                        ui.set_width(188.0_f32.min(max_size.x));
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, true])
                            .max_height(max_size.y.min(360.0))
                            .show(ui, |ui| {
                                for g in &tab.groups[first_hidden..] {
                                    let label = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
                                    if ui_kit::popup_item(ui, label, true, 0.0).clicked() {
                                        let id = row.make_persistent_id(&g.id);
                                        ctx.memory_mut(|m| {
                                            m.open_popup(id);
                                            m.data.insert_temp(single_line_owner(), (tab_index, id));
                                        });
                                        ui_kit::clear_popup_dismiss_pass(&ctx, id.with("pass"));
                                    }
                                }
                            });
                    });
                });
            if ui_kit::should_dismiss_popup(&ctx, more_id.with("pass"), &[more.rect, area.response.rect]) {
                ctx.memory_mut(|m| m.close_popup());
            }
            return;
        }
        if !anchor.is_positive() {
            anchor = more.rect;
        }
    } else if ctx.memory(|m| m.is_popup_open(more_id)) {
        ctx.memory_mut(|m| m.close_popup());
    }

    let Some(g) = tab.groups.iter().find(|g| {
        ctx.memory(|m| m.is_popup_open(row.make_persistent_id(&g.id))) || pivot_picker_open(&row, g)
    }) else { return };
    let id = row.make_persistent_id(&g.id);
    ctx.data_mut(|d| d.insert_temp(single_line_owner(), (tab_index, id)));
    let area = egui::Area::new(id.with("commands"))
        .order(egui::Order::Foreground)
        .default_size(Vec2::new(max_size.x.min(360.0), ui_kit::RIBBON_BODY_H + frame.total_margin().sum().y))
        .fixed_pos(anchor.left_bottom() + Vec2::new(0.0, 4.0))
        .constrain_to(bounds)
        .show(&ctx, |ui| {
            frame.show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .auto_shrink([true, false])
                    .max_width(max_size.x)
                    .max_height(ui_kit::RIBBON_BODY_H)
                    .show(ui, |ui| {
                        ui.horizontal_top(|ui| draw_group(ui, g));
                    });
            });
        });

    // 子菜单由 ribbon_popup 接管。透视表样式面板自带独立弹层，打开后仍须保留其宿主。
    // 首帧 Area 测量时有可能因屏幕底边约束覆盖触发按钮，不能把这次松开当成命令点击。
    let hit = ctx.input(|i| i.pointer.primary_clicked()
        && i.pointer.interact_pos().is_some_and(|p| !anchor.contains(p) && area.response.rect.contains(p)));
    if ctx.memory(|m| m.is_popup_open(id))
        && (hit || ui_kit::should_dismiss_popup(&ctx, id.with("pass"), &[anchor, area.response.rect]))
    {
        ctx.memory_mut(|m| m.close_popup());
    }
}

fn pivot_picker_open(ui: &egui::Ui, group: &Group) -> bool {
    group.id == "GroupPivotStyles"
        && ui.memory(|m| m.is_popup_open(egui::Id::new("pivot_style_gallery_pop")))
}

const MENU_BUTTON_PADDING: f32 = 42.0;

fn group_trigger(
    ui: &mut egui::Ui,
    id: egui::Id,
    icon: Icon,
    label: std::sync::Arc<egui::Galley>,
    width: f32,
) -> egui::Response {
    let open = ui.memory(|m| m.is_popup_open(id));
    let resp = menu_trigger(ui, icon, label.clone(), width, open);
    ui_kit::a11y_name(&resp, &label.job.text, true, Some(open));
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(id));
        ui_kit::clear_popup_dismiss_pass(ui.ctx(), id.with("pass"));
    }
    resp
}

fn menu_trigger(
    ui: &mut egui::Ui,
    icon: Icon,
    label: std::sync::Arc<egui::Galley>,
    width: f32,
    open: bool,
) -> egui::Response {
    let resp = ui_kit::labeled_w_on_galley(ui, icon, Some(label), width, open, "");
    let pal = crate::theme::palette();
    ui_kit::caret(
        ui, egui::pos2(resp.rect.right() - 8.0, resp.rect.center().y),
        if ui.is_enabled() { pal.text_weak } else { ui_kit::disabled_color(pal) },
    );
    ui_kit::focus_ring(ui, &resp, resp.rect, 4.0);
    resp
}

fn command_groups(app: &mut SheetApp, ui: &mut egui::Ui) {
    let single_line = ui.stack().iter().any(|node| node.tags().contains(SINGLE_LINE_RIBBON));
    // 上下文页签的宿主对象没了就退回「开始」（和 Excel 一样）
    // 文件还在后台打开时，选区/表格都还没就位，先别把上下文页签踢掉
    if app.tasks.open_rx.is_none() {
        let ctx_set = match app.chrome.ribbon_tab {
            100 => Some("TabSetTableTools"),
            101 => Some("TabSetChartTools"),
            102 => Some("TabSetSparklineTools"),
            103 => Some("TabSetPivotAnalyze"),
            104 => Some("TabSetPivotDesign"),
            105 => Some("TabSetDrawingTools"),
            _ => None,
        };
        if let Some(set_id) = ctx_set
            && !context_tab_visible(app, set_id)
        {
            if app.chrome.ribbon_tab == 100 && crate::debug_flags::ribbon_log() {
                eprintln!(
                    "[ribbon] 上下文页签退回开始 sel={:?} 表={}",
                    app.sel,
                    app.wb.sheet(app.sheet_idx).tables.len()
                );
            }
            app.chrome.ribbon_tab = if app.chart_at_sel().is_some() {
                101
            } else if app.shape_at_sel().is_some() {
                105
            } else {
                1
            };
        }
    }
    // 键盘切页或上下文消失时没有外部鼠标按下。收起旧页的组菜单，否则网格继续被空弹层阻挡。
    if dismiss_inactive_group(ui, single_line.then_some(app.chrome.ribbon_tab)) {
        app.chrome.ribbon_popup = None;
        app.chrome.ribbon_sub = None;
    }
    if single_line && app.chrome.ribbon_tab == 1 {
        compact_ribbon_bar_inner(app, ui);
        popup(app, ui);
        return;
    }
    let (cur_style, inline_mixed) = app.ribbon_font_style_and_mixed();
    let a11y_active = ui_kit::is_accesskit_active(ui.ctx());
    let guard = RibbonGuard::new(app);
    let ribbon = &guard.ribbon;
    let app = &mut *guard.app;
    let tab = match app.chrome.ribbon_tab {
        100 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetTableTools")
            .map(|c| &c.tab),
        101 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetChartTools")
            .map(|c| &c.tab),
        102 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetSparklineTools")
            .map(|c| &c.tab),
        103 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetPivotAnalyze")
            .map(|c| &c.tab),
        104 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetPivotDesign")
            .map(|c| &c.tab),
        105 => ribbon
            .context
            .iter()
            .find(|c| c.set_id == "TabSetDrawingTools")
            .map(|c| &c.tab),
        n if n < ribbon.tabs.len() => Some(&ribbon.tabs[n]),
        _ => None,
    };
    let tab = match tab {
        Some(t) => t,
        None => {
            app.chrome.ribbon_tab = 1;
            match ribbon.tabs.get(1) {
                Some(t) => t,
                None => return,
            }
        }
    };
    ui_kit::reset_groups();
    if single_line {
        ui_kit::set_group_pad(5.0);
        let rc = RibbonFrameCtx {
            cur: &cur_style,
            a11y: a11y_active,
            mid: false,
            narrow: false,
            icons_only: false,
            style_width: None,
            font_mixed: inline_mixed.font,
            size_mixed: inline_mixed.size,
        };
        single_line_groups(ui, tab, app.chrome.ribbon_tab, |ui, g| group(app, ui, rc, g, false));
        popup(app, ui);
        return;
    }
    // UI-13.2：窄窗口把放不下的分组折叠成「组名 ▾」按钮，点开仍能执行全部命令。
    // 宽度取上一帧实测值；首帧先完整画一遍，第二帧起稳定。
    let avail = (ui.clip_rect().width() - 24.0).max(200.0);
    // 1280 宽的窗口扣掉卡片边距后（avail ≈ 1222）仍能容下数据/审阅/视图页常用命令的完整名称。
    // 更窄时优先保留排序、验证、模拟分析等命令的短标签。
    let label_min = if matches!(tab.id.as_str(), "TabData" | "TabReview" | "TabView") {
        1200.0
    } else {
        1280.0
    };
    let mid_tier = avail >= label_min && avail < 1720.0;
    let narrow = avail < label_min;
    let rc = RibbonFrameCtx {
        cur: &cur_style,
        a11y: a11y_active,
        mid: mid_tier || narrow,
        narrow,
        icons_only: false,
        style_width: None,
        font_mixed: inline_mixed.font,
        size_mixed: inline_mixed.size,
    };
    ui_kit::set_group_pad(if mid_tier || narrow { 5.0 } else { 8.0 });
    let panel_log = crate::debug_flags::panel_log();
    let mut used = 0.0f32;
    let mut collapsed_started = false;
    let mut folded_popup = None;
    let mut i = 0usize;
    while i < tab.groups.len() {
        let g = &tab.groups[i];
        let cache_key = group_width_key(g, narrow, mid_tier);
        let known = app.chrome.ribbon_group_w.get(cache_key).copied();
        let w = known.unwrap_or(160.0);
        // UI-13.2 二级压缩：整组放不下时，先换成最短标签；还放不下，本来就以图标为主的组
        // 收成小图标网格，靠文字辨认的组直接收成「组名 ▾」/「更多 ▾」，不留下一排要猜的图标。
        // 「更多 ▾」的 60pt 只在后面还有组时才需要预留：最后一组放得下就照常画，
        // 否则悬浮卡片收窄 28px 后，1440 宽下 58px 的「加载项」会被白白挤进「更多」。
        let reserve = if i + 1 < tab.groups.len() { 60.0 } else { 0.0 };
        // 批处理工具的两个大菜单较宽。若它们挤占了下一组模拟分析的位置，
        // 先把这组菜单收拢为一个入口，保留原 XML 顺序和所有子菜单。
        let favor_analysis = g.id == "GroupWpsData"
            && tab.groups.get(i + 1).is_some_and(|next| {
                let key = group_width_key(next, narrow, mid_tier);
                next.id == "GroupWhatIf" && app.chrome.ribbon_group_w.get(key)
                    .is_some_and(|next_w| used + w + next_w + reserve > avail)
            });
        let full_fits = known.is_some() && !favor_analysis && used + w + reserve <= avail;
        let compact_w = g.compact_w;
        let compact_fits = known.is_some() && !favor_analysis
            && compact_w + 18.0 + reserve <= avail - used
            && g.id != "GroupStyles" && g.id != "GroupPivotStyles" // 样式组默认已是一列菜单，不能再压成图标。
            && compact_w + 12.0 < w
            && !g.compact_needs_text;
        if panel_log {
            eprintln!(
                "[layout] {:14} known={known:?} w={w:.0} used={used:.0} avail={avail:.0} compact={compact_w:.0}"
                , g.label
            );
        }
        // 首次缩短时宽度未知，先画一遍量出来，下一帧再决定去留。
        let short_w = app.chrome.ribbon_group_w.get(&g.id_compact).copied();
        if known.is_some() && !full_fits && !favor_analysis && !narrow
            && g.id != "GroupStyles"
            && short_w.is_none_or(|sw| sw + 1.0 < w && used + sw + reserve <= avail)
        {
            let x0 = ui.cursor().min.x;
            group(app, ui, RibbonFrameCtx { mid: true, narrow: true, ..rc }, g, panel_log);
            let sw = (ui.cursor().min.x - x0).max(24.0);
            remember_group_width(&mut app.chrome.ribbon_group_w, ui, &g.id_compact, short_w, sw);
            used += sw;
            i += 1;
            continue;
        }
        if known.is_some() && !full_fits && compact_fits {
            let x0 = ui.cursor().min.x;
            group_compact(app, ui, rc, g);
            used += (ui.cursor().min.x - x0).max(24.0);
            i += 1;
            continue;
        }
        // 给「更多 ▾」预留 60pt：不留的话最后会画到裁切区外（760×420 实测溢出 11px）
        if known.is_some() && !full_fits && used > 0.0 {
            if !collapsed_started {
                let pal = crate::theme::palette();
                let center = ui.cursor().top() + ui_kit::RIBBON_BODY_H * 0.5;
                let sep_x = ui.cursor().left();
                if ui.clip_rect().right() - sep_x >= 62.0 {
                    ui.painter().vline(
                        sep_x,
                        (center - 17.0)..=(center + 17.0),
                        egui::Stroke::new(crate::tokens::stroke::HAIR, pal.chrome_separator()),
                    );
                    ui.add_space(6.0);
                }
                collapsed_started = true;
            }
            let mut draw_folded = |ui: &mut egui::Ui, group: &Group| {
                if group.id == "GroupStyles" {
                    group_compact(app, ui, rc, group);
                } else if group.id == "GroupPivotStyles" {
                    if let Some(command) = draw_folded_pivot_styles(ui, &active_style_name(app)) {
                        ui.memory_mut(|m| m.close_popup());
                        app.ribbon_action(&command, ui.ctx());
                    }
                } else {
                    nodes(app, ui, rc, &group.children);
                }
            };
            let g_disp = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
            let trigger_w = (measure(ui, g_disp, 12.0) + 16.0).max(52.0);
            if ui.clip_rect().right() - ui.cursor().left() >= trigger_w + reserve {
                let x0 = ui.cursor().min.x;
                let g_icon = first_group_icon(&g.children);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add_space(6.0);
                    folded_popup = menu_chevron(ui, &tab.id, g_disp, g_icon, |ui, _| {
                        draw_folded(ui, g);
                    }).or(folded_popup);
                });
                used += (ui.cursor().min.x - x0).max(52.0);
                i += 1;
                continue;
            }
            // 连「组名 ▾」都放不下：剩下的组统一进「更多」。
            // 极端窄（首组就超宽）时把「更多」钉在裁切区右侧，别让它画到窗口外。
            let mut more = |ui: &mut egui::Ui| {
                let label = crate::i18n::pick("更多", "More");
                folded_popup = menu_chevron(ui, &tab.id, label, Icon::PivotOptions, |ui, submenu| {
                    for h in &tab.groups[i..] {
                        let h_disp = crate::i18n::tr_ribbon_label(&h.id, &h.label, false);
                        ui.menu_button(h_disp, |ui| {
                            draw_folded(ui, h);
                            *submenu = ui.min_rect();
                        });
                    }
                }).or(folded_popup);
            };
            let clip = ui.clip_rect();
            if clip.right() - ui.cursor().min.x >= 56.0 {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add_space(6.0);
                    more(ui);
                });
            } else {
                let rect = egui::Rect::from_min_size(
                    egui::pos2((clip.right() - 56.0).max(clip.left()), ui.cursor().min.y + 6.0),
                    egui::Vec2::new(54.0, 76.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| more(ui));
            }
            break;
        }
        let x0 = ui.cursor().min.x;
        group(app, ui, rc, g, panel_log);
        let w = (ui.cursor().min.x - x0).max(24.0);
        remember_group_width(&mut app.chrome.ribbon_group_w, ui, cache_key, known, w);
        used += w;
        i += 1;
    }
    track_folded_popup(ui, folded_popup);
    popup(app, ui);
}

/// 记下实测组宽。宽度变化后补画一帧，让折叠判断立即用上新值。
fn remember_group_width(
    widths: &mut std::collections::HashMap<String, f32>,
    ui: &egui::Ui,
    key: &str,
    known: Option<f32>,
    w: f32,
) {
    if known == Some(w) {
        return;
    }
    widths.insert(key.to_owned(), w);
    if known.is_none_or(|old| (old - w).abs() > 0.5) {
        ui.ctx().request_repaint();
    }
}

/// 不同密度的实测组宽分开缓存，使用 XML 解析期预计算的键。
fn group_width_key(g: &Group, compact: bool, mid: bool) -> &str {
    if compact {
        &g.id_compact
    } else if mid {
        &g.id_mid
    } else {
        &g.id
    }
}

fn group(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, g: &Group, dbg: bool) {
    let before = if dbg { ui.min_rect() } else { Rect::NOTHING };
    let g_label = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
    if g.id == "GroupPivotStyles" {
        let current = active_style_name(app);
        let mut command = None;
        ui_kit::group(ui, g_label, |ui| {
            command = draw_pivot_style_gallery_group(ui, &current);
        });
        if let Some(command) = command {
            app.ribbon_action(&command, ui.ctx());
        }
    } else if g.id == "GroupStyles" {
        group_compact(app, ui, rc, g);
    } else {
        match &g.launcher {
            Some(l) => {
                let tip = crate::i18n::tr_ribbon_tip(l.screentip.as_deref().unwrap_or(""));
                let hit = ui_kit::group_l_tip(ui, g_label, &g.id, tip, |ui| {
                    nodes_auto(app, ui, rc, &g.children)
                });
                if hit {
                    let action = l.action().to_string();
                    app.ribbon_action(&action, ui.ctx());
                }
            }
            None => {
                ui_kit::group(ui, g_label, |ui| nodes_auto(app, ui, rc, &g.children));
            }
        }
    }
    if dbg {
        let after = ui.min_rect();
        eprintln!("[group] {:22} h={:.0}", g.label, after.height() - before.height());
    }
}

/// 绘制 WPS 风格 21 套 OOXML 透视表样式可视化缩略图画廊（内置 7 格预览 + `▾` 展开 浅色/中等深浅/深色 + 清除样式）
fn draw_pivot_style_swatch(
    ui: &mut egui::Ui,
    ooxml_name: &str,
    label: &str,
    active: bool,
    size: Vec2,
) -> egui::Response {
    use sheetcore::pivot_engine::{PivotStyleTheme, pivot_style_palette};
    let pal = crate::theme::palette();
    let p = pivot_style_palette(Some(ooxml_name), PivotStyleTheme::Blue);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();
    let bg = if pal.theme.is_dark() { pal.card_bg } else { Color32::WHITE };
    let hdr = Color32::from_rgb(p.header_bg[0], p.header_bg[1], p.header_bg[2]);
    let band = Color32::from_rgb(p.banded_bg[0], p.banded_bg[1], p.banded_bg[2]);
    let tot = Color32::from_rgb(p.grand_bg[0], p.grand_bg[1], p.grand_bg[2]);
    let brd = Color32::from_rgb(p.border[0], p.border[1], p.border[2]);

    painter.rect_filled(rect, 3.0, bg);
    let inner = rect.shrink(3.0);
    let row_h = inner.height() / 4.0;
    // 标题行
    painter.rect_filled(
        Rect::from_min_max(inner.min, egui::pos2(inner.right(), inner.top() + row_h)),
        1.0,
        hdr,
    );
    // 镶边行
    painter.rect_filled(
        Rect::from_min_max(
            egui::pos2(inner.left(), inner.top() + row_h * 2.0),
            egui::pos2(inner.right(), inner.top() + row_h * 3.0),
        ),
        0.0,
        band,
    );
    // 总计行
    painter.rect_filled(
        Rect::from_min_max(
            egui::pos2(inner.left(), inner.top() + row_h * 3.0),
            inner.max,
        ),
        1.0,
        tot,
    );
    // 网格细线
    painter.rect_stroke(inner, 1.0, egui::Stroke::new(0.7_f32, brd), egui::StrokeKind::Inside);
    // 选中或悬停外框
    let stroke = if active {
        egui::Stroke::new(2.0_f32, pal.accent)
    } else if resp.hovered() {
        egui::Stroke::new(1.5_f32, pal.accent)
    } else {
        egui::Stroke::new(1.0_f32, pal.card_border)
    };
    painter.rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    let hover_txt = if crate::i18n::is_en() {
        ooxml_name.to_string()
    } else {
        format!("{label} ({ooxml_name})")
    };
    ui_kit::a11y_name(&resp, &hover_txt, true, Some(active));
    resp.on_hover_text(hover_txt)
}

fn active_style_name(app: &SheetApp) -> String {
    app.active_pivot()
        .map(|p| {
            p.options.style_name.clone()
                .unwrap_or_else(|| p.options.style_theme.ooxml_name().to_owned())
        })
        .unwrap_or_default()
}

fn pivot_picker_rows(ui: &mut egui::Ui, cur_name: &str) -> Option<String> {
    use sheetcore::pivot_engine::PIVOT_STYLE_GALLERY;
    let mut command = None;
    let pal = crate::theme::palette();
    let cats = [
        (0u8, crate::i18n::pick("浅色（Light）", "Light")),
        (1u8, crate::i18n::pick("中等深浅（Medium）", "Medium")),
        (2u8, crate::i18n::pick("深色（Dark）", "Dark")),
    ];
    for (cat_id, cat_title) in cats {
        ui.label(
            egui::RichText::new(cat_title)
                .font(ui_kit::medium_in(ui.ctx(), 12.0))
                .color(pal.text_weak),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
            for preset in PIVOT_STYLE_GALLERY.iter().filter(|p| p.group == cat_id) {
                let active = cur_name.eq_ignore_ascii_case(preset.ooxml_name);
                if draw_pivot_style_swatch(ui, preset.ooxml_name, preset.label, active, Vec2::new(44.0, 34.0)).clicked() {
                    command = Some(format!("PivotApplyStyle:{}", preset.ooxml_name));
                }
            }
        });
        ui.add_space(6.0);
    }
    ui.separator();
    if ui_kit::secondary_button(
        ui,
        crate::i18n::pick("清除样式（无底纹极简线）", "Clear Style (Minimal)"),
    )
    .clicked()
    {
        command = Some("PivotClearStyle".to_owned());
    }
    command
}

fn draw_folded_pivot_styles(ui: &mut egui::Ui, current: &str) -> Option<String> {
    let mut command = None;
    ui.vertical(|ui| {
        ui.set_width((ui.ctx().screen_rect().width() - 28.0).clamp(90.0, 360.0));
        egui::ScrollArea::vertical()
            .id_salt("folded_pivot_styles")
            .max_height((ui.ctx().screen_rect().height() - 180.0).max(100.0))
            .auto_shrink([false, true])
            .show(ui, |ui| command = pivot_picker_rows(ui, current));
    });
    command
}

fn draw_pivot_style_gallery_group(ui: &mut egui::Ui, cur_name: &str) -> Option<String> {
    use sheetcore::pivot_engine::PIVOT_STYLE_GALLERY;
    let mut command = None;
    let pal = crate::theme::palette();

    // 精选 7 套代表性样式内联展示（覆盖浅色 / 中等深浅 / 深色），右侧 `▾` 展开全部 21 套
    const INLINE_NAMES: [&str; 7] = [
        "PivotStyleLight16",
        "PivotStyleLight17",
        "PivotStyleMedium9",
        "PivotStyleMedium10",
        "PivotStyleMedium14",
        "PivotStyleDark2",
        "PivotStyleDark7",
    ];
    let swatch_sz = Vec2::new(40.0, 32.0);
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        egui::Frame::NONE
            .fill(pal.page_bg)
            .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(5, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for &name in &INLINE_NAMES {
                        if let Some(preset) = PIVOT_STYLE_GALLERY.iter().find(|p| p.ooxml_name == name) {
                            let active = cur_name.eq_ignore_ascii_case(preset.ooxml_name);
                            if draw_pivot_style_swatch(ui, preset.ooxml_name, preset.label, active, swatch_sz).clicked() {
                                command = Some(format!("PivotApplyStyle:{}", preset.ooxml_name));
                            }
                        }
                    }
                });
            });

        let pop_id = egui::Id::new("pivot_style_gallery_pop");
        let pass_id = pop_id.with("pass");
        let (btn_r, btn_resp) = ui.allocate_exact_size(Vec2::new(22.0, 44.0), Sense::click());
        let is_open = ui.memory(|m| m.is_popup_open(pop_id));
        let hov = ui_kit::anim_hover(ui.ctx(), btn_resp.id.with("hov"), btn_resp.hovered() || is_open);
        ui.painter().rect(
            btn_r,
            4.0,
            ui_kit::lerp_color(pal.page_bg, pal.hover, hov),
            egui::Stroke::new(1.0_f32, if is_open { pal.accent } else { pal.card_border }),
            egui::StrokeKind::Inside,
        );
        ui_kit::caret(ui, btn_r.center(), pal.text_weak);
        ui_kit::a11y_name(
            &btn_resp,
            crate::i18n::pick("更多透视表样式", "More PivotTable Styles"),
            true,
            Some(is_open),
        );
        ui_kit::focus_ring(ui, &btn_resp, btn_r, 4.0);
        if btn_resp
            .on_hover_text(crate::i18n::pick(
                "展开全部 21 套数据透视表内置样式（浅色 / 中等深浅 / 深色）",
                "Show all 21 built-in PivotTable styles (Light / Medium / Dark)",
            ))
            .clicked()
        {
            ui.memory_mut(|m| m.toggle_popup(pop_id));
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
        if ui.memory(|m| m.is_popup_open(pop_id)) {
            let screen = ui.ctx().screen_rect();
            let pop_w = 372.0;
            let px = btn_r.left().clamp(screen.left() + 6.0, (screen.right() - pop_w - 6.0).max(6.0));
            let py = (btn_r.bottom() + 4.0).min((screen.bottom() - 260.0).max(6.0));
            let mut close_now = false;
            let area = egui::Area::new(pop_id.with("area"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(px, py))
                .show(ui.ctx(), |ui| {
                    ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                        ui.set_width(pop_w - 12.0);
                        command = pivot_picker_rows(ui, cur_name);
                        close_now = command.is_some();
                    });
                });
            if close_now || ui_kit::should_dismiss_popup(ui.ctx(), pass_id, &[btn_r, area.response.rect]) {
                ui.memory_mut(|m| m.close_popup());
                ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
            }
        } else {
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    });

    command
}

fn nodes(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, list: &[Node]) {
    for n in list {
        node(app, ui, rc, n);
    }
}

/// 按可用宽度选择完整、精简标签或窄窗布局。
fn nodes_auto(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, list: &[Node]) {
    for n in list {
        if rc.narrow {
            node_narrow(app, ui, rc, n);
        } else if rc.mid {
            node_mid(app, ui, rc, n);
        } else {
            node(app, ui, rc, n);
        }
    }
}

fn node_mid(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, n: &Node) {
    match n {
        Node::Button(c) => {
            let (c2, full) = c.mid_view();
            button_a11y(app, ui, rc, c2, false, full);
        }
        Node::Toggle(c) => {
            let (c2, full) = c.mid_view();
            button_a11y(app, ui, rc, c2, true, full);
        }
        Node::Split { ctl, menu: m } => {
            let (c2, full) = ctl.mid_view();
            split_a11y(app, ui, rc, c2, m, full);
        }
        Node::Menu(m) => {
            let (c2, full) = m.ctl.mid_view();
            menu_a11y(app, ui, rc, c2, m, full);
        }
        Node::ComboBox { ctl, items, width } => {
            let w2 = if ctl.id == "Font" {
                (*width).min(106.0)
            } else if ctl.id == "FontSize" {
                (*width).min(46.0)
            } else {
                *width
            };
            combo(app, ui, rc, ctl, items, w2);
        }
        Node::DropDown { ctl, items } => {
            let (c2, _) = ctl.mid_view();
            dropdown(app, ui, rc, c2, items);
        }
        Node::Spacer(w) => {
            ui.add_space((*w * 0.35).max(1.0));
        }
        Node::Box { vertical, top, gap, children } => {
            if *vertical {
                let (eff_top, eff_gap) = if *top == 0.0 && children.len() == 2 {
                    (10.0, (*gap).max(6.0))
                } else {
                    (*top, *gap)
                };
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = eff_gap;
                    if eff_top > 0.0 {
                        ui.add_space(eff_top);
                    }
                    nodes_auto(app, ui, rc, children);
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    nodes_auto(app, ui, rc, children);
                });
            }
        }
        _ => node(app, ui, rc, n),
    }
}

/// 窄窗下的最短标签。没有列出的命令沿用中档标签；英文用中档译名，不另造缩写。
fn narrow_label(id: &str) -> Option<&'static str> {
    if crate::i18n::is_en() {
        return None;
    }
    Some(match id {
        "ImportCsv" => "CSV",
        "ImportWorkbook" => "工作簿",
        "LinkSheet" => "跨表",
        "TextToColumns" => "分列",
        "RefreshImport" => "刷新",
        "DataRefreshPivots" => "透视表",
        "SortAscending" => "升序",
        "SortDescending" => "降序",
        "DataFilter" => "筛选",
        "MultiSort" => "排序",
        "FilterAdvanced" => "高级",
        "RemoveDuplicates" => "去重",
        "HighlightDuplicates" => "高亮",
        "RejectDuplicates" => "防重复",
        "DataValidationBtn" => "验证",
        "FlashFill" => "填充",
        "WpsSheetMenu" => "工作表",
        "WpsCleanMenu" => "清洗",
        "WpsFinanceMenu" => "转换",
        "Solver" => "规划",
        "GoalSeek" => "单变量",
        "DataTable" => "运算表",
        "ScenarioManager" => "方案",
        "ForecastSheet" => "预测",
        "SubtotalBtn" => "汇总",
        "UngroupSelection" => "取消",
        "OutlineSettings" => "设置",
        "HideDetail" => "隐藏",
        "ShowDetail" => "显示",
        "OutlineAuto" => "自动",
        _ => return None,
    })
}

/// 窄窗布局：小按钮换成最短标签并按文字收紧宽度，同组不会出现“有的带字、有的只剩图标”。
fn node_narrow(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, n: &Node) {
    let narrow_ctl = |c: &Ctl| {
        let mut short = c.mid_view().0.clone();
        if let Some(label) = narrow_label(&c.id) {
            if short.screentip.is_none() {
                short.screentip = c.label.clone();
            }
            short.label = Some(label.to_owned());
        }
        // 绘制时会取文字所需宽度与此值的较大者。
        short.width = Some(24.0);
        short
    };
    let has_text = |c: &Ctl| c.size != Size::Large && c.label.is_some() && c.image.is_some();
    match n {
        Node::Button(c) | Node::Toggle(c) if has_text(c) => {
            let toggle = matches!(n, Node::Toggle(_));
            button_a11y(app, ui, rc, &narrow_ctl(c), toggle, c.label.as_deref());
        }
        Node::Split { ctl, menu } if has_text(ctl) => {
            split_a11y(app, ui, rc, &narrow_ctl(ctl), menu, ctl.label.as_deref());
        }
        Node::Menu(m) if has_text(&m.ctl) => {
            menu_a11y(app, ui, rc, &narrow_ctl(&m.ctl), m, m.ctl.label.as_deref());
        }
        _ => node_mid(app, ui, rc, n),
    }
}

// 样式组的三项都带下拉。上下排列并按翻译后的实际字宽留出图标和箭头，避免横向硬塞缩略图。
fn style_menu_label(c: &Ctl) -> String {
    let (mid, _) = c.mid_view();
    crate::i18n::tr_ribbon_label(&c.id, mid.label.as_deref().unwrap_or(""), true).replace('\n', " ")
}

fn style_menu_ctl(node: &Node) -> Option<&Ctl> {
    match node {
        Node::Menu(m) => Some(&m.ctl),
        Node::Gallery { ctl, .. } => Some(ctl),
        _ => None,
    }
}

fn style_menu_popup(ctx: &egui::Context, node: &Node, pos: egui::Pos2) -> Option<Popup> {
    let kind = match node {
        Node::Gallery { items, .. } => PopupKind::Items(items.clone()),
        Node::Menu(m) => PopupKind::Menu(m.clone()),
        _ => return None,
    };
    Some(Popup { kind, pos, opened_at: ctx.input(|i| i.time) })
}

// “表格样式”的菜单和“插入表格”子命令共用操作名，按键只展开顶层菜单。
pub(crate) fn keytip_popup(ctx: &egui::Context, tab: &super::Tab, action: &str) -> Option<Popup> {
    fn find<'a>(nodes: &'a [Node], action: &str) -> Option<&'a Node> {
        nodes.iter().find_map(|node| match node {
            Node::Box { children, .. } => find(children, action),
            Node::Menu(menu) if menu.ctl.enabled && menu.ctl.keytip.is_some() && menu.ctl.action() == action => Some(node),
            _ => None,
        })
    }
    let node = tab.groups.iter().find_map(|group| {
        if group.id == "GroupStyles" {
            group.children.iter().find(|n| style_menu_ctl(n).is_some_and(|c| c.action() == action))
        } else {
            find(&group.children, action)
        }
    })?;
    let anchor = egui::Id::new(("style_keytip", action));
    let pos = ctx.data(|d| d.get_temp::<egui::Pos2>(anchor))
        .unwrap_or_else(|| ctx.available_rect().left_top());
    style_menu_popup(ctx, node, pos)
}

fn style_menu_width(ui: &egui::Ui, g: &Group) -> f32 {
    g.children.iter().filter_map(style_menu_ctl)
        .map(|ctl| measure(ui, &style_menu_label(ctl), 12.0) + MENU_BUTTON_PADDING)
        .fold(52.0, f32::max)
}

/// 样式组始终纵排三个下拉菜单，其他组在宽度不足时排成 3–4 列小图标。
fn group_compact(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, g: &Group) {
    let style_width = (g.id == "GroupStyles").then(|| style_menu_width(ui, g));
    let rc = RibbonFrameCtx { style_width, icons_only: g.compact_icons_only, ..rc };
    let w = style_width.unwrap_or(g.compact_w);
    let x0 = ui.cursor().min.x;
    let mut leaves = Vec::new();
    compact_leaves(&g.children, &mut leaves);
    let cols = if style_width.is_some() { 1 } else if leaves.len() >= 6 { 4 } else { 3 };
    let rows_count = leaves.len().div_ceil(cols);
    let (pad_top, row_gap) = if rows_count <= 2 { (10.0, 8.0) } else { (0.0, 2.0) };
    let body = |ui: &mut egui::Ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(w, 76.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(w);
                ui.set_max_width(w);
                ui.spacing_mut().item_spacing.y = row_gap;
                if pad_top > 0.0 {
                    ui.add_space(pad_top);
                }
                for row in leaves.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(2.0, 2.0);
                        for n in row {
                            node_compact(app, ui, rc, n);
                        }
                    });
                }
            },
        );
    };
    let g_label = crate::i18n::tr_ribbon_label(&g.id, &g.label, false);
    match &g.launcher {
        Some(l) => {
            // 紧凑组也要保留右下角的对话框启动器，否则“格式单元格”会丢。
            let tip = crate::i18n::tr_ribbon_tip(l.screentip.as_deref().unwrap_or(""));
            let hit = ui_kit::group_l_tip(ui, g_label, &g.id, tip, body);
            if hit {
                let action = l.action().to_string();
                app.ribbon_action(&action, ui.ctx());
            }
        }
        None => {
            let _ = ui_kit::group(ui, g_label, body);
        }
    }
    if crate::debug_flags::panel_log() {
        eprintln!(
            "[compact] {:20} leaves={} target_w={w:.0} actual={:.0} h={:.0}",
            g.label,
            leaves.len(),
            ui.cursor().min.x - x0,
            ui.min_rect().height()
        );
    }
}

fn compact_leaves<'a>(list: &'a [Node], out: &mut Vec<&'a Node>) {
    for n in list {
        match n {
            Node::Box { children, .. } => compact_leaves(children, out),
            Node::Button(_)
            | Node::Toggle(_)
            | Node::Split { .. }
            | Node::Menu(_)
            | Node::DropDown { .. }
            | Node::Gallery { .. }
            | Node::ComboBox { .. }
            | Node::EditBox { .. }
            | Node::Slider { .. } => out.push(n),
            Node::Label(_) | Node::Spacer(_) | Node::Separator => {}
        }
    }
}

fn node_compact(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, n: &Node) {
    if (rc.style_width.is_some() || matches!(n, Node::Gallery { .. }))
        && let Some(ctl) = style_menu_ctl(n)
    {
        let st = app.ctl_state_with_style(&ctl.id, rc.cur);
        if !st.visible {
            return;
        }
        let enabled = on_enabled(ctl, &st);
        let name = ctl_label(ctl, &st, false);
        let resp = ui.add_enabled_ui(enabled, |ui| {
            let icon = ctl.image.as_deref().and_then(icon_of).unwrap_or(Icon::CellStyle);
            let label = layout_text(ui, &style_menu_label(ctl), 12.0);
            let w = rc.style_width.unwrap_or(label.size().x + MENU_BUTTON_PADDING);
            let resp = menu_trigger(ui, icon, label, w, false);
            attach_lazy_tip(resp, st.tip.as_deref(), ctl)
        }).inner;
        if rc.a11y {
            ui_kit::a11y_name(&resp, &name, enabled, None);
        }
        if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled
            && let Some(key) = &ctl.keytip
            && key.starts_with(&app.chrome.keytip_prefix)
        {
            draw_keytip(ui, key, resp.rect);
            let anchor = egui::Id::new(("style_keytip", ctl.action()));
            ui.ctx().data_mut(|d| d.insert_temp(anchor, resp.rect.left_bottom()));
        }
        if resp.clicked() && enabled {
            app.chrome.ribbon_sub = None;
            app.chrome.ribbon_popup = style_menu_popup(ui.ctx(), n, resp.rect.left_bottom());
        }
        return;
    }
    // 压缩态是“小图标”，不是把大按钮等比缩小。两字标签照常显示；有长标签的组能走到这里，
    // 说明它以图标为主（如对齐方式），整组统一只画图标，完整文字放进 screentip。
    let icon_ctl = |c: &Ctl| -> Ctl {
        let mut c = c.clone();
        c.size = Size::Normal;
        c.width = Some(28.0);
        if let Some(label) = c.label.take() {
            if rc.icons_only && c.image.is_some() {
                if c.screentip.is_none() && c.supertip.is_none() {
                    c.screentip = Some(label);
                }
            } else {
                c.label = Some(label);
            }
        }
        c
    };
    match n {
        Node::Button(c) => {
            let c = icon_ctl(c);
            button(app, ui, rc, &c, false);
        }
        Node::Toggle(c) => {
            let c = icon_ctl(c);
            button(app, ui, rc, &c, true);
        }
        Node::Split { ctl, menu } => {
            let mut ctl = icon_ctl(ctl);
            ctl.width = Some(28.0);
            split(app, ui, rc, &ctl, menu);
        }
        Node::Menu(m) => {
            let c = icon_ctl(&m.ctl);
            menu_a11y(app, ui, rc, &c, m, None);
        }
        Node::DropDown { ctl, items } => {
            let mut ctl = ctl.clone();
            ctl.size = Size::Normal;
            ctl.width = Some(ctl.width.unwrap_or(84.0).min(84.0));
            dropdown(app, ui, rc, &ctl, items);
        }
        Node::Gallery { .. } => unreachable!("handled by the compact style menu"),
        Node::ComboBox { ctl, items, width } => {
            let mut ctl = ctl.clone();
            ctl.size = Size::Normal;
            combo(app, ui, rc, &ctl, items, (*width).min(90.0));
        }
        Node::EditBox {
            ctl,
            hint,
            password,
            width,
        } => {
            let mut ctl = ctl.clone();
            ctl.size = Size::Normal;
            edit(app, ui, rc, &ctl, hint, *password, (*width).min(90.0));
        }
        Node::Slider { ctl, min, max } => {
            let mut ctl = ctl.clone();
            ctl.size = Size::Normal;
            slider(app, ui, rc, &ctl, *min, *max);
        }
        Node::Box { .. } | Node::Label(_) | Node::Spacer(_) | Node::Separator => {}
    }
}

fn node(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, n: &Node) {
    match n {
        Node::Button(c) => button(app, ui, rc, c, false),
        Node::Toggle(c) => button(app, ui, rc, c, true),
        Node::Split { ctl, menu } => split(app, ui, rc, ctl, menu),
        Node::Menu(m) => menu(app, ui, rc, m),
        Node::DropDown { ctl, items } => dropdown(app, ui, rc, ctl, items),
        Node::Gallery { .. } => node_compact(app, ui, rc, n),
        Node::ComboBox { ctl, items, width } => combo(app, ui, rc, ctl, items, *width),
        Node::EditBox {
            ctl,
            hint,
            password,
            width,
        } => edit(app, ui, rc, ctl, hint, *password, *width),
        Node::Label(l) => label(app, ui, rc, l),
        Node::Slider { ctl, min, max } => slider(app, ui, rc, ctl, *min, *max),
        Node::Box {
            vertical,
            top,
            gap,
            children,
        } => {
            if *vertical {
                let (eff_top, eff_gap) = if *top == 0.0 && children.len() == 2 {
                    (10.0, (*gap).max(6.0))
                } else {
                    (*top, *gap)
                };
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = eff_gap;
                    if eff_top > 0.0 {
                        ui.add_space(eff_top);
                    }
                    nodes(app, ui, rc, children);
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    nodes(app, ui, rc, children);
                });
            }
        }
        Node::Spacer(w) => {
            ui.add_space(*w);
        }
        Node::Separator => ui_kit::hairline(ui),
    }
}

// ---------------------------------------------------------------- 控件

fn on_enabled(c: &Ctl, st: &super::CtlState) -> bool {
    c.enabled && st.enabled
}

fn tip_of(c: &Ctl) -> String {
    let a = c.screentip.as_deref().map(crate::i18n::tr_ribbon_tip);
    let b = c.supertip.as_deref().map(crate::i18n::tr_ribbon_tip);
    let mut s = match (a, b) {
        (Some(a), Some(b)) => format!("{a}\n{b}"),
        (Some(a), None) => a.to_owned(),
        (None, Some(b)) => b.to_owned(),
        (None, None) => String::new(),
    };
    // 命令表里登记的快捷键直接写进 tooltip，避免帮助文字与实际按键不符
    if let Some(cmd) = crate::command::by_action(c.action()) {
        s = if s.is_empty() {
            cmd.tip()
        } else {
            format!("{s} ({})", cmd.shortcut())
        };
    }
    s
}

#[inline]
fn ctl_label<'a>(c: &'a Ctl, st: &'a super::CtlState, mid: bool) -> std::borrow::Cow<'a, str> {
    if let Some(l) = st.label.as_deref() {
        if crate::i18n::is_en() {
            std::borrow::Cow::Owned(crate::i18n::tr_dynamic_label(l))
        } else {
            std::borrow::Cow::Borrowed(l)
        }
    } else if let Some(l) = c.label.as_deref() {
        std::borrow::Cow::Borrowed(crate::i18n::tr_ribbon_label(&c.id, l, mid))
    } else {
        std::borrow::Cow::Borrowed("")
    }
}

#[inline]
fn layout_big_text(ui: &egui::Ui, text: &str) -> std::sync::Arc<egui::Galley> {
    if !text.contains('\n') {
        return layout_text(ui, text, 12.0);
    }
    let col = if ui.is_enabled() {
        ui_kit::text_color(ui.visuals())
    } else {
        ui_kit::disabled_color(crate::theme::palette())
    };
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        FontId::proportional(11.0),
        col,
        f32::INFINITY,
    );
    job.halign = egui::Align::Center;
    ui.fonts(|f| f.layout_job(job))
}

#[inline]
fn layout_text(ui: &egui::Ui, text: &str, size: f32) -> std::sync::Arc<egui::Galley> {
    let col = if ui.is_enabled() {
        ui_kit::text_color(ui.visuals())
    } else {
        ui_kit::disabled_color(crate::theme::palette())
    };
    ui.painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(size), col)
}

fn measure(ui: &egui::Ui, text: &str, size: f32) -> f32 {
    layout_text(ui, text, size).size().x
}

fn draw_keytip(ui: &egui::Ui, key: &str, rect: Rect) {
    if key.is_empty() {
        return;
    }
    if crate::debug_flags::keytip_log() {
        eprintln!("[keytip] draw {key} at {rect:?}");
    }
    let pal = crate::theme::palette();
    let w = (key.chars().count() as f32 * 6.5 + 7.0).max(16.0);
    let b = Rect::from_min_size(
        egui::pos2(rect.right() - w - 1.0, rect.bottom() - 13.0),
        Vec2::new(w, 14.0),
    );
    let fill = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.text
    } else {
        Color32::from_rgb(38, 43, 52)
    };
    let ink = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.page_bg
    } else {
        Color32::WHITE
    };
    ui.painter().rect(
        b,
        3.0,
        fill,
        egui::Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        b.center(),
        Align2::CENTER_CENTER,
        key,
        FontId::proportional(10.0),
        ink,
    );
}

#[inline]
fn attach_lazy_tip(resp: egui::Response, st_tip: Option<&str>, c: &Ctl) -> egui::Response {
    if resp.hovered() || resp.contains_pointer() {
        let tip = st_tip
            .map(crate::i18n::tr_dynamic_label)
            .unwrap_or_else(|| tip_of(c));
        if !tip.is_empty() {
            return ui_kit::on_hover_command_tip(resp, &tip);
        }
    }
    resp
}

fn button(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, c: &Ctl, toggle: bool) {
    button_a11y(app, ui, rc, c, toggle, None);
}

fn button_a11y(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    c: &Ctl,
    toggle: bool,
    a11y_full: Option<&str>,
) {
    let st = app.ctl_state_with_style(&c.id, rc.cur);
    if !st.visible {
        return;
    }
    let label_cow = ctl_label(c, &st, rc.mid);
    let label: &str = label_cow.as_ref();
    // XML 对两个求解命令复用了同一图标。规划求解使用计算器，单变量求解保留靶心。
    let icon = if c.id == "Solver" { Some(Icon::Calc) } else { c.image.as_deref().and_then(icon_of) };
    let on = toggle && st.checked;
    let enabled = on_enabled(c, &st);

    let resp = ui.add_enabled_ui(enabled, |ui| {
        if matches!(c.id.as_str(), "Bold" | "Italic" | "Underline") {
            let r = ui_kit::text_toggle(
                ui,
                if c.id == "Bold" {
                    "B"
                } else if c.id == "Italic" {
                    "I"
                } else {
                    "U"
                },
                on,
                "",
                c.id == "Bold",
                c.id == "Italic",
                c.id == "Underline",
            );
            return attach_lazy_tip(r, st.tip.as_deref(), c);
        }
        if matches!(c.id.as_str(), "FillColor" | "FontColor") {
            let col = st.swatch.unwrap_or(Color32::from_rgb(128, 128, 128));
            let r = ui_kit::color_button(
                ui,
                if c.id == "FontColor" { Icon::FontColor } else { Icon::Fill },
                col,
                "",
            );
            return attach_lazy_tip(r, st.tip.as_deref(), c);
        }
        match c.size {
            Size::Large => {
                let galley = (!label.is_empty()).then(|| layout_big_text(ui, label));
                let tw = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
                let w = c.width.unwrap_or(44.0).max(tw + 14.0);
                let ic = icon.unwrap_or(Icon::Grid);
                let r = ui_kit::big_sized_galley(ui, ic, galley, Vec2::new(w, 76.0));
                attach_lazy_tip(r, st.tip.as_deref(), c)
            }
            Size::Normal => {
                if label.is_empty() {
                    let r = ui_kit::small_on(ui, icon.unwrap_or(Icon::Grid), on, "");
                    ui_kit::focus_ring(ui, &r, r.rect, 3.0);
                    attach_lazy_tip(r, st.tip.as_deref(), c)
                } else {
                    let galley = layout_text(ui, label, 12.0);
                    let min_w = (16.0 + 5.0 + galley.size().x + 12.0).max(24.0);
                    let w = c.width.unwrap_or(min_w).max(min_w);
                    let r = ui_kit::labeled_w_on_galley(
                        ui,
                        icon.unwrap_or(Icon::Grid),
                        Some(galley),
                        w,
                        on,
                        "",
                    );
                    ui_kit::focus_ring(ui, &r, r.rect, 3.0);
                    attach_lazy_tip(r, st.tip.as_deref(), c)
                }
            }
        }
    });
    // UI-24.2：功能区按钮在 UIA 里要有名字/角色/禁用状态（未启用 AccessKit 时零分配跳过）
    if rc.a11y {
        let tip = st
            .tip
            .as_deref()
            .map(crate::i18n::tr_dynamic_label)
            .unwrap_or_else(|| tip_of(c));
        let a11y_full_tr = a11y_full.map(|f| crate::i18n::tr_ribbon_label(&c.id, f, false));
        let name = a11y_full_tr
            .or_else(|| (!label.is_empty()).then_some(label))
            .unwrap_or(&tip);
        ui_kit::a11y_name(
            &resp.inner,
            name,
            enabled,
            if toggle { Some(on) } else { None },
        );
        if !tip.is_empty() && name != tip {
            let _ = ui.ctx().accesskit_node_builder(resp.inner.id, |node| node.set_description(tip));
        }
    }
    if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
        if let Some(k) = &c.keytip {
            if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                draw_keytip(ui, k, resp.inner.rect);
            }
        }
    }
    if resp.inner.double_clicked() && c.action() == "FormatPainter" {
        app.clipboard.painter_double = true;
    }
    if resp.inner.clicked() {
        let action = c.action().to_string();
        app.ribbon_action(&action, ui.ctx());
    }
}

fn split(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    ctl: &Ctl,
    menu_def: &Menu,
) {
    split_a11y(app, ui, rc, ctl, menu_def, None);
}

fn split_a11y(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    ctl: &Ctl,
    menu_def: &Menu,
    a11y_full: Option<&str>,
) {
    let st = app.ctl_state_with_style(&ctl.id, rc.cur);
    if !st.visible {
        return;
    }
    let label_cow = ctl_label(ctl, &st, rc.mid);
    let label: &str = label_cow.as_ref();
    let a11y_full_tr = a11y_full.map(|f| crate::i18n::tr_ribbon_label(&ctl.id, f, false));
    let icon = ctl.image.as_deref().and_then(icon_of).unwrap_or(Icon::Grid);
    let on = st.checked;
    let enabled = on_enabled(ctl, &st);
    let mut open = false;
    let mut pos = egui::pos2(0.0, 0.0);
    let keytip_rect;
    let main_clicked;

    match ctl.size {
        Size::Large => {
            let galley = (!label.is_empty()).then(|| layout_big_text(ui, label));
            let tw = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
            let w = ctl.width.unwrap_or(44.0).max(tw + 14.0);
            let (r, ar) = ui
                .add_enabled_ui(enabled, |ui| {
                    ui_kit::big_sized_split_on_galley(ui, icon, galley, Vec2::new(w, 76.0), on)
                })
                .inner;
            let r = if !ar.hovered() && !ar.contains_pointer() {
                attach_lazy_tip(r, st.tip.as_deref(), ctl)
            } else {
                r
            };
            // UI-24.2：大号拆分按钮的主体和箭头是两个点击区，各自要有名字与悬停提示
            if rc.a11y || ar.hovered() {
                let a11y_lbl = a11y_full_tr.unwrap_or(label);
                let opt_lbl = if crate::i18n::is_en() {
                    format!("{a11y_lbl} options")
                } else {
                    format!("{a11y_lbl} 选项")
                };
                if rc.a11y {
                    let tip = st
                        .tip
                        .as_deref()
                        .map(crate::i18n::tr_dynamic_label)
                        .unwrap_or_else(|| tip_of(ctl));
                    if !a11y_lbl.is_empty() {
                        let mut main = r.rect;
                        main.max.y = main.max.y.min(ar.rect.top());
                        ui_kit::a11y_name_rect_toggled(
                            &r,
                            a11y_lbl,
                            enabled,
                            main,
                            ui.ctx(),
                            matches!(ctl.id.as_str(), "SortFilter").then_some(on),
                        );
                        if !tip.is_empty() && a11y_lbl != tip {
                            let _ = ui.ctx().accesskit_node_builder(r.id, |node| {
                                node.set_description(tip);
                            });
                        }
                    }
                    ui_kit::a11y_name(&ar, &opt_lbl, enabled, None);
                }
                if ar.hovered() {
                    let _ = ar.clone().on_hover_text(opt_lbl);
                }
            }
            keytip_rect = r.rect;
            main_clicked = enabled && r.clicked();
            if ar.clicked() && enabled {
                open = true;
                pos = egui::pos2(ar.rect.left(), ar.rect.bottom());
            }
        }
        Size::Normal => {
            let aw = ctl.arrow.unwrap_or(14.0).max(14.0);
            let (mr, ar) = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let main = ui.add_enabled_ui(enabled, |ui| {
                        let r = match ctl.id.as_str() {
                            "Bold" => ui_kit::text_toggle(ui, "B", on, "", true, false, false),
                            "Italic" => ui_kit::text_toggle(ui, "I", on, "", false, true, false),
                            "Underline" => {
                                ui_kit::text_toggle(ui, "U", on, "", false, false, true)
                            }
                            "FillColor" | "FontColor" => {
                                let col = st.swatch.unwrap_or(Color32::from_rgb(128, 128, 128));
                                ui_kit::color_button(
                                    ui,
                                    icon,
                                    col,
                                    "",
                                )
                            }
                            _ if label.is_empty() => ui_kit::small_on(ui, icon, on, ""),
                            _ => {
                                let galley = layout_text(ui, label, 12.0);
                                let min_w = (16.0 + 5.0 + galley.size().x + 10.0).max(24.0);
                                let w = ctl.width.unwrap_or(min_w).max(min_w);
                                let resp = ui_kit::labeled_w_on_galley(ui, icon, Some(galley), w, on, "");
                                if ctl.id == "ToggleSpotlight"
                                    && let Some(sw) = st.swatch
                                {
                                    let bar_r = Rect::from_min_size(
                                        egui::pos2(resp.rect.left() + 6.0, resp.rect.bottom() - 3.5),
                                        Vec2::new(14.0, 2.0),
                                    );
                                    ui.painter().rect_filled(bar_r, 1.0, sw);
                                }
                                resp
                            }
                        };
                        if !matches!(ctl.id.as_str(), "Bold" | "Italic" | "Underline" | "FillColor" | "FontColor") {
                            ui_kit::focus_ring(ui, &r, r.rect, 3.0);
                        }
                        attach_lazy_tip(r, st.tip.as_deref(), ctl)
                    });
                    let ar = ui
                        .add_enabled_ui(enabled, |ui| {
                            let r = ui_kit::arrow_glyph_button(
                                ui,
                                Vec2::new(aw, 24.0),
                                crate::theme::palette().text_weak,
                            );
                            ui_kit::focus_ring(ui, &r, r.rect, 3.0);
                            r
                        })
                        .inner;
                    if enabled && (main.inner.hovered() || ar.hovered()) {
                        let pair_rect = main.inner.rect.union(ar.rect);
                        let pal = crate::theme::palette();
                        ui.painter().rect_stroke(
                            pair_rect,
                            4.0,
                            egui::Stroke::new(1.0_f32, pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(ar.rect.left(), pair_rect.top() + 3.0),
                                egui::pos2(ar.rect.left(), pair_rect.bottom() - 3.0),
                            ],
                            egui::Stroke::new(1.0_f32, pal.card_border),
                        );
                    }
                    (main.inner, ar)
                })
                .inner;
            keytip_rect = mr.rect;
            if rc.a11y || ar.hovered() {
                let name = a11y_full_tr.filter(|s| !s.is_empty())
                    .or_else(|| (!label.is_empty()).then_some(label))
                    .or_else(|| ctl.screentip.as_deref().map(crate::i18n::tr_ribbon_tip))
                    .unwrap_or(ctl.action());
                let options = if crate::i18n::is_en() {
                    format!("{name} options")
                } else {
                    format!("{name} 选项")
                };
                if rc.a11y {
                    ui_kit::a11y_name(
                        &mr,
                        name,
                        enabled,
                        matches!(ctl.id.as_str(), "Underline" | "ToggleSpotlight").then_some(on),
                    );
                    ui_kit::a11y_name(&ar, &options, enabled, None);
                }
                if ar.hovered() {
                    ar.clone().on_hover_text(options);
                }
            }
            main_clicked = mr.clicked();
            if (ar.clicked() || (ctl.id == "ToggleSpotlight" && mr.secondary_clicked())) && enabled {
                open = true;
                pos = ar.rect.left_bottom();
            }
        }
    }

    if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
        if let Some(k) = &ctl.keytip {
            if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                draw_keytip(ui, k, keytip_rect);
            }
        }
    }
    if main_clicked {
        let action = ctl.action().to_string();
        app.ribbon_action(&action, ui.ctx());
    }
    if open {
        app.chrome.ribbon_sub = None;
        if ctl.id == "FillColor" || ctl.id == "FontColor" {
            let want_font = ctl.id == "FontColor";
            app.chrome.color_popup_pos = Some(pos);
            app.chrome.color_popup = if app.chrome.color_popup == Some(want_font) { None } else { Some(want_font) };
            app.chrome.ribbon_popup = None;
        } else if ctl.id == "ToggleSpotlight" {
            app.chrome.ribbon_popup = None;
            app.chrome.color_popup = None;
            crate::frame_pipeline::close_status_appearance_popover(ui.ctx());
            crate::frame_pipeline::close_status_zoom_popover(ui.ctx());
            let anchor = Rect::from_min_max(
                egui::pos2(keytip_rect.left(), keytip_rect.top()),
                egui::pos2(pos.x + 16.0, pos.y),
            );
            crate::spotlight::toggle_popover(
                ui.ctx(),
                anchor,
                crate::spotlight::PopoverPlacement::BelowLeft,
                crate::spotlight::PopoverSource::Ribbon,
            );
        } else {
            app.chrome.ribbon_popup = Some(Popup {
                kind: PopupKind::Menu(menu_def.clone()),
                pos,
                opened_at: ui.input(|i| i.time),
            });
        }
    }
}

fn menu(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, m: &Menu) {
    menu_a11y(app, ui, rc, &m.ctl, m, None);
}

fn menu_a11y(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    ctl: &Ctl,
    menu_def: &Menu,
    a11y_full: Option<&str>,
) {
    let st = app.ctl_state_with_style(&ctl.id, rc.cur);
    if !st.visible {
        return;
    }
    let label_cow = ctl_label(ctl, &st, rc.mid);
    let label: &str = label_cow.as_ref();
    let a11y_full_tr = a11y_full.map(|f| crate::i18n::tr_ribbon_label(&ctl.id, f, false));
    let enabled = on_enabled(ctl, &st);
    let icon = ctl.image.as_deref().and_then(icon_of);
    if ctl.size == Size::Large {
        let galley = (!label.is_empty()).then(|| layout_big_text(ui, label));
        let tw = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
        let min_large = if a11y_full.is_some() { 46.0 } else { 58.0 };
        let w = ctl.width.unwrap_or(min_large).max(tw + 14.0);
        let ic = icon.unwrap_or(Icon::Grid);
        let r = ui.add_enabled_ui(enabled, |ui| {
            let resp = if ctl.id == "InsertShapesMenu" || ctl.id == "DrawInsertShapesMenu" {
                let pal = crate::theme::palette();
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 76.0), Sense::click());
                let bg = ui_kit::anim_state_bg(
                    ui.ctx(),
                    resp.id,
                    enabled,
                    false,
                    resp.hovered(),
                    resp.is_pointer_button_down_on(),
                    pal.theme.is_dark(),
                );
                if bg != Color32::TRANSPARENT {
                    ui.painter().rect_filled(rect, 5.0, bg);
                }
                ui_kit::focus_ring(ui, &resp, rect, 5.0);
                let col = if enabled { pal.text } else { ui_kit::disabled_color(pal) };
                let icon_rect = Rect::from_center_size(
                    egui::pos2(rect.center().x, rect.top() + 22.0),
                    Vec2::splat(26.0),
                );
                crate::ui_icons::draw_shapes_vector(ui.painter(), icon_rect, col);
                if let Some(g) = galley {
                    let pos = Align2::CENTER_CENTER
                        .anchor_size(egui::pos2(rect.center().x, rect.bottom() - 23.0), g.size())
                        .min;
                    ui.painter().galley(pos, g, col);
                }
                ui_kit::caret(
                    ui,
                    egui::pos2(rect.center().x, rect.bottom() - 8.5),
                    if enabled { pal.text_weak } else { ui_kit::disabled_color(pal) },
                );
                resp
            } else {
                ui_kit::big_sized_menu_galley(ui, ic, galley, Vec2::new(w, 76.0))
            };
            attach_lazy_tip(resp, st.tip.as_deref(), ctl)
        }).inner;
        if rc.a11y {
            let a11y_lbl = a11y_full_tr.unwrap_or(label);
            ui_kit::a11y_name(&r, a11y_lbl, enabled, None);
        }
        if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
            if let Some(k) = &ctl.keytip {
                if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                    ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new(("style_keytip", ctl.action())), r.rect.left_bottom()));
                    draw_keytip(ui, k, r.rect);
                }
            }
        }
        if r.clicked() && enabled {
            app.chrome.ribbon_sub = None;
            app.chrome.ribbon_popup = Some(Popup {
                kind: PopupKind::Menu(menu_def.clone()),
                pos: r.rect.left_bottom(),
                opened_at: ui.input(|i| i.time),
            });
        }
        return;
    }
    let clicked = ui.add_enabled_ui(enabled, |ui| {
        let galley = (!label.is_empty()).then(|| layout_text(ui, label, 12.0));
        let tw = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
        let min_w = if label.is_empty() {
            28.0
        } else if icon.is_some() {
            (16.0 + 5.0 + tw + 22.0).max(28.0)
        } else {
            (tw + 24.0).max(28.0)
        };
        let w = ctl.width.unwrap_or(min_w).max(min_w);
        let (rect, r) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
        let pal = crate::theme::palette();
        let bg = ui_kit::anim_state_bg(
            ui.ctx(),
            r.id,
            enabled,
            false,
            r.hovered(),
            r.is_pointer_button_down_on(),
            pal.theme.is_dark(),
        );
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 4.0, bg);
        }
        let dis = ui_kit::disabled_color(pal);
        let ink = if enabled { pal.text } else { dis };
        let mut content = rect.shrink2(Vec2::new(if icon.is_some() { 6.0 } else { 8.0 }, 0.0));
        content.max.x = rect.right() - 14.0;
        if let Some(ic) = icon {
            let glyph = if galley.is_some() {
                Rect::from_center_size(content.left_center() + Vec2::new(8.0, 0.0), Vec2::splat(16.0))
            } else {
                Rect::from_center_size(content.center(), Vec2::splat(14.0))
            };
            crate::ui_icons::draw_control(ui, glyph, ic, ink, enabled);
            content.min.x = glyph.right() + 5.0;
        }
        if let Some(galley) = galley {
            let pos = Align2::LEFT_CENTER.anchor_size(content.left_center(), galley.size()).min;
            ui.painter_at(content).galley(pos, galley, ink);
        }
        ui_kit::caret(ui, egui::pos2(rect.right() - 7.0, rect.center().y + 0.5),
            if enabled { pal.text_weak } else { dis });
        attach_lazy_tip(r, st.tip.as_deref(), ctl)
    });
    if rc.a11y {
        let name = a11y_full_tr.or_else(|| (!label.is_empty()).then_some(label))
            .or_else(|| ctl.screentip.as_deref().map(crate::i18n::tr_ribbon_tip))
            .unwrap_or(ctl.action());
        ui_kit::a11y_name(&clicked.inner, name, enabled, None);
    }
    ui_kit::focus_ring(ui, &clicked.inner, clicked.inner.rect, 4.0);
    if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
        if let Some(k) = &ctl.keytip {
            if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new(("style_keytip", ctl.action())), clicked.inner.rect.left_bottom()));
                draw_keytip(ui, k, clicked.inner.rect);
            }
        }
    }
    if clicked.inner.clicked() {
        app.chrome.ribbon_sub = None;
        app.chrome.ribbon_popup = Some(Popup {
            kind: PopupKind::Menu(menu_def.clone()),
            pos: clicked.inner.rect.left_bottom(),
            opened_at: ui.input(|i| i.time),
        });
    }
}

/// Value choices sit on a quiet, crisp resting input surface (`grid_bg` + soft 1px `chrome_separator`
/// border) so combos and dropdowns read as clear controls without visual clutter.
fn paint_value_selector(ui: &egui::Ui, resp: &egui::Response, popup: Option<&Popup>) {
    let rect = resp.rect;
    let open = popup.is_some_and(|p| matches!(p.kind, PopupKind::Items(_)) && p.pos.distance_sq(rect.left_bottom()) < 1.0);
    let pal = crate::theme::palette();
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("val_sel_hov"), resp.hovered() && !open);
    let bg = if open || resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(pal.grid_bg, pal.hover, hov_t)
    };
    let border_col = if open || resp.has_focus() {
        pal.accent
    } else {
        ui_kit::lerp_color(pal.chrome_separator(), pal.card_border, hov_t)
    };
    ui.painter().rect(
        rect,
        4.0,
        bg,
        egui::Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );
}

fn dropdown(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    c: &Ctl,
    items: &[Item],
) {
    let st = app.ctl_state_with_style(&c.id, rc.cur);
    if !st.visible {
        return;
    }
    let text_owned: Option<String> = st.text.as_deref().map(crate::i18n::tr_dynamic_label);
    let text: &str = text_owned
        .as_deref()
        .or_else(|| c.label.as_deref().map(|l| crate::i18n::tr_ribbon_label(&c.id, l, rc.mid)))
        .or_else(|| items.first().map(|i| crate::i18n::tr_ribbon_label(&i.id, &i.label, false)))
        .unwrap_or("");
    let enabled = on_enabled(c, &st);
    let clicked = ui.add_enabled_ui(enabled, |ui| {
        let galley = layout_text(ui, text, 12.0);
        let mut width = c
            .width
            .unwrap_or_else(|| 96.0_f32.max(galley.size().x + 30.0));
        if crate::i18n::is_en() {
            width = width.max((galley.size().x + 26.0).min(156.0));
        }
        let (rect, r) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
        let enabled = ui.is_enabled();
        let pal = crate::theme::palette();
        paint_value_selector(ui, &r, app.chrome.ribbon_popup.as_ref());
        let text_clip = Rect::from_min_max(
            egui::pos2(rect.left() + 6.0, rect.top() + 1.0),
            egui::pos2((rect.right() - 16.0).max(rect.left() + 6.0), rect.bottom() - 1.0),
        );
        let pos = Align2::LEFT_CENTER
            .anchor_size(egui::pos2(rect.left() + 7.0, rect.center().y), galley.size())
            .min;
        let dis = ui_kit::disabled_color(pal);
        ui.painter_at(text_clip).galley(
            pos,
            galley,
            if enabled { pal.text } else { dis },
        );
        ui_kit::caret(
            ui,
            egui::pos2(rect.right() - 8.0, rect.center().y),
            if enabled { pal.text_weak } else { dis },
        );
        ui_kit::focus_ring(ui, &r, rect, 4.0);
        attach_lazy_tip(r, st.tip.as_deref(), c)
    });
    // UI-24.2：自绘下拉在 UIA 里要有名字（当前值 + 说明）
    if rc.a11y {
        let tip = tip_of(c);
        let name = if tip.is_empty() {
            if crate::i18n::is_en() { format!("{text} (dropdown)") } else { format!("{text}（下拉）") }
        } else if crate::i18n::is_en() {
            format!("{text}, {tip}")
        } else {
            format!("{text}，{tip}")
        };
        ui_kit::a11y_name(&clicked.inner, &name, enabled, None);
    }
    if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
        if let Some(k) = &c.keytip {
            if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                draw_keytip(ui, k, clicked.inner.rect);
            }
        }
    }
    if clicked.inner.clicked() {
        app.chrome.ribbon_sub = None;
        app.chrome.ribbon_popup = Some(Popup {
            kind: PopupKind::Items(items.to_vec()),
            pos: clicked.inner.rect.left_bottom(),
            opened_at: ui.input(|i| i.time),
        });
    }
}

fn combo(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    c: &Ctl,
    items: &[Item],
    width: f32,
) {
    // 字体、字号是 Excel 的「可编辑组合框」，外观单独做
    match c.id.as_str() {
        "Font" => return font_combo(app, ui, rc, width),
        "FontSize" => return size_combo(app, ui, rc, width),
        _ => {}
    }
    let st = app.ctl_state_with_style(&c.id, rc.cur);
    if !st.visible {
        return;
    }
    let cur_owned: Option<String> = st.text.as_deref().map(crate::i18n::tr_dynamic_label);
    let cur: &str = cur_owned
        .as_deref()
        .or_else(|| items.first().map(|i| crate::i18n::tr_ribbon_label(&i.id, &i.label, false)))
        .unwrap_or("");
    let enabled = on_enabled(c, &st);
    let clicked = ui.add_enabled_ui(enabled, |ui| {
        let w = c.width.unwrap_or(width).max(52.0);
        let (rect, r) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
        let pal = crate::theme::palette();
        paint_value_selector(ui, &r, app.chrome.ribbon_popup.as_ref());
        let dis = ui_kit::disabled_color(pal);
        let text_clip = Rect::from_min_max(
            egui::pos2(rect.left() + 6.0, rect.top() + 1.0),
            egui::pos2((rect.right() - 16.0).max(rect.left() + 6.0), rect.bottom() - 1.0),
        );
        ui.painter_at(text_clip).text(
            egui::pos2(rect.left() + 7.0, rect.center().y),
            Align2::LEFT_CENTER,
            cur,
            FontId::proportional(12.0),
            if enabled { pal.text } else { dis },
        );
        ui_kit::caret(
            ui,
            egui::pos2(rect.right() - 8.0, rect.center().y),
            if enabled { pal.text_weak } else { dis },
        );
        ui_kit::focus_ring(ui, &r, rect, 4.0);
        attach_lazy_tip(r, st.tip.as_deref(), c)
    });
    if rc.a11y {
        let tip = tip_of(c);
        let name = if tip.is_empty() {
            if crate::i18n::is_en() { format!("{cur} (dropdown)") } else { format!("{cur}（下拉）") }
        } else if crate::i18n::is_en() {
            format!("{cur}, {tip}")
        } else {
            format!("{cur}，{tip}")
        };
        ui_kit::a11y_name(&clicked.inner, &name, enabled, None);
    }
    if app.chrome.keytips && app.chrome.keytip_tab.is_some() && enabled {
        if let Some(k) = &c.keytip {
            if app.chrome.keytip_prefix.is_empty() || k.starts_with(&app.chrome.keytip_prefix) {
                draw_keytip(ui, k, clicked.inner.rect);
            }
        }
    }
    if clicked.inner.clicked() {
        app.chrome.ribbon_sub = None;
        app.chrome.ribbon_popup = Some(Popup {
            kind: PopupKind::Items(items.to_vec()),
            pos: clicked.inner.rect.left_bottom(),
            opened_at: ui.input(|i| i.time),
        });
    }
}

fn edit(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    c: &Ctl,
    hint: &str,
    password: bool,
    width: f32,
) {
    let st = app.ctl_state_with_style(&c.id, rc.cur);
    if !st.visible {
        return;
    }
    ui.add_enabled_ui(on_enabled(c, &st), |ui| {
        ui.spacing_mut().interact_size.y = 21.0;
        let buf: &mut String = match c.id.as_str() {
            "JoinAddress" => &mut app.dialogs.collab_chart_app.join_addr,
            "RoomPassword" => &mut app.doc.collab.room_password,
            _ => return,
        };
        let resp = ui_kit::EditField::new(ui.next_auto_id())
            .masked(password)
            .show(ui, buf, |edit| {
                edit.hint_text(crate::i18n::tr_ribbon_tip(hint)).desired_width(width)
            });
        let _ = attach_lazy_tip(resp, st.tip.as_deref(), c);
    });
}

fn label(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, l: &LabelCtl) {
    let st = app.ctl_state_with_style(&l.id, rc.cur);
    if !st.visible {
        return;
    }
    let text_owned: Option<String> = st.text.as_deref().map(crate::i18n::tr_dynamic_label);
    let text: &str = text_owned
        .as_deref()
        .or_else(|| l.label.as_deref().map(|lbl| crate::i18n::tr_ribbon_label(&l.id, lbl, false)))
        .unwrap_or("");
    let weak = l.style.as_deref() == Some("weak");
    let mono = l.style.as_deref() == Some("mono");

    if l.style.as_deref() == Some("chip") {
        // 表格样式缩略：五段主题绿，和 Excel 的表样式预览同一路数
        ui.vertical(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::new(120.0, 22.0), Sense::hover());
            let painter = ui.painter();
            let mut x = r.left();
            for col in [
                Color32::from_rgb(21, 96, 58),
                Color32::from_rgb(33, 122, 76),
                Color32::from_rgb(59, 156, 104),
                Color32::from_rgb(160, 212, 183),
                Color32::from_rgb(226, 240, 231),
            ] {
                painter.rect_filled(
                    Rect::from_min_size(egui::pos2(x, r.top()), Vec2::new(24.0, 22.0)),
                    0.0,
                    col,
                );
                x += 24.0;
            }
            ui.label(egui::RichText::new(text).size(l.size).color(crate::theme::palette().text_weak));
        });
        return;
    }

    if l.id == "AreaLabel" {
        let pal = crate::theme::palette();
        ui.add_space(12.0);
        let cw = 76.0_f32.max(measure(ui, text, 12.0) + 18.0);
        let (cr, _) = ui.allocate_exact_size(Vec2::new(cw, 46.0), Sense::hover());
        ui.painter().rect(
            cr,
            6.0,
            pal.card_bg,
            egui::Stroke::new(1.0_f32, pal.card_border),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            egui::pos2(cr.center().x, cr.top() + 13.0),
            Align2::CENTER_CENTER,
            crate::i18n::pick("当前区域", "Range"),
            FontId::proportional(10.0),
            pal.text_weak,
        );
        ui.painter().text(
            egui::pos2(cr.center().x, cr.bottom() - 13.0),
            Align2::CENTER_CENTER,
            text,
            FontId::monospace(12.0),
            pal.info_fg,
        );
        return;
    }

    if let Some(w) = l.width {
        // 页面布局那三行「宽度:/高度:/缩放:」是定宽标签 + 定宽下拉（统一 24px 行高）
        let w = if crate::i18n::is_en() {
            w.max(measure(ui, text, l.size) + 6.0)
        } else {
            w
        };
        ui.add_sized(
            [w, 24.0],
            egui::Label::new(egui::RichText::new(text).size(l.size)),
        );
        return;
    }

    let mut t = egui::RichText::new(text).size(l.size);
    if mono {
        t = t.monospace().color(crate::theme::palette().text);
    }
    if weak {
        t = t.weak();
    }
    ui.label(t);
}

// ---------------------------------------------------------------- 弹出层

fn menu_shortcut(action: &str) -> &'static str {
    match action {
        "Paste" => "Ctrl+V",
        "PasteValues" => "Ctrl+Shift+V",
        "PasteSpecial" => "Ctrl+Alt+V",
        "Copy" => "Ctrl+C",
        "Cut" => "Ctrl+X",
        "FillDown" => "Ctrl+D",
        "FillRight" => "Ctrl+R",
        "FlashFill" => "Ctrl+E",
        "FindOpen" => "Ctrl+F",
        "ReplaceOpen" => "Ctrl+H",
        "GotoOpen" => "Ctrl+G",
        "SelectVisibleCells" => "Alt+;",
        "FormatCellsDialog" => "Ctrl+1",
        "Filter" => "Ctrl+Shift+L",
        "AutoSum" => "Alt+=",
        "InsertTable" | "FormatAsTable" => "Ctrl+T",
        "Hyperlink" => "Ctrl+K",
        _ => "",
    }
}

fn menu_swatch(action: &str) -> Option<Color32> {
    Some(match action {
        "CfBarBlue" => Color32::from_rgb(99, 142, 198),
        "CfBarGreen" => Color32::from_rgb(99, 190, 123),
        "CfBarRed" => Color32::from_rgb(248, 105, 107),
        "CfBarOrange" => Color32::from_rgb(255, 166, 76),
        "CfBarPurple" => Color32::from_rgb(147, 112, 219),
        "CfBarTeal" => Color32::from_rgb(45, 178, 160),
        "TabColorNone" => Color32::WHITE,
        "TabColorRed" => Color32::from_rgb(192, 0, 0),
        "TabColorOrange" => Color32::from_rgb(237, 125, 49),
        "TabColorYellow" => Color32::from_rgb(255, 192, 0),
        "TabColorGreen" => Color32::from_rgb(112, 173, 71),
        "TabColorTeal" => Color32::from_rgb(0, 176, 176),
        "TabColorBlue" => Color32::from_rgb(68, 114, 196),
        "TabColorPurple" => Color32::from_rgb(112, 48, 160),
        "TabColorGray" => Color32::from_rgb(128, 128, 128),
        _ => return None,
    })
}

fn menu_has_gutter(m: &Menu) -> bool {
    m.items.iter().any(|it| match it {
        MenuNode::Button(c) => c.image.is_some() || menu_swatch(c.action()).is_some(),
        MenuNode::Menu(sub) => sub.ctl.image.is_some(),
        _ => false,
    })
}

fn measure_menu_width(app: &SheetApp, ui: &egui::Ui, m: &Menu, min_w: f32) -> f32 {
    let gutter = menu_has_gutter(m);
    let left_pad = if gutter { 30.0 } else { 10.0 };
    let mut max_w = if m.ctl.id == "PasteMenu" {
        min_w.max(240.0)
    } else {
        min_w
    };
    if m.ctl.id == "RecentFnMenu" {
        for name in crate::fnrecent::menu_items() {
            max_w = max_w.max(left_pad + measure(ui, &name, 12.0) + 14.0);
        }
        return max_w.clamp(min_w, 340.0);
    }
    for it in &m.items {
        match it {
            MenuNode::Separator => {}
            MenuNode::Button(c) => {
                let st = app.ctl_state(&c.id);
                if !st.visible {
                    continue;
                }
                let label = ctl_label(c, &st, false);
                let sc = menu_shortcut(c.action());
                let sc_w = if sc.is_empty() {
                    0.0
                } else {
                    measure(ui, sc, 11.0) + 18.0
                };
                max_w = max_w.max(left_pad + measure(ui, label.as_ref(), 12.0) + sc_w + 14.0);
            }
            MenuNode::Toggle(c) => {
                let st = app.ctl_state(&c.id);
                if !st.visible {
                    continue;
                }
                let label = ctl_label(c, &st, false);
                max_w = max_w.max(28.0 + measure(ui, label.as_ref(), 12.0) + 16.0);
            }
            MenuNode::Menu(sub) => {
                let label = sub
                    .ctl
                    .label
                    .as_deref()
                    .map(|l| crate::i18n::tr_ribbon_label(&sub.ctl.id, l, false))
                    .unwrap_or("");
                max_w = max_w.max(left_pad + measure(ui, label, 12.0) + 26.0);
            }
        }
    }
    max_w.clamp(min_w, 340.0)
}

fn measure_items_width(ui: &egui::Ui, items: &[Item]) -> f32 {
    let is_styles = items.first().is_some_and(|i| i.id.starts_with("Style"));
    let mut max_w: f32 = 188.0;
    for it in items {
        let lbl = crate::i18n::tr_ribbon_label(&it.id, &it.label, false);
        let w = if is_styles {
            40.0 + measure(ui, lbl, 12.0) + 18.0
        } else {
            24.0 + measure(ui, lbl, 12.0)
        };
        max_w = max_w.max(w);
    }
    max_w.clamp(188.0, 320.0)
}

fn popup_menu_row(
    ui: &mut egui::Ui,
    label: &str,
    icon: Option<Icon>,
    swatch: Option<Color32>,
    shortcut: &str,
    has_sub: bool,
    active_sub: bool,
    toggled: Option<bool>,
    enabled: bool,
    row_w: f32,
    icon_gutter: bool,
) -> egui::Response {
    let pal = crate::theme::palette();
    let dis = ui_kit::disabled_color(pal);
    let is_checked = !has_sub && active_sub;
    let ink = if !enabled {
        dis
    } else if is_checked {
        pal.brand_ink()
    } else {
        pal.text
    };
    let secondary = if enabled { pal.text_weak } else { dis };
    let sc_g = (!shortcut.is_empty()).then(|| ui.painter().layout_no_wrap(
        shortcut.to_owned(), FontId::proportional(11.0), secondary,
    ));
    let sc_w = sc_g.as_ref().map(|g| g.size().x + 16.0).unwrap_or(0.0);
    let left_pad = if icon_gutter { 30.0 } else { 10.0 };
    let right_pad = if has_sub { 24.0 } else { 12.0 };
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), FontId::proportional(12.0), ink);
    job.wrap = egui::text::TextWrapping::truncate_at_width((row_w - left_pad - right_pad - sc_w).max(1.0));
    let label_g = ui.fonts(|f| f.layout_job(job));
    let clipped = label_g.elided;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 27.0), sense);
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("pmr_hov"), enabled && resp.hovered());
    let sub_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("pmr_sub"), enabled && active_sub);
    let bg = if enabled && resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        let base = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t);
        let active_bg = if is_checked {
            ui_kit::lerp_color(pal.accent_tint, pal.header_sel, hov_t)
        } else {
            pal.accent_tint
        };
        ui_kit::lerp_color(base, active_bg, sub_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    if enabled && is_checked && sub_t > 0.01 {
        let stroke_col = ui_kit::lerp_color(Color32::TRANSPARENT, pal.accent_border(), sub_t);
        ui.painter().rect_stroke(
            rect,
            4.0,
            egui::Stroke::new(1.0_f32, stroke_col),
            egui::StrokeKind::Inside,
        );
        let bar = Rect::from_min_max(
            egui::pos2(rect.left() + 2.0, rect.top() + 5.0),
            egui::pos2(rect.left() + 4.5, rect.bottom() - 5.0),
        );
        ui.painter().rect_filled(
            bar,
            1.25,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.accent, sub_t),
        );
    }
    if icon_gutter {
        if let Some(rgb) = swatch {
            let sw = Rect::from_center_size(
                egui::pos2(rect.left() + 15.0, rect.center().y),
                Vec2::new(13.0, 13.0),
            );
            let is_none = label == "无颜色" || label == "No Color" || rgb == Color32::TRANSPARENT;
            ui.painter().rect_filled(sw, 2.5, if is_none { pal.card_bg } else { rgb });
            ui.painter().rect_stroke(
                sw,
                2.5,
                egui::Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            if is_none {
                ui.painter().line_segment(
                    [sw.left_bottom(), sw.right_top()],
                    egui::Stroke::new(1.2_f32, pal.err_fg),
                );
            }
        } else if let Some(ic) = icon {
            let ir = Rect::from_center_size(
                egui::pos2(rect.left() + 15.0, rect.center().y),
                Vec2::splat(16.0),
            );
            crate::ui_icons::draw_excel(ui.painter(), ir, ic, if enabled { ink } else { dis }, enabled);
        }
    }
    let lpos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + left_pad, rect.center().y), label_g.size())
        .min;
    ui.painter().galley(lpos, label_g, ink);
    if has_sub {
        ui_kit::caret_right(
            ui,
            egui::pos2(rect.right() - 10.0, rect.center().y),
            secondary,
        );
    } else if let Some(sg) = sc_g {
        let spos = Align2::RIGHT_CENTER
            .anchor_size(egui::pos2(rect.right() - 10.0, rect.center().y), sg.size())
            .min;
        ui.painter().galley(spos, sg, secondary);
    }
    ui_kit::a11y_name(&resp, label, enabled, toggled);
    ui_kit::focus_ring(ui, &resp, rect, 4.0);
    if resp.gained_focus() { resp.scroll_to_me(None); }
    if clipped { resp.on_hover_text(label) } else { resp }
}

fn paste_visual_grid(
    app: &SheetApp,
    ui: &mut egui::Ui,
    row_w: f32,
    fire: &mut Option<String>,
    close: &mut bool,
) {
    let paste_on = app.ctl_state("Paste").enabled;
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(crate::i18n::pick("粘贴选项", "Paste Options"))
                .size(11.0)
                .color(crate::theme::palette().text_weak),
        );
    });
    ui.add_space(3.0);
    let rows: [[(Icon, &str, &str); 6]; 2] = if crate::i18n::is_en() {
        [
            [
                (Icon::Paste, "Paste", "Paste (Ctrl+V)"),
                (Icon::PasteValues123, "PasteValues", "Paste Values (Ctrl+Shift+V)"),
                (Icon::PasteValuesVisible, "PasteValuesVisible", "Paste Values to Visible Cells"),
                (Icon::Fx, "PasteFormulas", "Formulas Only"),
                (Icon::Transpose, "PasteTranspose", "Transpose (Swap Rows/Columns)"),
                (Icon::Brush, "PasteFormats", "Formatting Only"),
            ],
            [
                (Icon::Percent, "PasteValuesNumFmt", "Values & Number Formatting"),
                (Icon::CellStyle, "PasteValuesSourceFmt", "Values & Source Formatting"),
                (Icon::NoBorder, "PasteNoBorders", "No Borders"),
                (Icon::ColWidth, "PasteColWidths", "Keep Source Column Widths"),
                (Icon::PasteLink, "PasteLink", "Paste Link"),
                (Icon::PastePic, "PasteAsPicture", "Paste as Picture"),
            ],
        ]
    } else {
        [
            [
                (Icon::Paste, "Paste", "粘贴 (Ctrl+V)"),
                (Icon::PasteValues123, "PasteValues", "粘贴为数值 (Ctrl+Shift+V)"),
                (Icon::PasteValuesVisible, "PasteValuesVisible", "粘贴值到可见单元格"),
                (Icon::Fx, "PasteFormulas", "仅粘贴公式"),
                (Icon::Transpose, "PasteTranspose", "转置粘贴 (行列互换)"),
                (Icon::Brush, "PasteFormats", "仅粘贴格式"),
            ],
            [
                (Icon::Percent, "PasteValuesNumFmt", "值和数字格式"),
                (Icon::CellStyle, "PasteValuesSourceFmt", "值和源格式"),
                (Icon::NoBorder, "PasteNoBorders", "无边框粘贴"),
                (Icon::ColWidth, "PasteColWidths", "保留源列宽"),
                (Icon::PasteLink, "PasteLink", "粘贴链接"),
                (Icon::PastePic, "PasteAsPicture", "粘贴为图片"),
            ],
        ]
    };
    for row in rows {
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            for (ic, act, tip) in row {
                let (tr, resp) = ui.allocate_exact_size(
                    Vec2::new(((row_w - 28.0) / 6.0).clamp(1.0, 36.0), 32.0),
                    if paste_on { Sense::click() } else { Sense::hover() },
                );
                let pal = crate::theme::palette();
                let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("pv_hov"), paste_on && resp.hovered());
                let fill = if paste_on && resp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(pal.card_bg, pal.hover, hov_t)
                };
                let stroke_col = ui_kit::lerp_color(pal.card_border, pal.accent, hov_t);
                ui.painter().rect(
                    tr,
                    5.0,
                    fill,
                    egui::Stroke::new(1.0_f32, stroke_col),
                    egui::StrokeKind::Inside,
                );
                crate::ui_icons::draw_excel(
                    ui.painter(),
                    Rect::from_center_size(tr.center(), Vec2::splat(19.0)),
                    ic,
                    if paste_on { pal.text } else { ui_kit::disabled_color(pal) },
                    paste_on,
                );
                let a11y_txt = if crate::i18n::is_en() {
                    format!("Quick: {tip}")
                } else {
                    format!("快捷：{tip}")
                };
                ui_kit::a11y_name(&resp, &a11y_txt, paste_on, None);
                if resp.on_hover_text(tip).clicked() && paste_on {
                    *fire = Some(act.to_string());
                    *close = true;
                }
            }
        });
        ui.add_space(3.0);
    }
    ui.add_space(2.0);
    let (sr, _) = ui.allocate_exact_size(Vec2::new(row_w, 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(sr.left() + 6.0, sr.center().y),
            egui::pos2(sr.right() - 6.0, sr.center().y),
        ],
        egui::Stroke::new(1.0_f32, crate::theme::palette().card_border),
    );
    ui.add_space(2.0);
}

fn border_preset_icon(ui: &egui::Ui, row: Rect, action: &str) {
    let origin = egui::pos2(row.left() + 7.0, row.center().y - 8.0);
    let fg = ui.visuals().text_color();
    for y in 0..2 {
        for x in 0..2 {
            let cell = Rect::from_min_size(origin + Vec2::new(x as f32 * 8.0, y as f32 * 8.0), Vec2::splat(8.0));
            let edges = super::actions::preset_edges(action, [x == 0, x == 1, y == 0, y == 1], 1);
            for ((a,b), style) in [
                (cell.left_top(),cell.left_bottom()), (cell.right_top(),cell.right_bottom()),
                (cell.left_top(),cell.right_top()), (cell.left_bottom(),cell.right_bottom()),
            ].into_iter().zip(edges) {
                let id = style.unwrap_or(0);
                let color = if id == 0 { crate::theme::palette().text_muted } else { fg };
                crate::border_lines::paint(ui.painter(), a, b, if id == 0 { 6 } else { id }, color, 0.8);
            }
        }
    }
}

fn activate_border_pen(app: &mut SheetApp) {
    use crate::BorderBrush::{Grid, Outline};
    if !matches!(app.clipboard.border_brush, Some(Grid | Outline)) {
        app.set_border_brush(Outline);
    }
}

fn draw_menu_nodes(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    menu_id: &str,
    items: &[MenuNode],
    min_w: f32,
    icon_gutter: bool,
    active_sub_id: Option<&str>,
    fire: &mut Option<String>,
    close: &mut bool,
    want_sub: &mut Option<(String, Menu, egui::Pos2)>,
    hover_non_sub: &mut bool,
) {
    if menu_id == "BorderColorMenu" {
        let mut auto = false;
        let mut picked = None;
        crate::wps_chrome::paint_wps_color_palette(ui, Some(app.clipboard.last_border_color), &app.clipboard.recent_colors,
            Some(crate::i18n::pick("自动", "Automatic")), &mut auto, &mut picked);
        if let Some(color) = picked.or_else(|| auto.then_some([0; 3])) {
            app.clipboard.last_border_color = color;
            if !auto { app.push_recent_color(color); }
            activate_border_pen(app);
            *close = true;
        }
        return;
    }
    if menu_id == "BorderLineMenu" {
        let pal = crate::theme::palette();
        let color = Color32::from_rgb(app.clipboard.last_border_color[0], app.clipboard.last_border_color[1], app.clipboard.last_border_color[2]);
        for &(id, label) in crate::border_lines::STYLES {
            let selected = id == app.clipboard.border_brush_style;
            let row = popup_menu_row(ui, crate::i18n::tr(label), None, None, "", false, selected, Some(selected), true, min_w, false);
            let end = egui::pos2(row.rect.right() - 13.0, row.rect.center().y);
            let start = end - Vec2::new(62.0, 0.0);
            let preview = Rect::from_two_pos(start, end).expand2(Vec2::new(4.0, 6.0));
            let background = if egui::Rgba::from(color).intensity() > 0.25 {
                Color32::from_gray(45)
            } else {
                Color32::from_gray(246)
            };
            ui.painter().rect(preview, 2.0, background, egui::Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);
            crate::border_lines::paint(ui.painter(), start, end, id, color, 1.0);
            if row.clicked() {
                app.clipboard.border_brush_style = id;
                activate_border_pen(app);
                *close = true;
            }
        }
        return;
    }
    if menu_id == "BordersMenu" { ui.strong(crate::i18n::pick("边框", "Borders")); }
    if menu_id == "RecentFnMenu" {
        for name in crate::fnrecent::menu_items() {
            let r = popup_menu_row(ui, &name, None, None, "", false, false, None, true, min_w, icon_gutter);
            if r.hovered() {
                *hover_non_sub = true;
            }
            if r.clicked() {
                *fire = Some(format!("InsertFn:{name}"));
                *close = true;
            }
        }
        return;
    }
    for it in items {
        match it {
            MenuNode::Separator => {
                ui.add_space(2.0);
                let (sr, _) = ui.allocate_exact_size(Vec2::new(min_w, 1.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        egui::pos2(sr.left() + 6.0, sr.center().y),
                        egui::pos2(sr.right() - 6.0, sr.center().y),
                    ],
                    egui::Stroke::new(1.0_f32, crate::theme::palette().card_border),
                );
                ui.add_space(2.0);
            }
            MenuNode::Button(c) => {
                if menu_id == "BordersMenu" && c.id == "BorderDraw" {
                    ui.strong(crate::i18n::pick("绘制边框", "Draw Borders"));
                }
                let st = app.ctl_state(&c.id);
                if !st.visible {
                    continue;
                }
                let label = ctl_label(c, &st, false);
                let icon = c.image.as_deref().and_then(icon_of);
                let sw = menu_swatch(c.action());
                let sc = menu_shortcut(c.action());
                let checked = st.checked
                    || matches!(
                        (c.action(), app.clipboard.border_brush),
                        ("BorderDraw", Some(crate::BorderBrush::Outline))
                            | ("BorderDrawGrid", Some(crate::BorderBrush::Grid))
                            | ("BorderErase", Some(crate::BorderBrush::Erase))
                    );
                let toggled = (checked
                    || matches!(
                        c.id.as_str(),
                        "SortFilterToggle"
                            | "MergeCenterItem"
                            | "SpotlightModeCrosshair"
                            | "SpotlightModeRows"
                            | "SpotlightModeCols"
                    ))
                    .then_some(checked);
                let enabled = on_enabled(c, &st);
                let r = popup_menu_row(
                    ui,
                    label.as_ref(),
                    icon,
                    sw,
                    sc,
                    false,
                    checked,
                    toggled,
                    enabled,
                    min_w,
                    icon_gutter,
                );
                let r = attach_lazy_tip(r, st.tip.as_deref(), c);
                if ui_kit::is_accesskit_active(ui.ctx()) {
                    let tip = st
                        .tip
                        .as_deref()
                        .map(crate::i18n::tr_dynamic_label)
                        .unwrap_or_else(|| tip_of(c));
                    if !tip.is_empty() && tip != label.as_ref() {
                        let _ = ui.ctx().accesskit_node_builder(r.id, |node| {
                            node.set_description(tip);
                        });
                    }
                }
                if menu_id == "BordersMenu" && c.image.is_none() {
                    border_preset_icon(ui, r.rect, c.action());
                }
                if r.hovered() {
                    *hover_non_sub = true;
                    if enabled
                        && (c.action().starts_with("Style") || c.action().starts_with("TableTheme"))
                    {
                        crate::wps_menus::emit_style_gallery_hover(ui.ctx(), c.action());
                    }
                }
                if r.clicked() && enabled {
                    if c.action().starts_with("Style") || c.action().starts_with("TableTheme") {
                        crate::wps_menus::clear_live_style_preview(ui.ctx());
                    }
                    *fire = Some(c.action().to_string());
                    *close = true;
                }
            }
            MenuNode::Toggle(c) => {
                let st = app.ctl_state(&c.id);
                if !st.visible {
                    continue;
                }
                let label = ctl_label(c, &st, false);
                let enabled = on_enabled(c, &st);
                let r = ui_kit::check_row(ui, label.as_ref(), st.checked, enabled, min_w);
                let r = attach_lazy_tip(r, st.tip.as_deref(), c);
                if r.hovered() {
                    *hover_non_sub = true;
                    if enabled
                        && (c.action().starts_with("Style") || c.action().starts_with("TableTheme"))
                    {
                        crate::wps_menus::emit_style_gallery_hover(ui.ctx(), c.action());
                    }
                }
                if r.clicked() && enabled {
                    if c.action().starts_with("Style") || c.action().starts_with("TableTheme") {
                        crate::wps_menus::clear_live_style_preview(ui.ctx());
                    }
                    *fire = Some(c.action().to_string());
                    *close = true;
                }
            }
            MenuNode::Menu(sub) => {
                let st = app.ctl_state(&sub.ctl.id);
                if !st.visible {
                    continue;
                }
                let label = ctl_label(&sub.ctl, &st, false);
                let icon = sub.ctl.image.as_deref().and_then(icon_of);
                let is_open = active_sub_id == Some(sub.ctl.id.as_str());
                let enabled = on_enabled(&sub.ctl, &st);
                let r = popup_menu_row(ui, label.as_ref(), icon, None, "", true, is_open, None, enabled, min_w, icon_gutter);
                if enabled && (r.hovered() || r.clicked()) {
                    *want_sub = Some((
                        menu_id.to_string(),
                        sub.clone(),
                        egui::pos2(r.rect.right() + 6.0, r.rect.top() - 4.0),
                    ));
                }
            }
        }
    }
}

fn popup(app: &mut SheetApp, ui: &mut egui::Ui) {
    let Some(p) = app.chrome.ribbon_popup.clone() else {
        app.chrome.ribbon_sub = None;
        return;
    };
    let ctx = ui.ctx().clone();
    let screen = ctx.screen_rect();
    let mut bounds = screen.shrink(5.0);
    bounds.min.y = (screen.top() + 28.0).min(bounds.bottom());
    let frame = ui_kit::popup_frame(ui.style());
    let margin = frame.total_margin().sum();
    let max_width = (bounds.width() - margin.x).max(1.0);
    let max_height = (bounds.height() - margin.y).clamp(1.0, 390.0);
    let (width, scroll_key) = match &p.kind {
        PopupKind::Menu(m) => {
            // 打开调色板后可能通过快捷键切换选区，不能继续给新选区展示失效的命令。
            if m.ctl.id.starts_with("Draw") && !app.ctl_state(&m.ctl.id).enabled {
                app.chrome.ribbon_popup = None;
                app.chrome.ribbon_sub = None;
                return;
            }
            let w = match m.ctl.id.as_str() {
                "InsertShapesMenu" | "DrawInsertShapesMenu" | "DrawChangeShapeMenu" => 348.0,
                "DrawShapeStylesMenu" => 224.0,
                "DrawShapeFillMenu" | "DrawShapeOutlineMenu" | "DrawTextColorMenu" => 214.0,
                "FormatAsTable" => measure_menu_width(app, ui, m, 224.0).max(224.0),
                _ => {
                    let min_w = if m.ctl.id == "PasteMenu" {
                        240.0
                    } else if menu_has_gutter(m) {
                        192.0
                    } else {
                        176.0
                    };
                    measure_menu_width(app, ui, m, min_w)
                }
            };
            (w, m.ctl.id.as_str())
        }
        PopupKind::Items(items) => (measure_items_width(ui, items), items.first().map_or("", |i| i.id.as_str())),
    };
    let frame_width = width.min(max_width);

    let mut close = false;
    let mut fire: Option<String> = None;
    let mut want_sub: Option<(String, Menu, egui::Pos2)> = None;
    let mut hover_non_sub = false;
    let active_sub_id = app.chrome.ribbon_sub.as_ref().map(|(_, s, _)| s.ctl.id.clone());

    let is_dedicated_style_gallery = match &p.kind {
        PopupKind::Items(items) => items.first().is_some_and(|i| i.id.starts_with("Style")),
        PopupKind::Menu(m) => m.ctl.id == "FormatAsTable",
    };

    let pop_id = egui::Id::new("ribbon_popup");
    let enter = ui_kit::anim_enter(&ctx, pop_id);
    let draw_pos = egui::pos2(p.pos.x, p.pos.y + (1.0 - enter) * 3.0);
    let area = egui::Area::new(pop_id)
        .fixed_pos(draw_pos)
        .constrain_to(bounds)
        .order(egui::Order::Foreground)
        .show(&ctx, |ui| {
            frame.show(ui, |ui| {
                ui.set_width(frame_width);
                ui.set_max_height(max_height);
                ui.spacing_mut().item_spacing.y = 2.0;
                if is_dedicated_style_gallery {
                    match &p.kind {
                        PopupKind::Items(items) => {
                            let pairs: Vec<(&str, &str)> = items
                                .iter()
                                .map(|it| {
                                    (
                                        it.id.as_str(),
                                        crate::i18n::tr_ribbon_label(&it.id, &it.label, false),
                                    )
                                })
                                .collect();
                            if let Some(picked) = crate::wps_menus::draw_cell_styles_gallery_popup(
                                ui,
                                &pairs,
                                frame_width,
                            ) {
                                fire = Some(picked);
                                close = true;
                            }
                        }
                        PopupKind::Menu(m) => {
                            let gutter = menu_has_gutter(m);
                            let first_theme = m.items.iter().position(|n| {
                                matches!(n, MenuNode::Button(c) if c.action().starts_with("TableTheme"))
                            });
                            let last_theme = m.items.iter().rposition(|n| {
                                matches!(n, MenuNode::Button(c) if c.action().starts_with("TableTheme"))
                            });
                            if let (Some(lo), Some(hi)) = (first_theme, last_theme) {
                                draw_menu_nodes(
                                    app,
                                    ui,
                                    &m.ctl.id,
                                    &m.items[..lo],
                                    frame_width,
                                    gutter,
                                    active_sub_id.as_deref(),
                                    &mut fire,
                                    &mut close,
                                    &mut want_sub,
                                    &mut hover_non_sub,
                                );
                                let mut theme_owned: Vec<(String, String)> = Vec::new();
                                for node in &m.items[lo..=hi] {
                                    if let MenuNode::Button(c) = node {
                                        let st = app.ctl_state(&c.id);
                                        if st.visible && on_enabled(c, &st) {
                                            let lbl = ctl_label(c, &st, false).into_owned();
                                            theme_owned.push((c.action().to_owned(), lbl));
                                        }
                                    }
                                }
                                let theme_pairs: Vec<(&str, &str)> = theme_owned
                                    .iter()
                                    .map(|(id, lbl)| (id.as_str(), lbl.as_str()))
                                    .collect();
                                if let Some(picked) =
                                    crate::wps_menus::draw_table_styles_gallery_popup(
                                        ui,
                                        &theme_pairs,
                                        frame_width,
                                    )
                                {
                                    fire = Some(picked);
                                    close = true;
                                }
                                draw_menu_nodes(
                                    app,
                                    ui,
                                    &m.ctl.id,
                                    &m.items[hi + 1..],
                                    frame_width,
                                    gutter,
                                    active_sub_id.as_deref(),
                                    &mut fire,
                                    &mut close,
                                    &mut want_sub,
                                    &mut hover_non_sub,
                                );
                            } else {
                                draw_menu_nodes(
                                    app,
                                    ui,
                                    &m.ctl.id,
                                    &m.items,
                                    frame_width,
                                    gutter,
                                    active_sub_id.as_deref(),
                                    &mut fire,
                                    &mut close,
                                    &mut want_sub,
                                    &mut hover_non_sub,
                                );
                            }
                        }
                    }
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt(scroll_key)
                    .max_height(max_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                    let inner_w = ui.available_width().min(frame_width);
                    match &p.kind {
                        PopupKind::Menu(m) => {
                            let gutter = menu_has_gutter(m);
                            match m.ctl.id.as_str() {
                                "InsertShapesMenu" | "DrawInsertShapesMenu" => {
                                    if let Some(outcome) = crate::shape_ui::draw_shapes_gallery(
                                        ui,
                                        &app.interaction.tb_recent_shapes,
                                        None,
                                        false,
                                        app.interaction.tb_lock_draw_mode,
                                    ) {
                                        match outcome {
                                            crate::shape_ui::ShapeGalleryOutcome::PickShape(k) => {
                                                fire = Some(format!("DrawShape:{}", k.tag()));
                                                close = true;
                                            }
                                            crate::shape_ui::ShapeGalleryOutcome::ToggleLockDrawMode => {
                                                app.interaction.tb_lock_draw_mode =
                                                    !app.interaction.tb_lock_draw_mode;
                                            }
                                            crate::shape_ui::ShapeGalleryOutcome::QuickInsertTextBox => {
                                                fire = Some("InsertTextBox".to_string());
                                                close = true;
                                            }
                                        }
                                    }
                                }
                                "DrawChangeShapeMenu" => {
                                    let cur_kind = app.shape_at_sel().map(|tb| tb.kind);
                                    if let Some(crate::shape_ui::ShapeGalleryOutcome::PickShape(k)) =
                                        crate::shape_ui::draw_shapes_gallery(
                                            ui,
                                            &app.interaction.tb_recent_shapes,
                                            cur_kind,
                                            true,
                                            false,
                                        )
                                    {
                                        fire = Some(format!("ChangeShape:{}", k.tag()));
                                        close = true;
                                    }
                                }
                                "DrawShapeStylesMenu" => {
                                    let cur_tb = app.shape_at_sel();
                                    ui.add_space(2.0);
                                    if let Some(pidx) =
                                        crate::shape_ui::draw_shape_style_presets_grid(ui, cur_tb)
                                    {
                                        fire = Some(format!("ShapePreset:{pidx}"));
                                        close = true;
                                    }
                                }
                                "DrawShapeFillMenu" => {
                                    let cur_fill = app.tb_selected_supporting(|c| c.supports_fill)
                                        .and_then(|tb| tb.fill);
                                    if let Some(choice) = crate::shape_ui::draw_color_palette(
                                        ui,
                                        cur_fill,
                                        true,
                                        crate::i18n::pick("无填充", "No Fill"),
                                    ) {
                                        fire = Some(match choice {
                                            None => "ShapeFill:None".to_string(),
                                            Some(c) => format!("ShapeFill:{:02X}{:02X}{:02X}", c[0], c[1], c[2]),
                                        });
                                        close = true;
                                    }
                                }
                                "DrawShapeOutlineMenu" => {
                                    let cur_line = app.shape_at_sel().and_then(|tb| tb.line);
                                    if let Some(choice) = crate::shape_ui::draw_color_palette(
                                        ui,
                                        cur_line,
                                        app.tb_selected_supporting(|c| c.supports_no_outline).is_some(),
                                        crate::i18n::pick("无轮廓", "No Outline"),
                                    ) {
                                        fire = Some(match choice {
                                            None => "ShapeOutline:None".to_string(),
                                            Some(c) => format!("ShapeOutline:{:02X}{:02X}{:02X}", c[0], c[1], c[2]),
                                        });
                                        close = true;
                                    }
                                    ui.add_space(4.0);
                                    ui.separator();
                                    draw_menu_nodes(
                                        app,
                                        ui,
                                        &m.ctl.id,
                                        &m.items,
                                        inner_w,
                                        gutter,
                                        active_sub_id.as_deref(),
                                        &mut fire,
                                        &mut close,
                                        &mut want_sub,
                                        &mut hover_non_sub,
                                    );
                                }
                                "DrawTextColorMenu" => {
                                    let cur_col = app.tb_selected_supporting(|c| c.supports_text)
                                        .map(|tb| tb.color);
                                    if let Some(Some(c)) =
                                        crate::shape_ui::draw_color_palette(ui, cur_col, false, "")
                                    {
                                        fire = Some(format!(
                                            "ShapeTextColor:{:02X}{:02X}{:02X}",
                                            c[0], c[1], c[2]
                                        ));
                                        close = true;
                                    }
                                }
                                _ => {
                                    if m.ctl.id == "PasteMenu" {
                                        paste_visual_grid(app, ui, inner_w, &mut fire, &mut close);
                                    }
                                    draw_menu_nodes(
                                        app,
                                        ui,
                                        &m.ctl.id,
                                        &m.items,
                                        inner_w,
                                        gutter,
                                        active_sub_id.as_deref(),
                                        &mut fire,
                                        &mut close,
                                        &mut want_sub,
                                        &mut hover_non_sub,
                                    );
                                }
                            }
                        }
                        PopupKind::Items(items) => {
                            for it in items {
                                let item_lbl = crate::i18n::tr_ribbon_label(&it.id, &it.label, false);
                                if ui_kit::popup_item(ui, item_lbl, true, inner_w).clicked() {
                                    fire = Some(it.id.clone());
                                    close = true;
                                }
                            }
                        }
                    }
                });
            });
        });
    let rect = area.response.rect;

    if let Some((pid, sub, spos)) = want_sub {
        app.chrome.ribbon_sub = Some((pid, sub, spos));
    }

    let mut sub_rect: Option<Rect> = None;
    if let Some((pid, sub, mut spos)) = app.chrome.ribbon_sub.clone() {
        let sub_gutter = menu_has_gutter(&sub);
        let width = if sub.ctl.id == "BorderColorMenu" { 218.0 } else {
            measure_menu_width(app, ui, &sub, if sub_gutter { 186.0 } else { 170.0 })
        }.min(max_width);
        let sub_outer_w = width + margin.x;
        if p.opened_at == 0.0 {
            spos = egui::pos2(rect.right() + 2.0, rect.top() + 58.0);
        }
        if spos.x < rect.right() && spos.x + sub_outer_w > rect.left() {
            spos.x = if rect.right() + sub_outer_w <= screen.right() - 6.0 {
                rect.right() + 2.0
            } else {
                (rect.left() - sub_outer_w - 2.0).max(4.0)
            };
        } else if spos.x + sub_outer_w > screen.right() - 6.0 {
            spos.x = (rect.left() - sub_outer_w - 2.0).max(4.0);
        }
        let mut dummy_sub: Option<(String, Menu, egui::Pos2)> = None;
        let mut dummy_hover = false;
        let sub_pop_id = egui::Id::new("ribbon_sub_popup");
        let sub_enter = ui_kit::anim_enter(&ctx, sub_pop_id.with(&sub.ctl.id));
        let sub_area = egui::Area::new(sub_pop_id)
            .fixed_pos(egui::pos2(spos.x, spos.y + (1.0 - sub_enter) * 3.0))
            .constrain_to(bounds)
            .order(egui::Order::Foreground)
            .show(&ctx, |ui| {
                frame.show(ui, |ui| {
                    ui.set_width(width);
                    ui.set_max_height(max_height);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    egui::ScrollArea::vertical()
                        .id_salt(&sub.ctl.id)
                        .max_height(max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                        let sub_inner_w = ui.available_width().min(width);
                        draw_menu_nodes(
                            app,
                            ui,
                            &sub.ctl.id,
                            &sub.items,
                            sub_inner_w,
                            sub_gutter,
                            None,
                            &mut fire,
                            &mut close,
                            &mut dummy_sub,
                            &mut dummy_hover,
                        );
                    });
                });
            });
        sub_rect = Some(sub_area.response.rect);
        let ptr_pos = ctx.input(|i| i.pointer.hover_pos());
        if hover_non_sub
            && !ptr_pos.is_some_and(|pt| sub_area.response.rect.contains(pt))
            && matches!(&p.kind, PopupKind::Menu(m) if m.ctl.id == pid)
        {
            app.chrome.ribbon_sub = None;
        }
    }

    if let Some(a) = fire {
        app.ribbon_action(&a, &ctx);
    }
    let now = ctx.input(|i| i.time);
    let fresh = now - p.opened_at < 0.08;
    let in_popup = ctx
        .input(|i| i.pointer.interact_pos())
        .map(|pt| rect.contains(pt) || sub_rect.is_some_and(|sr| sr.contains(pt)))
        .unwrap_or(false);
    if close
        || ctx.input(|i| i.key_pressed(egui::Key::Escape))
        || (!fresh && ctx.input(|i| i.pointer.any_click()) && !in_popup)
    {
        crate::wps_menus::clear_live_style_preview(&ctx);
        app.chrome.ribbon_popup = None;
        app.chrome.ribbon_sub = None;
    }
}

// ---------------------------------------------------------------- 字体/字号框

fn font_combo(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, width: f32) {
    font_combo_with_host(app, ui, rc, width);
}

fn font_combo_with_host(
    host: &mut impl CompactRibbonHost,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    width: f32,
) {
    let cur = rc.cur;
    ui.spacing_mut().interact_size.y = 21.0;
    let fid = egui::Id::new("font_edit");
    // UI-24.2：框里要显示真实的字体名（默认字体时以前是空串，读屏读不到）
    let default_font_disp = crate::i18n::pick("思源黑体", "Source Han Sans");
    let shown_font: &str = if rc.font_mixed {
        ""
    } else if cur.font.is_empty() {
        default_font_disp
    } else {
        cur.font.as_str()
    };
    let focused = ui.memory(|m| m.has_focus(fid));
    let arrow_pos;
    let mut arrow_clicked = false;
    let font_menu_open;
    let enter_pick: Option<String>;
    let mut esc_cancelled = false;
    {
        let (font_buf, font_menu, size_menu) = host.compact_font_combo_state_mut();
        if !focused && !ui_kit::text_edit_context_menu_open(ui.ctx(), fid)
            && font_buf.as_str() != shown_font
        {
            font_buf.clear();
            font_buf.push_str(shown_font);
        }
        let pal = crate::theme::palette();
        let (crect, _) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
        let hovered = ui.rect_contains_pointer(crect);
        let active = focused || *font_menu;
        let hov_t = ui_kit::anim_hover(ui.ctx(), fid.with("combo_hov"), hovered && !active);
        let stroke_col = if active {
            pal.accent
        } else {
            ui_kit::lerp_color(pal.chrome_separator(), pal.card_border, hov_t)
        };
        let fill_col = if active {
            pal.grid_bg
        } else {
            ui_kit::lerp_color(pal.grid_bg, pal.hover, hov_t)
        };
        ui.painter().rect(
            crect,
            4.0,
            fill_col,
            egui::Stroke::new(1.0_f32, stroke_col),
            egui::StrokeKind::Inside,
        );
        let arrow_rect = Rect::from_min_max(
            egui::pos2(crect.right() - 18.0, crect.top() + 1.0),
            egui::pos2(crect.right() - 1.0, crect.bottom() - 1.0),
        );
        let text_rect = Rect::from_min_max(
            egui::pos2(crect.left() + 7.0, crect.top() + 1.0),
            egui::pos2(crect.right() - 19.0, crect.bottom() - 1.0),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let mut fr = ui_kit::EditField::new(fid)
            .sized(Vec2::new(text_rect.width(), 20.0))
            .show(&mut child, font_buf, |edit| edit.frame(false));
        if fr.hovered() || fr.contains_pointer() {
            fr = fr.on_hover_text(crate::i18n::pick(
                "字体名，回车应用",
                "Font name, press Enter to apply",
            ));
        }
        if !focused && !rc.font_mixed && font_buf.is_empty() {
            ui.painter().text(
                egui::pos2(text_rect.left(), text_rect.center().y),
                egui::Align2::LEFT_CENTER,
                default_font_disp,
                egui::FontId::proportional(12.0),
                crate::theme::palette().text,
            );
        }
        // UI-24.2：输入框在 UIA 里要有名字，否则读屏只念「编辑 思源黑体」
        if rc.a11y {
            let _ = ui.ctx().accesskit_node_builder(fid, |node| {
                node.set_label(crate::i18n::pick("字体", "Font").to_string());
            });
        }
        let ar = ui.interact(arrow_rect, egui::Id::new("font_arrow"), Sense::click());
        if rc.a11y {
            ui_kit::a11y_name(&ar, crate::i18n::pick("字体 下拉", "Font dropdown"), true, None);
        }
        arrow_pos = egui::pos2(crect.left(), crect.bottom());
        let c = arrow_rect.center();
        ui_kit::caret(ui, c, crate::theme::palette().text_weak);
        if ar.clicked() {
            arrow_clicked = true;
            *font_menu = !*font_menu;
            *size_menu = false;
        }
        enter_pick = if ui_kit::text_edit_enter_submitted(ui, &fr) {
            ui.ctx().input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            });
            ui.memory_mut(|m| m.surrender_focus(fid));
            Some(font_buf.trim().to_string())
        } else {
            None
        };
        if (focused || fr.lost_focus())
            && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ui.memory_mut(|m| m.surrender_focus(fid));
            *font_menu = false;
            esc_cancelled = true;
        }
        font_menu_open = *font_menu;
    }
    if let Some(pick) = enter_pick {
        host.compact_set_font(pick);
    } else if esc_cancelled {
        host.compact_restore_editor_focus();
    }
    if font_menu_open {
        let ctx = ui.ctx().clone();
        let mut pick: Option<String> = None;
        let mut close = false;
        let font_list_id = egui::Id::new("font_list");
        let font_enter = ui_kit::anim_enter(&ctx, font_list_id);
        let area = egui::Area::new(font_list_id)
            .fixed_pos(egui::pos2(arrow_pos.x, arrow_pos.y + 3.0 + (1.0 - font_enter) * 3.0))
            .order(egui::Order::Foreground)
            .show(&ctx, |ui| {
                ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.set_min_width(176.0);
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .max_height(320.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for name in sheetcore::style::FONT_CHOICES {
                                let label = if name.is_empty() {
                                    crate::i18n::pick("默认（思源黑体）", "Default (Source Han Sans)")
                                } else {
                                    *name
                                };
                                let preview = egui::RichText::new(label);
                                let preview = match sheetcore::style::font_class(name) {
                                    sheetcore::style::FontClass::Serif => preview
                                        .family(egui::FontFamily::Name("cjk-serif".into())),
                                    sheetcore::style::FontClass::Mono => {
                                        preview.family(egui::FontFamily::Name("mono".into()))
                                    }
                                    _ => preview,
                                };
                                if ui_kit::selectable_item(ui, !rc.font_mixed && cur.font == *name, preview).clicked() {
                                    pick = Some(name.to_string());
                                    close = true;
                                }
                            }
                        });
                });
            });
        let picked_any = pick.is_some();
        if let Some(p) = pick {
            host.compact_set_font(p);
        }
        let outside = !arrow_clicked
            && ctx.input(|i| i.pointer.any_click())
            && !ctx
                .input(|i| i.pointer.interact_pos())
                .map(|p| area.response.rect.contains(p))
                .unwrap_or(false);
        let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if close || outside || esc {
            let (_, font_menu, _) = host.compact_font_combo_state_mut();
            *font_menu = false;
            if esc && !picked_any {
                host.compact_restore_editor_focus();
            }
        }
    }
}

fn size_combo(app: &mut SheetApp, ui: &mut egui::Ui, rc: RibbonFrameCtx<'_>, width: f32) {
    size_combo_with_host(app, ui, rc, width);
}

fn size_combo_with_host(
    host: &mut impl CompactRibbonHost,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    width: f32,
) {
    let cur = rc.cur;
    ui.spacing_mut().interact_size.y = 21.0;
    let sid = egui::Id::new("size_edit");
    let arrow_pos;
    let mut arrow_clicked = false;
    let size_menu_open;
    let enter_pick: Option<f32>;
    let mut esc_cancelled = false;
    {
        let (size_buf, size_menu, font_menu) = host.compact_size_combo_state_mut();
        let edited = sid.with("size_edited");
        if !ui.memory(|m| m.has_focus(sid)) && !ui_kit::text_edit_context_menu_open(ui.ctx(), sid) {
            ui.ctx().data_mut(|d| d.remove_temp::<bool>(edited));
            if rc.size_mixed {
                if !size_buf.is_empty() {
                    size_buf.clear();
                }
            } else {
                if size_buf.parse::<f32>().ok() != Some(cur.size) {
                    size_buf.clear();
                    let _ = std::fmt::Write::write_fmt(size_buf, format_args!("{}", cur.size));
                }
            }
        }
        let pal = crate::theme::palette();
        let (crect, _) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
        let hovered = ui.rect_contains_pointer(crect);
        let size_focused = ui.memory(|m| m.has_focus(sid));
        let active = size_focused || *size_menu;
        let hov_t = ui_kit::anim_hover(ui.ctx(), sid.with("combo_hov"), hovered && !active);
        let stroke_col = if active {
            pal.accent
        } else {
            ui_kit::lerp_color(pal.chrome_separator(), pal.card_border, hov_t)
        };
        let fill_col = if active {
            pal.grid_bg
        } else {
            ui_kit::lerp_color(pal.grid_bg, pal.hover, hov_t)
        };
        ui.painter().rect(
            crect,
            4.0,
            fill_col,
            egui::Stroke::new(1.0_f32, stroke_col),
            egui::StrokeKind::Inside,
        );
        let arrow_rect = Rect::from_min_max(
            egui::pos2(crect.right() - 18.0, crect.top() + 1.0),
            egui::pos2(crect.right() - 1.0, crect.bottom() - 1.0),
        );
        let text_rect = Rect::from_min_max(
            egui::pos2(crect.left() + 7.0, crect.top() + 1.0),
            egui::pos2(crect.right() - 19.0, crect.bottom() - 1.0),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let mut sr = ui_kit::EditField::new(sid)
            .sized(Vec2::new(text_rect.width(), 20.0))
            .show(&mut child, size_buf, |edit| edit.frame(false));
        if sr.hovered() || sr.contains_pointer() {
            sr = sr.on_hover_text(crate::i18n::pick(
                "字号（磅），回车应用",
                "Font size (pt), press Enter to apply",
            ));
        }
        if rc.a11y {
            let _ = ui.ctx().accesskit_node_builder(sid, |node| {
                node.set_label(crate::i18n::pick("字号", "Font Size").to_string());
            });
        }
        let ar = ui.interact(arrow_rect, egui::Id::new("size_arrow"), Sense::click());
        if rc.a11y {
            ui_kit::a11y_name(&ar, crate::i18n::pick("字号 下拉", "Font size dropdown"), true, None);
        }
        arrow_pos = egui::pos2(crect.left(), crect.bottom());
        let c = arrow_rect.center();
        ui_kit::caret(ui, c, crate::theme::palette().text_weak);
        if ar.clicked() {
            arrow_clicked = true;
            *size_menu = !*size_menu;
            *font_menu = false;
        }
        if sr.changed() {
            ui.ctx().data_mut(|d| d.insert_temp(edited, true));
        }
        enter_pick = if ui_kit::text_edit_enter_submitted(ui, &sr) {
            ui.ctx().input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            });
            ui.memory_mut(|m| m.surrender_focus(sid));
            // Enter on a merely focused field must not apply the active cell's
            // size to an entire mixed selection. An explicit edit of that same
            // size remains meaningful for other cells in the selection.
            let changed = ui
                .ctx()
                .data_mut(|d| d.remove_temp::<bool>(edited))
                .unwrap_or(false);
            size_buf
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|v| changed && v.is_finite())
                .map(|v| v.clamp(6.0, 409.0))
        } else {
            None
        };
        if (size_focused || sr.lost_focus())
            && ui.ctx().input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            ui.ctx().data_mut(|d| d.remove_temp::<bool>(edited));
            ui.memory_mut(|m| m.surrender_focus(sid));
            *size_menu = false;
            esc_cancelled = true;
        }
        size_menu_open = *size_menu;
    }
    if let Some(v) = enter_pick {
        host.compact_set_font_size(v);
    } else if esc_cancelled {
        host.compact_restore_editor_focus();
    }
    if size_menu_open {
        let ctx = ui.ctx().clone();
        let mut pick: Option<f32> = None;
        let mut close = false;
        let size_list_id = egui::Id::new("size_list");
        let size_enter = ui_kit::anim_enter(&ctx, size_list_id);
        let area = egui::Area::new(size_list_id)
            .fixed_pos(egui::pos2(arrow_pos.x, arrow_pos.y + 3.0 + (1.0 - size_enter) * 3.0))
            .order(egui::Order::Foreground)
            .show(&ctx, |ui| {
                ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.set_min_width(92.0);
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for size in [
                                9.0f32, 10.0, 11.0, 12.0, 14.0, 16.0, 18.0, 20.0, 24.0, 28.0,
                                36.0, 48.0, 72.0,
                            ] {
                                if ui_kit::selectable_item(ui, !rc.size_mixed && (cur.size - size).abs() < 0.01,
                                        format!("{size:.0}"),
                                    )
                                    .clicked()
                                {
                                    pick = Some(size);
                                    close = true;
                                }
                            }
                        });
                });
            });
        let picked_any = pick.is_some();
        if let Some(p) = pick {
            host.compact_set_font_size(p);
        }
        let outside = !arrow_clicked
            && ctx.input(|i| i.pointer.any_click())
            && !ctx
                .input(|i| i.pointer.interact_pos())
                .map(|p| area.response.rect.contains(p))
                .unwrap_or(false);
        let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if close || outside || esc {
            let (_, size_menu, _) = host.compact_size_combo_state_mut();
            *size_menu = false;
            if esc && !picked_any {
                host.compact_restore_editor_focus();
            }
        }
    }
}

fn slider(
    app: &mut SheetApp,
    ui: &mut egui::Ui,
    rc: RibbonFrameCtx<'_>,
    c: &Ctl,
    min: f32,
    max: f32,
) {
    let st = app.ctl_state_with_style(&c.id, rc.cur);
    if !st.visible {
        return;
    }
    let mut z = app.doc.view.zoom;
    let enabled = on_enabled(c, &st);
    let changed = ui
        .add_enabled_ui(enabled, |ui| {
            ui_kit::vector_zoom_slider(
                ui,
                ("ribbon_slider", &c.id),
                &mut z,
                c.width.unwrap_or(104.0),
                crate::i18n::pick("视图缩放百分比", "Zoom percentage"),
            )
        })
        .inner;
    if changed {
        app.set_zoom_interactive(z.clamp(min, max), ui.ctx());
    }
}

fn first_group_icon(nodes: &[Node]) -> Icon {
    for n in nodes {
        match n {
            Node::Button(c) | Node::Toggle(c) | Node::Split { ctl: c, .. } | Node::DropDown { ctl: c, .. } | Node::Gallery { ctl: c, .. } => {
                if let Some(ic) = c.image.as_deref().and_then(icon_of) {
                    return ic;
                }
            }
            Node::Menu(m) => {
                if let Some(ic) = m.ctl.image.as_deref().and_then(icon_of) {
                    return ic;
                }
            }
            Node::Box { children, .. } => {
                let ic = first_group_icon(children);
                if ic != Icon::Grid {
                    return ic;
                }
            }
            _ => {}
        }
    }
    Icon::Grid
}

/// 放大窗口后，原来折叠的组可能不再绘制触发器。只释放该组仍占用的弹层。
fn track_folded_popup(ui: &egui::Ui, visible: Option<egui::Id>) {
    ui.memory_mut(|m| {
        let key = egui::Id::new("ribbon_folded_group_owner");
        let previous = m.data.get_temp::<egui::Id>(key);
        if previous == visible { return; }
        if previous.is_some_and(|id| m.is_popup_open(id)) {
            m.close_popup();
        }
        if let Some(id) = visible {
            m.data.insert_temp(key, id);
        } else {
            m.data.remove::<egui::Id>(key);
        }
    });
}

/// 窄屏整组折叠按钮：完整 76px 高大图标 + 组名 + 下拉箭头（与其余大按钮视觉等高，实测前进宽度）。
fn menu_chevron(
    ui: &mut egui::Ui,
    tab_id: &str,
    label: &str,
    icon: Icon,
    add_contents: impl FnOnce(&mut egui::Ui, &mut Rect),
) -> Option<egui::Id> {
    let pop_id = ui.make_persistent_id(("ribbon_collapsed_grp", tab_id, label));
    let pass_id = pop_id.with("pass");
    let galley = layout_text(ui, label, 12.0);
    let w = (galley.size().x + 16.0).max(52.0);
    let resp = ui_kit::big_sized_menu_galley(ui, icon, Some(galley), Vec2::new(w, 76.0));
    ui_kit::a11y_name(&resp, label, true, None);
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(pop_id));
        ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
    if ui.memory(|m| m.is_popup_open(pop_id)) {
        let screen = ui.ctx().screen_rect();
        let px = resp.rect.left().clamp(screen.left() + 6.0, (screen.right() - 260.0).max(6.0));
        let py = resp.rect.bottom() + 4.0;
        // “更多”的子菜单在另一个图层，按下其中的命令时需保持父菜单到释放。
        let mut submenu = Rect::NOTHING;
        let area = egui::Area::new(pop_id.with("area"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(px, py))
            .show(ui.ctx(), |ui| {
                ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        add_contents(ui, &mut submenu);
                    });
                });
            });
        if ui_kit::should_dismiss_popup(ui.ctx(), pass_id, &[resp.rect, area.response.rect, submenu]) {
            ui.memory_mut(|m| m.close_popup());
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    } else {
        ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
    ui.memory(|m| m.is_popup_open(pop_id)).then_some(pop_id)
}

pub fn icon_of(name: &str) -> Option<Icon> {
    Some(match name {
        "Open" => Icon::Open,
        "Save" => Icon::Save,
        "SaveAs" => Icon::SaveAs,
        "Print" => Icon::Print,
        "Undo" => Icon::Undo,
        "Redo" => Icon::Redo,
        "Paste" => Icon::Paste,
        "Cut" => Icon::Cut,
        "Copy" => Icon::Copy,
        "Brush" => Icon::Brush,
        "TextDirection" => Icon::TextDir,
        "HeaderFooter" => Icon::HeaderFooter,
        "GroupRows" => Icon::GroupRows,
        "UngroupRows" => Icon::UngroupRows,
        "ShowDetail" => Icon::ShowDetail,
        "HideDetail" => Icon::HideDetail,
        "Validation" => Icon::Validation,
        "SplitColumns" => Icon::SplitColumns,
        "RemoveDup" => Icon::RemoveDup,
        "Consolidate" => Icon::Consolidate,
        "ImportCsv" => Icon::ImportCsv,
        "ImportBook" => Icon::ImportBook,
        "WhatIf" => Icon::WhatIf,
        "OutlineLevels" => Icon::OutlineLevels,
        "GoalSeek" => Icon::GoalSeek,
        "Eye" => Icon::Eye,
        "EyeOff" => Icon::EyeOff,
        "PageLayout" => Icon::PageLayout,
        "PageBreak" => Icon::PageBreak,
        "NormalView" => Icon::NormalView,
        "ShowHeadings" => Icon::ShowHeadings,
        "FormulaBar" => Icon::FormulaBar,
        "TextSpill" => Icon::TextSpill,
        "ViewPane" => Icon::ViewPane,
        "FormulaView" => Icon::FormulaView,
        "PivotRefresh" => Icon::PivotRefresh,
        "FolderPlus" => Icon::FolderPlus,
        "AppDefault" => Icon::AppDefault,
        "AppAdd" => Icon::AppAdd,
        "PdfExport" => Icon::PdfExport,
        "HostTakeover" => Icon::HostTakeover,
        "UpdateCheck" => Icon::UpdateCheck,
        "NewFile" => Icon::NewFile,
        "MacroRun" => Icon::MacroRun,
        "MacroExport" => Icon::Macro,
        "VisualBasicEditor" => Icon::Code,
        "Compare" => Icon::Compare,
        "SyncScroll" => Icon::SyncScroll,
        "ValidationCircleInvalid" => Icon::InvalidCircle,
        "FormatCells" => Icon::FormatCells,
        "TextVerticalDraw" => Icon::TextVerticalDraw,
        "TextBoxDraw" => Icon::TextBoxDraw,
        "CalcSheet" => Icon::CalcSheet,
        "SheetRef" => Icon::SheetRef,
        "FilterReapply" => Icon::FilterReapply,
        "SortDialog" => Icon::SortDialog,
        "ShowChanges" => Icon::ShowChanges,
        "SheetViewSwitch" => Icon::SheetViewSwitch,
        "Zoom100" => Icon::Zoom100,
        "ZoomDialog" => Icon::ZoomDialog,
        "ZoomIn" => Icon::ZoomIn,
        "Unfreeze" => Icon::Unfreeze,
        "TableToRange" => Icon::TableToRange,
        "TableFillCalculated" => Icon::Fill,
        "SparkEdit" => Icon::SparkEdit,
        "ChartEdit" => Icon::ChartEdit,
        "PivotOptions" => Icon::PivotOptions,
        "ChartList" => Icon::ChartList,
        "Spelling" => Icon::Spelling,
        "CommentPrev" => Icon::CommentPrev,
        "CommentNext" => Icon::CommentNext,
        "ShowComment" => Icon::ShowComment,
        "A11y" => Icon::A11y,
        "Online" => Icon::Online,
        "AutoShare" => Icon::AutoShare,
        "Help" => Icon::Help,
        "About" => Icon::About,
        "Orientation" => Icon::Orientation,
        "PaperSize" => Icon::PaperSize,
        "PrintGrid" => Icon::PrintGrid,
        "PrintHeadings" => Icon::PrintHeadings,
        "PrintArea" => Icon::PrintArea,
        "ErrorCheck" => Icon::ErrorCheck,
        "NameTag" => Icon::NameTag,
        "WatchPane" => Icon::WatchPane,
        "FreezeRow" => Icon::FreezeRow,
        "FreezeCol" => Icon::FreezeCol,
        "Pin" => Icon::Pin,
        "NewView" => Icon::NewView,
        "ZoomSelection" => Icon::ZoomSelection,
        "Scenario" => Icon::Scenario,
        "WorkbookLinks" => Icon::DocLink,
        "DocLink" => Icon::DocLink,
        "TextVertical" => Icon::TextDir,
        "Fill" => Icon::Fill,
        "FontColor" => Icon::FontColor,
        "AlignL" => Icon::AlignL,
        "AlignC" => Icon::AlignC,
        "AlignR" => Icon::AlignR,
        "Top" => Icon::Top,
        "Middle" => Icon::Middle,
        "Bottom" => Icon::Bottom,
        "Wrap" => Icon::Wrap,
        "Merge" => Icon::Merge,
        "Borders" => Icon::Border,
        "Currency" => Icon::Currency,
        "Percent" => Icon::Percent,
        "Comma" => Icon::Comma,
        "SortAsc" => Icon::SortAsc,
        "SortDesc" => Icon::SortDesc,
        "Filter" => Icon::Filter,
        "Find" => Icon::Find,
        "Chart" => Icon::Chart,
        "Image" => Icon::Image,
        "Table" => Icon::Table,
        "Comment" => Icon::Comment,
        "Pivot" => Icon::Pivot,
        "Link" => Icon::Link,
        "Revision" => Icon::Revision,
        "Zoom" => Icon::Zoom,
        "Calc" => Icon::Calc,
        "Sheet" => Icon::Sheet,
        "Share" => Icon::Share,
        "Fx" => Icon::Fx,
        "Sum" => Icon::Sum,
        "Grid" => Icon::Grid,
        "Close" => Icon::Close,
        "Plus" => Icon::Plus,
        "Refresh" => Icon::Refresh,
        "DecInc" => Icon::DecInc,
        "DecDec" => Icon::DecDec,
        "FontGrow" => Icon::FontGrow,
        "FontShrink" => Icon::FontShrink,
        "Freeze" => Icon::Freeze,
        "Lock" => Icon::Lock,
        "Cf" => Icon::Cf,
        "Eraser" => Icon::Eraser,
        "ClearFmt" => Icon::ClearFmt,
        "IndentInc" => Icon::IndentInc,
        "IndentDec" => Icon::IndentDec,
        "Symbol" => Icon::Symbol,
        "ZhS" => Icon::ZhS,
        "ZhT" => Icon::ZhT,
        "RichText" => Icon::RichText,
        "TraceIn" => Icon::TraceIn,
        "TraceOut" => Icon::TraceOut,
        "SparkLine" => Icon::SparkLine,
        "SparkColumn" => Icon::SparkColumn,
        "SparkLoss" => Icon::SparkLoss,
        "TextBox" => Icon::TextBox,
        "PasteValues123" => Icon::PasteValues123,
        "PasteValuesVisible" => Icon::PasteValuesVisible,
        "StrikeThrough" => Icon::StrikeThrough,
        "Spotlight" => Icon::Spotlight,
        "SplitPanes" => Icon::SplitPanes,
        "HighlightDup" => Icon::HighlightDup,
        "RejectDup" => Icon::RejectDup,
        "MergeSame" => Icon::MergeSame,
        "InsertCell" => Icon::InsertCell,
        "DeleteCell" => Icon::DeleteCell,
        "CellStyle" => Icon::CellStyle,
        "FnBook" => Icon::FnBook,
        "Transpose" => Icon::Transpose,
        "PasteLink" => Icon::PasteLink,
        "PastePic" => Icon::PastePic,
        "NoBorder" => Icon::NoBorder,
        "ColWidth" => Icon::ColWidth,
        _ => return None,
    })
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    struct RibbonProbe {
        ctx: egui::Context,
        app: Box<SheetApp>,
        width: f32,
    }

    impl RibbonProbe {
        fn new(width: f32, single_line: bool) -> Self {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.app.prefs.compact_ribbon = single_line;
            app.chrome.ribbon_tab = 1;
            Self { ctx, app, width }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(self.width, 440.0))),
                events,
                ..Default::default()
            };
            self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.horizontal(|ui| tabs(&mut self.app, ui));
                    if self.app.chrome.ribbon_collapsed { return; }
                    if self.app.app.prefs.compact_ribbon {
                        let row = ui.vertical(|ui| draw_compact_ribbon_bar(&mut *self.app, ui));
                        assert!((row.response.rect.height() - ui_kit::COMPACT_RIBBON_H).abs() < 1.0);
                    } else {
                        ui.horizontal_top(|ui| body(&mut self.app, ui));
                    }
                });
            })
        }

        fn settled(&mut self) -> egui::FullOutput {
            for _ in 0..3 {
                self.frame(vec![]);
            }
            self.frame(vec![])
        }

        fn bounds(&mut self, label: &str) -> Rect {
            let nodes = self.settled().platform_output.accesskit_update.unwrap().nodes;
            let b = nodes.iter().find_map(|(_, node)| {
                if node.label() == Some(label) { node.bounds() } else { None }
            }).unwrap_or_else(|| panic!("missing {label} at width {}: {:?}", self.width,
                nodes.iter().filter_map(|(_, n)| n.label()).collect::<Vec<_>>()));
            let rect = Rect::from_min_max(
                egui::pos2(b.x0 as f32, b.y0 as f32),
                egui::pos2(b.x1 as f32, b.y1 as f32),
            );
            assert!(rect.left() >= 0.0 && rect.right() <= self.width && rect.bottom() <= 440.0,
                "{label} outside viewport at width {}: {rect:?}", self.width);
            rect
        }

        fn click(&mut self, label: &str) {
            let pos = self.bounds(label).center();
            self.click_at(pos);
        }

        fn click_at(&mut self, pos: egui::Pos2) {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
        }
    }

    #[test]
    fn ribbon_axis_buttons_keep_neighbours_references_and_history() {
        use sheetcore::{Cell, Sheet, Value, Workbook, xlsx};
        let env = crate::test_env::TestEnv::new("ribbon-axis-click");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        for label in ["删除", "插入", "删除 选项"] {
            let mut probe = RibbonProbe::new(1920.0, false);
            let app = &mut probe.app;
            app.workspace.has_open_workbook = true;
            for (r, c, amount) in [(0, 0, 100.), (1, 1, 200.), (0, 2, 300.), (10, 20, 400.)] {
                app.wb.sheet_mut(0).set(r, c, Cell { value: Value::Number(amount), formula: None });
            }
            let mut other = Sheet::new("Totals");
            other.set(0, 0, Cell { value: Value::Number(300.), formula: Some("=Sheet1!C1".into()) });
            app.wb.sheets.push(other);
            app.sel = (1, 1);
            app.sel_end = app.sel;
            app.select_whole_col();
            // “插入”同时是选项卡名。按可访问角色定位功能区的主按钮和箭头。
            let nodes = probe.settled().platform_output.accesskit_update.unwrap().nodes;
            let button = nodes.iter().find_map(|(_, node)| {
                if node.role() == egui::accesskit::Role::Button && node.label() == Some(label) {
                    node.bounds()
                } else {
                    None
                }
            }).unwrap_or_else(|| panic!("找不到按钮 {label}"));
            probe.click_at(egui::pos2(
                ((button.x0 + button.x1) / 2.) as f32,
                ((button.y0 + button.y1) / 2.) as f32,
            ));
            let app = &mut probe.app;
            assert_eq!(app.chrome.ribbon_tab, 1);
            let check = |wb: &Workbook, col: u32, reference: &str| {
                assert_eq!(wb.sheet(0).value(0, 0), Value::Number(100.), "{label}");
                assert_eq!(wb.sheet(0).value(0, col), Value::Number(300.), "{label}");
                assert_eq!(wb.sheet(0).value(10, col + 18), Value::Number(400.), "{label}");
                assert_eq!(wb.sheet(1).get(0, 0).unwrap().formula.as_deref(), Some(reference));
                assert_eq!(wb.sheet(1).value(0, 0), Value::Number(300.));
            };
            if label == "删除 选项" {
                assert!(app.chrome.ribbon_popup.is_some());
                assert_eq!(app.undo.depth(), (0, 0));
                check(&app.wb, 2, "=Sheet1!C1");
                continue;
            }
            let (col, reference) = if label == "删除" { (1, "=Sheet1!B1") } else { (3, "=Sheet1!D1") };
            check(&app.wb, col, reference);
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
            if label == "插入" {
                assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(200.));
            }
            assert_eq!(app.undo.depth(), (1, 0));
            let path = env.path("axis.xlsx");
            xlsx::save_atomic(&path, &app.wb).unwrap();
            check(&xlsx::load(&path).unwrap(), col, reference);
            app.do_undo(false);
            check(&app.wb, 2, "=Sheet1!C1");
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(200.));
            app.do_undo(true);
            check(&app.wb, col, reference);
        }
    }

    #[test]
    fn format_painter_toggle_handles_real_ribbon_double_click() {
        let _env = crate::test_env::TestEnv::new("ribbon-format-painter-double-click");
        let mut probe = RibbonProbe::new(1440.0, false);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        probe.app.workspace.has_open_workbook = true;
        probe.click("格式刷");
        assert!(!probe.app.clipboard.format_painter.as_ref().unwrap().continuous);
        probe.click("格式刷");
        assert!(probe.app.clipboard.format_painter.as_ref().unwrap().continuous);
        let output = probe.settled();
        let nodes = output.platform_output.accesskit_update.unwrap().nodes;
        let (_, button) = nodes.iter().find(|(_, node)| node.label() == Some("格式刷")).unwrap();
        assert_eq!(button.toggled(), Some(egui::accesskit::Toggled::True));
        // 让下一次点击发生在双击间隔之外。
        for _ in 0..36 {
            probe.frame(vec![]);
        }
        probe.click("格式刷");
        assert!(probe.app.clipboard.format_painter.is_none());
    }

    #[test]
    fn ribbon_display_menu_respects_preference_and_short_window() {
        use egui::{Event, Key, Modifiers};
        let _env = crate::test_env::TestEnv::new("ribbon-display-choice");
        let mut probe = RibbonProbe::new(1440.0, false);
        crate::install_fonts(&probe.ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        probe.app.workspace.has_open_workbook = true;
        let original_dirty = probe.app.wb.dirty;
        let draw = |p: &mut RibbonProbe, height: f32, events: Vec<Event>| {
            let modifiers = events.iter().find_map(|e| match e {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            }).unwrap_or_default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(p.width, height))),
                events, modifiers, ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            p.ctx.run(input, |ctx| eframe::App::update(&mut *p.app, ctx, &mut frame))
        };
        let bounds = |out: &egui::FullOutput, name: &str| {
            let nodes = &out.platform_output.accesskit_update.as_ref().unwrap().nodes;
            let r = nodes.iter().find_map(|(_, n)| {
                if n.label() == Some(name) { n.bounds() } else { None }
            }).unwrap_or_else(|| panic!("missing {name}: {:?}",
                nodes.iter().filter_map(|(_, n)| n.label()).collect::<Vec<_>>()));
            Rect::from_min_max(egui::pos2(r.x0 as f32, r.y0 as f32), egui::pos2(r.x1 as f32, r.y1 as f32))
        };
        let click = |p: &mut RibbonProbe, name: &str| {
            for _ in 0..2 { let _ = draw(p, 440.0, vec![]); }
            let out = draw(p, 440.0, vec![]);
            let rect = bounds(&out, name);
            assert!(rect.right() <= p.width && rect.bottom() <= 440.0, "{name} {rect:?}");
            let pos = rect.center();
            let _ = draw(p, 440.0, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(p, 440.0, vec![Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
                }]);
            }
        };

        for _ in 0..3 { let _ = draw(&mut probe, 641.0, vec![]); }
        let tall = probe.app.interaction.last_pane.y;
        let _ = draw(&mut probe, 640.0, vec![]);
        let short = probe.app.interaction.last_pane.y;
        assert!(tall - short >= 10.0, "grid did not move up: {tall} vs {short}");
        for width in [1440.0, 1080.0, 1079.0, 1024.0, 760.0] {
            probe.width = width;
            let _ = draw(&mut probe, 440.0, vec![]);
            let out = draw(&mut probe, 440.0, vec![]);
            let mut right = 0.0;
            for name in ["自动保存", "开始", "共享", "AI 助手", "批注", "功能区显示方式", "折叠功能区"] {
                let rect = bounds(&out, name);
                assert!(rect.left() >= right && rect.right() <= width, "{name} {width} {rect:?} after {right}");
                right = rect.right();
                if name == "AI 助手" {
                    assert_eq!(rect.width() < 45.0, width < 1080.0, "{width} {rect:?}");
                }
            }
            assert!(!probe.app.app.prefs.compact_ribbon && !probe.app.chrome.ribbon_collapsed);
        }
        click(&mut probe, "功能区显示方式");
        click(&mut probe, "单行精简");
        assert!(crate::ui_prefs::UiPrefs::load().compact_ribbon);
        let _ = draw(&mut probe, 440.0, vec![]);
        let compact = probe.app.interaction.last_pane.y;
        assert!(compact < short - 60.0);
        click(&mut probe, "功能区显示方式");
        click(&mut probe, "仅显示页签");
        assert!(probe.app.chrome.ribbon_collapsed && probe.app.app.prefs.compact_ribbon);
        let _ = draw(&mut probe, 440.0, vec![]);
        assert!(probe.app.interaction.last_pane.y < compact - 30.0);
        for pressed in [true, false] {
            let _ = draw(&mut probe, 440.0, vec![Event::Key {
                key: Key::F1, physical_key: None, pressed, repeat: false, modifiers: Modifiers::COMMAND,
            }]);
        }
        assert!(!probe.app.chrome.ribbon_collapsed && probe.app.app.prefs.compact_ribbon);
        click(&mut probe, "功能区显示方式");
        click(&mut probe, "完整功能区");
        assert!(!probe.app.chrome.ribbon_collapsed && !crate::ui_prefs::UiPrefs::load().compact_ribbon);
        assert_eq!(probe.app.wb.dirty, original_dirty);
        assert!(!probe.app.undo.can_undo());
    }

    #[test]
    fn data_tab_keeps_priority_labels_and_validation_menu_across_widths() {
        let _env = crate::test_env::TestEnv::new("ribbon-data-widths");
        let mut probe = RibbonProbe::new(1440.0, false);
        crate::install_fonts(&probe.ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        probe.click("数据");
        for width in [1920.0, 1440.0, 1366.0, 1280.0, 1200.0, 1060.0, 1024.0, 760.0, 1280.0] {
            probe.width = width;
            let out = probe.settled();
            let mut labels = vec!["分列", "升序", "降序", "筛选"];
            if width >= 1280.0 {
                labels.extend(["删除重复项", "数据验证", "规划求解", "单变量求解", "模拟运算表", "方案管理器"]);
            } else {
                labels.extend(["去重", "验证", "高级"]);
                if width >= 1024.0 { labels.extend(["规划", "单变量", "运算表", "方案"]); }
            }
            let mut rects = Vec::new();
            for label in labels {
                let rect = out.shapes.iter().find_map(|s| {
                    let egui::Shape::Text(t) = &s.shape else { return None };
                    if t.galley.text() != label { return None; }
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    assert!(!t.galley.elided && s.clip_rect.contains_rect(rect) && rect.right() <= width,
                        "{label} clipped at {width}: {rect:?}");
                    Some(rect)
                }).unwrap_or_else(|| panic!("missing {label} at {width}"));
                assert!(rects.iter().all(|other| !rect.intersects(*other)), "{label} overlaps at {width}");
                rects.push(rect);
            }
            let main = probe.bounds("数据验证");
            let arrow = probe.bounds("数据验证 选项");
            assert!(main.right() <= arrow.left() && arrow.width() >= 14.0);
        }
        probe.width = 1024.0;
        probe.click("批处理工具");
        probe.bounds("多表与重组");
        assert!(probe.ctx.memory(|m| m.any_popup_open()));
        probe.width = 1440.0;
        probe.bounds("多表与重组");
        assert!(!probe.ctx.memory(|m| m.any_popup_open()), "hidden group still captures input");
        probe.width = 760.0;
        probe.bounds("更多");
        probe.click("数据验证 选项");
        probe.bounds("圈释无效数据");
        assert!(matches!(&probe.app.chrome.ribbon_popup, Some(Popup {
            kind: PopupKind::Menu(m), ..
        }) if m.ctl.id == "DataValidationMenu"));
    }

    /// 任何宽度下，展开着的小按钮都要带文字；放不下时整组收起，而不是剩一排要猜的图标。
    #[test]
    fn narrow_ribbon_keeps_text_on_every_visible_labelled_button() {
        let _env = crate::test_env::TestEnv::new("ribbon-narrow-text");
        fn labelled<'a>(list: &'a [Node], out: &mut Vec<&'a str>) {
            let mut leaves = Vec::new();
            compact_leaves(list, &mut leaves);
            out.extend(leaves.into_iter().filter_map(|n| match n {
                Node::Button(c) | Node::Toggle(c) | Node::Split { ctl: c, .. } => Some(c),
                Node::Menu(m) => Some(&m.ctl),
                _ => None,
            }).filter(|c| c.image.is_some()).filter_map(|c| c.label.as_deref()));
        }
        let ribbon = crate::ribbon::load();
        for tab in 1..ribbon.tabs.len() {
            let mut names = Vec::new();
            for g in ribbon.tabs[tab].groups.iter().filter(|g| !g.compact_icons_only) {
                labelled(&g.children, &mut names);
            }
            for width in [1440.0, 1280.0, 1024.0, 960.0, 760.0] {
                let mut probe = RibbonProbe::new(width, false);
                crate::install_fonts(&probe.ctx);
                crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
                probe.app.chrome.ribbon_tab = tab;
                let out = probe.settled();
                let texts: Vec<Rect> = out.shapes.iter().filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if !t.galley.text().trim().is_empty() =>
                        Some(Rect::from_min_size(t.pos, t.galley.size())),
                    _ => None,
                }).collect();
                let mut seen = 0;
                for (_, node) in out.platform_output.accesskit_update.unwrap().nodes {
                    let (Some(label), Some(b)) = (node.label(), node.bounds()) else { continue };
                    // 页签栏与命令重名（如“批注”），只看功能区主体
                    if b.y0 < 34.0 || !names.contains(&label) { continue; }
                    let rect = Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32));
                    assert!(texts.iter().any(|t| rect.expand(1.0).contains(t.center())),
                        "{}/{label} 在宽 {width} 时只剩图标: {rect:?}", ribbon.tabs[tab].label);
                    assert!(rect.right() <= width, "{label} 超出窗口: {rect:?} / {width}");
                    seen += 1;
                }
                assert!(seen > 0, "{} 在宽 {width} 时没有任何可用按钮", ribbon.tabs[tab].label);
            }
        }
    }

    #[test]
    fn home_style_keytips_open_menus_without_applying_commands() {
        use egui::Key;
        let _env = crate::test_env::TestEnv::new("style-keytips");
        for (key, name) in [(Key::L, "条件格式"), (Key::T, "套用表格格式"), (Key::J, "单元格样式")] {
            let mut probe = RibbonProbe::new(1440.0, false);
            let dirty = probe.app.wb.dirty;
            probe.app.chrome.keytips = true;
            probe.app.chrome.keytip_tab = Some(1);
            let anchor = probe.bounds(name).left_bottom();
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let _ = probe.ctx.run(input, |ctx| probe.app.handle_keys(ctx));
            let popup = probe.app.chrome.ribbon_popup.as_ref().expect("style keytip opens a menu");
            assert_eq!(popup.pos, anchor);
            assert!(match (&popup.kind, key) {
                (PopupKind::Menu(m), Key::L) => m.ctl.id == "ConditionalFormatting",
                (PopupKind::Menu(m), Key::T) => m.ctl.id == "FormatAsTable",
                (PopupKind::Items(items), Key::J) => items.len() == 20 && items[0].id == "StyleNormal",
                _ => false,
            });
            assert!(probe.app.wb.sheet(0).tables.is_empty());
            assert_eq!(probe.app.wb.dirty, dirty);
        }
    }

    #[test]
    fn home_styles_use_one_menu_column_at_every_width() {
        let _env = crate::test_env::TestEnv::new("home-styles");
        for width in [970.0, 1024.0, 1280.0, 1440.0, 1920.0, 2560.0, 760.0] {
            let mut probe = RibbonProbe::new(width, false);
            if width == 760.0 { probe.click("更多"); }
            if width < 1024.0 { probe.click("样式"); }
            let out = probe.settled();
            assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.job.text == "Aa")), "inline style previews at {width}");
            let rows = ["条件格式", "套用表格格式", "单元格样式"].map(|name| probe.bounds(name));
            for pair in rows.windows(2) {
                let (upper, lower) = (pair[0], pair[1]);
                assert!(upper.bottom() <= lower.top()
                    && (upper.left() - lower.left()).abs() < 1.0
                    && (upper.right() - lower.right()).abs() < 1.0,
                    "style menus must align at {width}: {rows:?}");
            }
            probe.click("单元格样式");
            let popup = probe.app.chrome.ribbon_popup.as_ref()
                .unwrap_or_else(|| panic!("style gallery did not open at {width}"));
            assert!(matches!(&popup.kind, PopupKind::Items(items) if items.len() == 20));
            probe.click("好");
            assert!(probe.app.chrome.ribbon_popup.is_none());
            assert_ne!(probe.app.wb.sheet(0).style_of(0, 0), 0, "style not applied at {width}");
        }
    }

    #[test]
    fn compact_styles_keep_gallery_and_more_distinct() {
        let _env = crate::test_env::TestEnv::new("compact-styles");
        for width in [1024.0, 1060.0] {
            let mut probe = RibbonProbe::new(width, false);
            let out = probe.settled();
            assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.job.text == "Aa")), "compressed gallery must not draw inline previews");
            let gallery = probe.bounds("单元格样式");
            let more = probe.bounds("更多");
            assert!(gallery.right() <= more.left(), "overlapping buttons at {width}");
            probe.click("单元格样式");
            let popup = probe.app.chrome.ribbon_popup.as_ref().expect("style gallery opens");
            assert!(matches!(&popup.kind, PopupKind::Items(items)
                if items.first().unwrap().id == "StyleNormal" && items.last().unwrap().id == "StyleCurrency0"));
        }
    }

    #[test]
    fn single_line_tabs_open_xml_groups_and_commands() {
        let _env = crate::test_env::TestEnv::new("compact-xml-groups");
        let mut probe = RibbonProbe::new(1280.0, true);
        for (tab, group) in [
            ("插入", "图表"), ("页面布局", "页面设置"), ("数据", "排序和筛选"),
            ("审阅", "校对与文本"), ("视图", "工作表视图"), ("帮助", "关于"),
            ("开始", "冻结窗格"), ("公式", "公式审核"),
        ] {
            probe.click(tab);
            assert_eq!(probe.app.chrome.ribbon.tabs[probe.app.chrome.ribbon_tab].label, tab);
            assert!(!probe.app.chrome.ribbon_collapsed, "rapidly switching to {tab} collapsed the ribbon");
            assert!(probe.bounds(group).height() >= 23.0);
        }
        probe.click("公式审核");
        probe.click("监视窗口");
        assert!(probe.app.dialogs.formula.watch_open);
        assert!(!probe.ctx.memory(|m| m.any_popup_open()));
    }

    #[test]
    fn single_line_overflow_preserves_submenus_and_context() {
        let _env = crate::test_env::TestEnv::new("compact-xml-overflow");
        let mut probe = RibbonProbe::new(380.0, true);
        probe.app.chrome.ribbon_tab = 5;
        probe.click("更多");
        probe.click("批处理工具");
        probe.click("多表与重组");
        probe.bounds("两表核对…");
        assert!(matches!(&probe.app.chrome.ribbon_popup, Some(Popup {
            kind: PopupKind::Menu(m), ..
        }) if m.ctl.id == "WpsDataMenu"));

        // A keyboard collapse leaves no pointer click to dismiss groups or their submenus.
        probe.app.chrome.ribbon_collapsed = true;
        probe.frame(vec![]);
        assert!(probe.app.chrome.ribbon_popup.is_none() && probe.app.chrome.ribbon_sub.is_none());
        for (tab, label) in [(5, "更多"), (5, "获取数据"), (1, "更多精简工具")] {
            probe.app.chrome.ribbon_collapsed = false;
            probe.app.chrome.ribbon_tab = tab;
            probe.click(label);
            assert!(probe.ctx.memory(|m| m.any_popup_open()));
            probe.app.chrome.ribbon_collapsed = true;
            probe.frame(vec![]);
            assert!(!probe.ctx.memory(|m| m.any_popup_open()), "{label} blocked input while collapsed");
        }
        probe.app.chrome.ribbon_collapsed = false;
        probe.app.chrome.ribbon_tab = 5;
        probe.click("更多");
        probe.click("批处理工具");
        probe.app.chrome.ribbon_collapsed = true;
        probe.frame(vec![]);
        assert!(!probe.ctx.memory(|m| m.any_popup_open()), "pending group blocked input after collapse");
        probe.app.chrome.ribbon_collapsed = false;
        probe.click("更多");
        let unrelated = egui::Id::new("find-options");
        probe.ctx.memory_mut(|m| m.open_popup(unrelated));
        probe.app.chrome.ribbon_collapsed = true;
        probe.frame(vec![]);
        assert!(probe.ctx.memory(|m| m.is_popup_open(unrelated)));
        probe.ctx.memory_mut(|m| m.close_popup());
        probe.app.chrome.ribbon_collapsed = false;

        probe.width = 1024.0;
        probe.app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "Sales".into(), display: "Sales".into(), range: (0, 0, 2, 0),
            columns: vec!["Total".into()], column_ids: vec![1], header_row: true, ..Default::default()
        });
        probe.click("表设计");
        probe.click("工具");
        probe.bounds("填充计算列");
        probe.app.sel = (5, 5);
        probe.app.sel_end = probe.app.sel;
        probe.bounds("冻结窗格");
        assert_eq!(probe.app.chrome.ribbon_tab, 1);
        assert!(!probe.ctx.memory(|m| m.any_popup_open()), "stale table popup blocks grid input");
    }

    #[test]
    fn value_selector_distinguishes_idle_open_and_high_contrast() {
        use crate::theme::{palette_for, set_current_theme, AppTheme};
        let original = crate::theme::current_theme();
        for theme in [AppTheme::Light, AppTheme::Dark, AppTheme::HighContrast] {
            set_current_theme(theme);
            let pal = palette_for(theme);
            let ctx = egui::Context::default();
            for open in [false, true] {
                let mut selector = Rect::NOTHING;
                let frame = ctx.run(Default::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let (rect, response) = ui.allocate_exact_size(Vec2::new(96.0, 24.0), Sense::click());
                        selector = rect;
                        let popup = open.then(|| Popup {
                            kind: PopupKind::Items(Vec::new()), pos: rect.left_bottom(), opened_at: 0.0,
                        });
                        paint_value_selector(ui, &response, popup.as_ref());
                    });
                });
                let face = frame.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(face) if face.rect == selector => Some(face),
                    _ => None,
                }).expect("value selector should paint a control surface");
                assert_eq!(face.fill, if open { pal.pressed } else { pal.grid_bg });
                let expected_stroke = if open { pal.accent } else { pal.chrome_separator() };
                assert_eq!(face.stroke, egui::Stroke::new(1.0_f32, expected_stroke));
            }
        }
        set_current_theme(original);
    }

    #[test]
    fn ribbon_watch_and_calculated_column_are_clickable_above_the_group_caption() {
        let _env = crate::test_env::TestEnv::new("ribbon-command-columns");
        for (tab, command, caption) in [(4, "监视窗口", "公式审核"), (100, "填充计算列", "工具")] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.chrome.ribbon_tab = tab;
            if tab == 100 {
                let sheet = app.wb.sheet_mut(0);
                sheet.tables.push(sheetcore::table::Table {
                    name: "Sales".into(), display: "Sales".into(), range: (0, 0, 2, 0),
                    columns: vec!["Total".into()], column_ids: vec![1], header_row: true, ..Default::default()
                });
                sheet.set(1, 0, sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(3.0), formula: Some("=1+2".into()),
                });
                app.sel = (1, 0);
                app.sel_end = app.sel;
            }
            let mut frame = eframe::Frame::_new_kittest();
            let mut advance = |app: &mut SheetApp, events| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 850.0))),
                    events, ..Default::default()
                };
                ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
            };
            let mut hit = None;
            let mut caption_top = None;
            for _ in 0..4 {
                let out = advance(&mut app, vec![]);
                for (_, node) in out.platform_output.accesskit_update.unwrap().nodes {
                    if node.label() == Some(command) { hit = node.bounds(); }
                }
                caption_top = out.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == caption => Some(t.pos.y),
                    _ => None,
                });
            }
            let hit = hit.expect("command needs a named hit region");
            assert!(hit.y1 as f32 <= caption_top.expect("group caption") && hit.y1 - hit.y0 >= 23.0);
            let pos = egui::pos2((hit.x0 + hit.x1) as f32 / 2.0, (hit.y0 + hit.y1) as f32 / 2.0);
            for pressed in [true, false] {
                advance(&mut app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
            if tab == 4 { assert!(app.dialogs.formula.watch_open); }
            else { assert_eq!(app.wb.sheet(0).formula_of(2, 0), Some("=1+2")); }
        }
    }

    #[test]
    fn shape_ribbon_palette_tracks_selection_and_hides_unsupported_no_outline() {
        let _env = crate::test_env::TestEnv::new("shape-ribbon-palette");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ribbon_action("InsertShape:Rect", &ctx);
        app.ribbon_action("InsertShape:ArrowLine", &ctx);
        let open = |app: &mut SheetApp, id: &str| {
            let menu = app.chrome.ribbon.find_menu(id).unwrap();
            app.chrome.ribbon_popup = Some(Popup {
                kind: PopupKind::Menu(menu),
                pos: egui::pos2(40.0, 50.0),
                opened_at: 0.0,
            });
        };
        let render = |app: &mut SheetApp| {
            ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 720.0))),
                ..Default::default()
            }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| popup(app, ui));
            })
        };
        let no_outline = |out: &egui::FullOutput| out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Text(t)
                if t.galley.job.text == crate::i18n::pick("无轮廓", "No Outline"))
        });

        open(&mut app, "DrawShapeOutlineMenu");
        let _ = render(&mut app);
        assert!(!no_outline(&render(&mut app)));
        assert!(app.chrome.ribbon_popup.is_some());
        app.tb_select_single(Some(0));
        assert!(no_outline(&render(&mut app)));
        open(&mut app, "DrawShapeFillMenu");
        let _ = render(&mut app);
        assert!(app.chrome.ribbon_popup.is_some());
        app.tb_select_single(Some(1));
        let _ = render(&mut app);
        assert!(app.chrome.ribbon_popup.is_none());
    }

    #[test]
    fn short_window_ribbon_popups_scroll_to_the_last_command_inside_the_frame() {
        let _env = crate::test_env::TestEnv::new("ribbon-short-popup");
        for items in [false, true] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let target;
            let mut number_code = None;
            let kind = if items {
                let options = app.chrome.ribbon.find_dropdown("NumberFormat").unwrap();
                let last = options.last().unwrap();
                target = last.label.clone();
                number_code = Some(last.id.strip_prefix("fmt:").unwrap().to_owned());
                PopupKind::Items(options)
            } else {
                let menu = app.chrome.ribbon.find_menu("PasteMenu").unwrap();
                target = "选择性粘贴…".to_owned();
                let cell = sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None };
                app.clipboard.clip = Some(crate::Clip {
                    deferred: None, sheet: 0, rect: (0, 0, 0, 0), cells: vec![vec![(cell, 0)]],
                    merges: vec![], cut: false, source_rows: None, source_cols: None,
                });
                PopupKind::Menu(menu)
            };
            let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(506.0, 320.0));
            app.chrome.ribbon_popup = Some(Popup { kind, pos: screen.right_bottom(), opened_at: 0.0 });
            let mut time = 0.0;
            let mut render = |app: &mut SheetApp, events| {
                time += 1.0 / 30.0;
                ctx.run(egui::RawInput { time: Some(time), screen_rect: Some(screen), events, ..Default::default() }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| popup(app, ui));
                })
            };
            let position = |out: &egui::FullOutput| out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == target => {
                    let pos = t.pos + t.galley.size() * 0.5;
                    s.clip_rect.contains(pos).then_some(pos)
                }
                _ => None,
            });
            for _ in 0..4 { render(&mut app, vec![]); }
            let area = ctx.memory(|m| m.area_rect(egui::Id::new("ribbon_popup"))).unwrap();
            assert!(screen.shrink(4.0).contains_rect(area), "popup clipped: {area:?}");
            assert!(position(&render(&mut app, vec![])).is_none(), "last row should initially be below the scroll viewport");
            let pos = area.center();
            render(&mut app, vec![egui::Event::PointerMoved(pos), egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point, delta: Vec2::new(0.0, -850.0), modifiers: egui::Modifiers::NONE,
            }]);
            for _ in 0..16 { render(&mut app, vec![]); }
            let last = position(&render(&mut app, vec![])).expect("last command must scroll into view");
            for pressed in [true, false] {
                render(&mut app, vec![egui::Event::PointerMoved(last), egui::Event::PointerButton {
                    pos: last, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
            assert!(app.chrome.ribbon_popup.is_none());
            if let Some(code) = number_code {
                assert_eq!(app.current_style().format, code);
            } else {
                assert!(app.dialogs.cell_sheet.paste_special);
            }
        }
    }

    #[test]
    fn ribbon_color_split_swatch_matches_main_action_and_arrow_only_opens_choices() {
        let _env = crate::test_env::TestEnv::new("ribbon-color-split");
        let chosen = [42, 146, 78];
        let previous = [78, 96, 152];
        for enabled in [true, false] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.apply_fill_color(Some(previous));
            app.clipboard.last_fill_color = chosen;
            let ctl = Ctl {
                id: "FillColor".into(), image: Some("Fill".into()),
                screentip: Some("填充颜色".into()), arrow: Some(15.0), enabled,
                ..Default::default()
            };
            let menu = Menu { ctl: Ctl::default(), items: Vec::new() };
            let frame = |app: &mut SheetApp, events| {
                ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cur = app.current_style();
                        let rc = RibbonFrameCtx { cur: &cur, mid: false, narrow: false, icons_only: false, a11y: true, style_width: None, font_mixed: false, size_mixed: false };
                        split(app, ui, rc, &ctl, &menu);
                    });
                })
            };
            let output = frame(&mut app, vec![]);
            if enabled {
                let swatch = Color32::from_rgb(chosen[0], chosen[1], chosen[2]);
                assert_eq!(output.shapes.iter().filter(|s| matches!(
                    &s.shape, egui::Shape::Rect(r) if r.fill == swatch
                )).count(), 1);
            }
            let nodes = output.platform_output.accesskit_update.unwrap().nodes;
            let button = |name| {
                let node = &nodes.iter().find(|(_, node)| node.label() == Some(name)).unwrap().1;
                assert_eq!(node.is_disabled(), !enabled);
                let b = node.bounds().unwrap();
                Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
            };
            let main = button("填充颜色");
            let arrow = button("填充颜色 选项");
            assert!(main.right() <= arrow.left() && arrow.width() >= 14.0 && arrow.height() >= 24.0);
            let click = |app: &mut SheetApp, pos| {
                for pressed in [true, false] {
                    frame(app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                        pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                    }]);
                }
            };
            click(&mut app, arrow.center());
            assert_eq!(app.chrome.color_popup, enabled.then_some(false));
            assert_eq!(app.current_style().fill, Some(previous));
            app.chrome.color_popup = None;
            click(&mut app, main.center());
            assert_eq!(app.current_style().fill, Some(if enabled { chosen } else { previous }));
            assert!(app.chrome.color_popup.is_none());
        }
    }

    #[test]
    fn contextual_tab_keeps_its_selected_surface_when_only_overflow_fits() {
        let _env = crate::test_env::TestEnv::new("ribbon-context-tab-surface");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "Sales".into(), display: "Sales".into(), range: (0, 0, 2, 0),
            columns: vec!["Total".into()], column_ids: vec![1], header_row: true, ..Default::default()
        });
        app.chrome.ribbon_tab = 100;
        let label = app.chrome.ribbon.context.iter().find(|c| c.set_id == "TabSetTableTools").unwrap().tab.label.clone();
        let overflow_name = format!("更多选项卡，当前页为{label}");
        for theme in crate::theme::AppTheme::ALL {
            crate::theme::apply_app_theme(&ctx, theme);
            let pal = crate::theme::palette();
            let (fill, ink) = ui_kit::active_tab_colors(pal);
            for width in [1440.0, 48.0] {
                let out = ctx.run(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 100.0))),
                    ..Default::default()
                }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| { ui.horizontal(|ui| tabs(&mut app, ui)); });
                });
                let selected = out.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.fill == fill && r.rect.height() >= 18.0 => Some(r.rect),
                    _ => None,
                }).expect("the selected tab or its overflow trigger needs a full surface");
                let has_accent_bar = out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                    if r.fill == pal.accent
                        && r.rect.width() >= 14.0
                        && r.rect.height() <= 2.5
                        && r.rect.center().y > selected.center().y));
                if width > 100.0 {
                    assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                        if t.galley.job.text == label && t.override_text_color == Some(ink)
                        && selected.contains(t.pos + 0.5 * t.galley.size()))));
                    assert_eq!(
                        has_accent_bar,
                        pal.theme != crate::theme::AppTheme::HighContrast,
                        "active visible tab should paint bottom accent bar outside HighContrast"
                    );
                } else {
                    assert_eq!(selected.width(), 28.0);
                    assert!(out.platform_output.accesskit_update.unwrap().nodes.iter()
                        .any(|(_, node)| node.label() == Some(overflow_name.as_str())));
                    assert!(!has_accent_bar, "overflow trigger uses full active surface without bottom bar");
                }
            }
        }
    }

    #[test]
    fn ribbon_overflow_selects_hidden_tab_and_double_click_collapses_it() {
        let _env = crate::test_env::TestEnv::new("ribbon-tab-overflow");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.chrome.ribbon_tab = 1;
        let last = app.chrome.ribbon.tabs.len() - 1;
        let last_label = app.chrome.ribbon.tabs[last].label.clone();
        let mut menu_button = egui::Pos2::ZERO;
        let mut time = 0.0;
        let mut frame = |app: &mut SheetApp, click: Option<(egui::Pos2, bool)>| {
            time += if click.is_none() { 1.0 } else { 0.016 };
            let mut events = Vec::new();
            if let Some((pos, pressed)) = click {
                events.push(egui::Event::PointerMoved(pos));
                events.push(egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                });
            }
            let out = ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(420.0, 440.0))),
                events, time: Some(time), ..Default::default()
            }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let bounds = Rect::from_min_size(ui.cursor().min, Vec2::new(156.0, ui_kit::TAB_H));
                    let mut row = ui.new_child(egui::UiBuilder::new()
                        .max_rect(bounds)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)));
                    row.spacing_mut().item_spacing.x = 0.0;
                    tabs(app, &mut row);
                    let button_id = row.make_persistent_id("tab_overflow").with("button");
                    let rect = ctx.read_response(button_id).expect("overflow button").rect;
                    assert!(rect.right() <= bounds.right() + 1.0);
                    menu_button = rect.center();
                });
            });
            let label_pos = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == last_label => Some(t.pos + t.galley.size() / 2.0),
                _ => None,
            });
            (menu_button, label_pos)
        };

        let (menu, hidden) = frame(&mut app, None);
        assert!(hidden.is_none());
        frame(&mut app, Some((menu, true)));
        frame(&mut app, Some((menu, false)));
        let (_, target) = frame(&mut app, None);
        let target = target.expect("last tab is in the overflow popup");
        frame(&mut app, Some((target, true)));
        frame(&mut app, Some((target, false)));
        assert_eq!(app.chrome.ribbon_tab, last);
        let (_, active) = frame(&mut app, None);
        let active = active.expect("selected tab is promoted into the visible strip");
        for pressed in [true, false, true, false] {
            frame(&mut app, Some((active, pressed)));
        }
        assert!(app.chrome.ribbon_collapsed);
    }

    #[test]
    fn border_menu_pen_choices_enter_draw_mode_preserve_grid_and_exit_on_escape() {
        use crate::BorderBrush::{Erase, Grid, Outline};
        use egui::{Event, Modifiers, PointerButton, RawInput};

        let _env = crate::test_env::TestEnv::new("ribbon-border-pen");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 480.0));
        let pos = egui::pos2(25.0, 18.0);
        for menu in ["BorderLineMenu", "BorderColorMenu"] {
            for before in [None, Some(Erase), Some(Outline), Some(Grid)] {
                app.clipboard.border_brush = before;
                app.clipboard.border_brush_style = 3;
                app.clipboard.last_border_color = [96, 30, 40];
                let mut close = false;
                for press in [None, Some(true), Some(false)] {
                    let mut events = vec![Event::PointerMoved(pos)];
                    if let Some(pressed) = press {
                        events.push(Event::PointerButton {
                            pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
                        });
                    }
                    let input = RawInput { events, screen_rect: Some(screen), ..Default::default() };
                    let _ = ctx.run(input, |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            draw_menu_nodes(&mut app, ui, menu, &[], 190.0, false, None,
                                &mut None, &mut close, &mut None, &mut false);
                        });
                    });
                }
                assert!(close, "choosing a pen should close {menu}");
                if menu == "BorderLineMenu" {
                    assert_eq!(app.clipboard.border_brush_style, crate::border_lines::STYLES[0].0);
                } else {
                    assert_eq!(app.clipboard.last_border_color, [0; 3]);
                }
                let expected = if before == Some(Grid) { Grid } else { Outline };
                assert!(app.clipboard.border_brush == Some(expected));
                let escape = Event::Key {
                    key: egui::Key::Escape, physical_key: None, pressed: true,
                    repeat: false, modifiers: Modifiers::NONE,
                };
                let input = RawInput { events: vec![escape], screen_rect: Some(screen), ..Default::default() };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
                });
                assert!(app.clipboard.border_brush.is_none());
            }
        }
    }

    #[test]
    fn compact_alignment_group_has_a_bounded_grid() {
        let ribbon = crate::ribbon::load();
        let home = ribbon
            .tabs
            .iter()
            .find(|t| t.label == "开始")
            .expect("Home tab");
        let g = home
            .groups
            .iter()
            .find(|g| g.label == "对齐方式")
            .expect("alignment group");
        let mut leaves = Vec::new();
        compact_leaves(&g.children, &mut leaves);
        let n = leaves.len();
        assert!(n >= 8, "对齐方式应有足够多的命令，实际 {n}");
        let w = g.compact_w;
        assert!((72.0..=210.0).contains(&w), "紧凑组宽度越界: {w}");
    }

    /// 功能区里每个 imageMso 都要有专属图标。
    /// 漏映射时绘制端会退回同一个蓝色网格（`unwrap_or(Icon::Grid)`），
    /// 用户看到的就是「几个功能共用一枚占位图」，这种缺失必须在测试里挡住。
    #[test]
    fn every_ribbon_image_resolves_to_an_icon() {
        let xml = include_str!("../../assets/ribbon/customUI.xml");
        let mut missing = Vec::new();
        for part in xml.split("imageMso=\"").skip(1) {
            let name = part.split('"').next().unwrap_or_default();
            // 加粗/斜体/下划线是文字按钮，本来就没有图形图标
            if matches!(name, "Bold" | "Italic" | "Underline") {
                continue;
            }
            if icon_of(name).is_none() {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "这些 imageMso 没映射图标，会退化成同一个网格占位图：{missing:?}"
        );
    }

    #[test]
    fn ribbon_collapsed_chevrons_and_more_align_with_neighboring_big_buttons() {
        let _env = crate::test_env::TestEnv::new("ribbon-chevron-align");
        // 测试中档屏宽组折叠「组名 ▾」、窄屏「更多 ▾」以及极窄裁切兜底分支，
        // 均须与普通分组的 76px 大按钮（top=y0, bottom=y0+76）像素级对齐。
        for width in [1320.0_f32, 920.0_f32, 420.0_f32] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.chrome.ribbon_tab = 1; // 开始
            let mut out = None;
            for _ in 0..4 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(width, 200.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.horizontal_top(|ui| body(&mut app, ui));
                        });
                    },
                ));
            }
            let out = out.unwrap();
            let nodes = out.platform_output.accesskit_update.unwrap().nodes;
            let bounds_of = |name: &str| {
                nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(name))
                    .and_then(|(_, n)| n.bounds())
            };
            // “条件格式”是 24px 菜单行，“冻结”可能是拆分按钮的主区。用粘贴顶边和真实折叠入口。
            let ref_y0 = bounds_of("粘贴").expect("粘贴大按钮应存在").y0;
            let ref_y1 = ref_y0 + 76.0;
            let label = if width == 1320.0 { "编辑" } else { "更多" };
            let collapsed = bounds_of(label).unwrap_or_else(|| panic!("width={width}: 应出现折叠入口 {label}"));
            assert!(
                (collapsed.y0 - ref_y0).abs() < 0.5 && (collapsed.y1 - ref_y1).abs() < 0.5,
                "width={width}: 折叠按钮 y=({:.2}..{:.2}) 必须与普通组 76px 大按钮 y=({:.2}..{:.2}) 像素级对齐",
                collapsed.y0,
                collapsed.y1,
                ref_y0,
                ref_y1
            );
        }
    }

    #[test]
    fn home_mid_tier_labels_and_data_tab_groups_fit_without_premature_collapse() {
        let _env = crate::test_env::TestEnv::new("ribbon-mid-tier-layout");
        // 1) Home Tab 在 1440px 中档宽度下保留「条件格式」与「单元格样式」，不再出现重复「样式」
        {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.chrome.ribbon_tab = 1;
            let mut out = None;
            for _ in 0..4 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(1440.0, 200.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.horizontal_top(|ui| body(&mut app, ui));
                        });
                    },
                ));
            }
            let texts: Vec<String> = out
                .unwrap()
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect();
            assert!(texts.iter().any(|t| t == "条件格式"), "中档屏宽应显示完整「条件格式」: {texts:?}");
            assert!(texts.iter().any(|t| t == "单元格样式"), "中档屏宽应显示「单元格样式」而非重复「样式」: {texts:?}");
            assert_eq!(
                texts.iter().filter(|t| t.as_str() == "样式").count(),
                1,
                "「样式」只应作为底部分组标题出现一次"
            );
        }

        // 2) Data Tab 在 1440px 与 1600px 下「数据工具」保持展开不退化成单折叠箭头
        for width in [1440.0_f32, 1600.0_f32] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.chrome.ribbon_tab = 5; // 数据
            let mut out = None;
            for _ in 0..4 {
                out = Some(ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(width, 200.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.horizontal_top(|ui| body(&mut app, ui));
                        });
                    },
                ));
            }
            let texts: Vec<String> = out
                .unwrap()
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                    _ => None,
                })
                .collect();
            for expected in ["导入 CSV/TSV", "删除重复项", "数据验证", "智能填充", "多表重组", "工作表管理", "清洗与整理", "转换与脱敏"] {
                assert!(
                    texts.iter().any(|t| t == expected),
                    "width={width} 下数据页签应展开显示「{expected}」，实际：{texts:?}"
                );
            }
        }
    }

    #[test]
    fn data_tab_wps_batch_menus_fit_cleanly_in_zh_and_en() {
        let _env = crate::test_env::TestEnv::new("ribbon-wps-zh-en");
        let orig_lang = crate::i18n::current_lang();
        let ribbon = crate::ribbon::load();
        // Verify each of the 4 reorganized menus stays compact (<= 9 actions) and preserves all commands.
        let mut counts = std::collections::BTreeMap::new();
        for id in ["WpsDataMenu", "WpsSheetMenu", "WpsCleanMenu", "WpsFinanceMenu"] {
            let m = ribbon.find_menu(id).unwrap_or_else(|| panic!("missing menu {id}"));
            let btns = m.items.iter().filter(|n| matches!(n, crate::ribbon::MenuNode::Button(_) | crate::ribbon::MenuNode::Toggle(_))).count();
            assert!(btns <= 9, "menu {id} should stay compact (<=9 buttons), got {btns}");
            counts.insert(id, btns);
        }
        assert_eq!(counts["WpsDataMenu"], 7);
        assert_eq!(counts["WpsSheetMenu"], 4);
        assert_eq!(counts["WpsCleanMenu"], 9);
        assert_eq!(counts["WpsFinanceMenu"], 6);

        for lang in [crate::i18n::AppLang::ZhCn, crate::i18n::AppLang::EnUs] {
            let mut probe = RibbonProbe::new(1440.0, false);
            crate::install_fonts(&probe.ctx);
            probe.app.app.prefs.lang = lang as u8;
            crate::i18n::sync_current_lang(lang);
            probe.app.chrome.ribbon_tab = 5; // TabData
            let labels: [&str; 4] = match lang {
                crate::i18n::AppLang::EnUs => [
                    "Tables &\nReshape",
                    "Sheet Tools",
                    "Clean & Prep",
                    "Convert & Mask",
                ],
                _ => ["多表与重组", "工作表管理", "清洗与整理", "转换与脱敏"],
            };
            let group_btn = match lang {
                crate::i18n::AppLang::EnUs => "Batch Tools",
                _ => "批处理工具",
            };
            for width in [1920.0_f32, 1440.0, 1366.0, 1280.0, 1246.0] {
                probe.width = width;
                let out = probe.settled();
                // Every rendered text glyph inside TabData must be unelided and inside screen width.
                for s in &out.shapes {
                    if let egui::Shape::Text(t) = &s.shape {
                        let rect = Rect::from_min_size(t.pos, t.galley.size());
                        assert!(
                            !t.galley.elided && rect.right() <= width + 1.0,
                            "lang={lang:?} width={width} text {:?} clipped/elided: {rect:?}",
                            t.galley.text()
                        );
                    }
                }
                let unfolded_expected =
                    width >= 1920.0 || lang != crate::i18n::AppLang::EnUs;
                if unfolded_expected {
                    for name in labels {
                        let r = probe.bounds(name);
                        assert!(
                            r.right() <= width + 1.0 && r.height() >= 22.0,
                            "lang={lang:?} width={width} menu {name:?} out of bounds: {r:?}"
                        );
                    }
                    if lang != crate::i18n::AppLang::EnUs {
                        // Even at real 1280x800 inner ribbon width (avail ~= 1222), GroupWhatIf also stays unfolded.
                        for whatif in ["规划求解", "单变量求解", "模拟运算表", "方案管理器"] {
                            let r = probe.bounds(whatif);
                            assert!(
                                r.right() <= width + 1.0 && r.height() >= 22.0,
                                "width={width} GroupWhatIf {whatif:?} collapsed/clipped: {r:?}"
                            );
                        }
                    }
                } else {
                    // At narrower widths where GroupWpsData folds to keep GroupWhatIf visible,
                    // opening the folded group reveals all 4 menus unclipped inside the viewport.
                    probe.click(group_btn);
                    for name in labels {
                        let r = probe.bounds(name);
                        assert!(
                            r.right() <= width + 1.0 && r.height() >= 22.0,
                            "lang={lang:?} width={width} folded menu {name:?} out of bounds: {r:?}"
                        );
                    }
                    // Dismiss folded group popup before next width iteration.
                    probe.ctx.memory_mut(|m| m.close_popup());
                    let _ = probe.settled();
                }
            }
            // Open each of the 4 menus at 1920px and confirm key Tier 1 entries appear inside popup.
            probe.width = 1920.0;
            let _ = probe.settled();
            let checks: [(&str, &str, &str); 4] = match lang {
                crate::i18n::AppLang::EnUs => [
                    ("Tables &\nReshape", "WpsDataMenu", "Merge Sheets…"),
                    ("Sheet Tools", "WpsSheetMenu", "Manage Worksheets…"),
                    ("Clean & Prep", "WpsCleanMenu", "Fill Blanks & Rows…"),
                    ("Convert & Mask", "WpsFinanceMenu", "Mask Phone Numbers"),
                ],
                _ => [
                    ("多表与重组", "WpsDataMenu", "合并多表…"),
                    ("工作表管理", "WpsSheetMenu", "批量管理工作表…"),
                    ("清洗与整理", "WpsCleanMenu", "行列与空值处理…"),
                    ("转换与脱敏", "WpsFinanceMenu", "手机号脱敏"),
                ],
            };
            for (trigger, menu_id, item_label) in checks {
                probe.click(trigger);
                assert!(
                    matches!(&probe.app.chrome.ribbon_popup, Some(Popup {
                        kind: PopupKind::Menu(m), ..
                    }) if m.ctl.id == menu_id),
                    "lang={lang:?} trigger={trigger:?} did not open {menu_id}"
                );
                let r = probe.bounds(item_label);
                assert!(r.height() >= 18.0, "lang={lang:?} missing {item_label:?}");
                probe.app.chrome.ribbon_popup = None;
            }
        }
        crate::i18n::sync_current_lang(orig_lang);
    }

    #[test]
    fn tier3_ribbon_entries_fit_cleanly_at_1246px_in_zh_and_en() {
        let _env = crate::test_env::TestEnv::new("ribbon-tier3-zh-en");
        let orig_lang = crate::i18n::current_lang();
        let ribbon = crate::ribbon::load();

        // Confirm all new Tier 3 menu items exist in customUI.xml.
        let import_menu = ribbon
            .find_menu("ImportExternalMenu")
            .expect("missing ImportExternalMenu");
        let import_ids: Vec<&str> = import_menu
            .items
            .iter()
            .filter_map(|n| match n {
                crate::ribbon::MenuNode::Button(b) => Some(b.id.as_str()),
                _ => None,
            })
            .collect();
        assert!(import_ids.contains(&"PdfImport"), "missing PdfImport in ImportExternalMenu");
        assert!(
            import_ids.contains(&"ImageToTable"),
            "missing ImageToTable in ImportExternalMenu"
        );

        let borders_menu = ribbon.find_menu("BordersMenu").expect("missing BordersMenu");
        assert!(
            borders_menu.items.iter().any(|n| matches!(
                n,
                crate::ribbon::MenuNode::Button(b) if b.id == "DiagonalHeader"
            )),
            "missing DiagonalHeader in BordersMenu"
        );

        for lang in [crate::i18n::AppLang::ZhCn, crate::i18n::AppLang::EnUs] {
            let mut probe = RibbonProbe::new(1440.0, false);
            crate::install_fonts(&probe.ctx);
            probe.app.app.prefs.lang = lang as u8;
            crate::i18n::sync_current_lang(lang);

            // Check TabData (5), TabReview (6), TabView (7) across standard & narrow widths.
            for tab_idx in [5usize, 6, 7] {
                probe.app.chrome.ribbon_tab = tab_idx;
                for width in [1920.0_f32, 1440.0, 1366.0, 1280.0, 1246.0] {
                    probe.width = width;
                    let out = probe.settled();
                    for s in &out.shapes {
                        if let egui::Shape::Text(t) = &s.shape {
                            let rect = Rect::from_min_size(t.pos, t.galley.size());
                            assert!(
                                !t.galley.elided && rect.right() <= width + 1.0,
                                "tab={tab_idx} lang={lang:?} width={width} text {:?} clipped/elided: {rect:?}",
                                t.galley.text()
                            );
                        }
                    }
                }
            }

            // Confirm Tier 3 & vertical-box labels stay visible on TabReview and TabView
            // even at real 1280x800 inner width (probe.width = 1246.0).
            probe.width = 1246.0;
            probe.app.chrome.ribbon_tab = 6; // TabReview
            let _ = probe.settled();
            let (tr_label, st_label, fs_label) = match lang {
                crate::i18n::AppLang::EnUs => ("AI Translate…", "Simp → Trad", "Modify\nPassword"),
                _ => ("AI 翻译…", "简转繁", "修改密码"),
            };
            assert!(probe.bounds(tr_label).height() >= 16.0);
            assert!(probe.bounds(st_label).height() >= 16.0);
            if lang != crate::i18n::AppLang::EnUs {
                assert!(probe.bounds(fs_label).height() >= 16.0);
            } else {
                // At 1246–1280px English TabReview keeps GroupProofing/Comments labels unfolded and
                // compacts GroupProtect cleanly; at 1366px GroupProtect also renders full-size.
                probe.width = 1366.0;
                let _ = probe.settled();
                assert!(probe.bounds(fs_label).height() >= 16.0);
                probe.width = 1246.0;
            }

            probe.app.chrome.ribbon_tab = 7; // TabView
            let _ = probe.settled();
            let (wm_label, gl_label, fb_label) = match lang {
                crate::i18n::AppLang::EnUs => ("Watermark", "Gridlines", "Formula Bar"),
                _ => ("编辑区水印", "网格线", "编辑栏"),
            };
            assert!(probe.bounds(wm_label).height() >= 16.0);
            assert!(probe.bounds(gl_label).height() >= 16.0);
            assert!(probe.bounds(fb_label).height() >= 16.0);
        }
        crate::i18n::sync_current_lang(orig_lang);
    }

    #[test]
    fn ribbon_active_tab_indicator_slides_smoothly_and_snaps_in_high_contrast() {
        let _env = crate::test_env::TestEnv::new("ribbon-sliding-indicator");
        let orig = crate::theme::current_theme();
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
        let pal = crate::theme::palette();

        let run_bar = |app: &mut SheetApp, time: f64| -> Option<Rect> {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 100.0))),
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal(|ui| tabs(app, ui));
                    });
                },
            );
            out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Rect(r)
                    if r.fill == pal.accent && r.rect.width() >= 12.0 && (r.rect.height() - 2.0).abs() < 0.25 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
        };

        app.chrome.ribbon_tab = 1;
        let bar_home = run_bar(&mut app, 1.0).expect("home tab indicator");
        // Switch to tab 5 (Data) — indicator starts gliding smoothly, then converges
        app.chrome.ribbon_tab = 5;
        let bar_mid = run_bar(&mut app, 1.016).expect("mid-slide indicator");
        let mut bar_final = bar_mid;
        for step in 2..=35 {
            bar_final = run_bar(&mut app, 1.0 + step as f64 * 0.016).expect("sliding indicator");
        }
        assert!(
            bar_mid.center().x > bar_home.center().x && bar_mid.center().x < bar_final.center().x,
            "indicator should glide smoothly between tabs: home={:?}, mid={:?}, final={:?}",
            bar_home.center().x,
            bar_mid.center().x,
            bar_final.center().x
        );

        // In HighContrast no decorative bottom accent bar is drawn
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::HighContrast);
        app.chrome.ribbon_tab = 2;
        assert!(run_bar(&mut app, 3.0).is_none());

        crate::theme::apply_app_theme(&ctx, orig);
    }

    #[test]
    fn all_six_contextual_tab_sets_render_top_accent_bars() {
        let _env = crate::test_env::TestEnv::new("ribbon-all-6-ctx-bars");
        let orig = crate::theme::current_theme();
        let ctx = egui::Context::default();

        let count_top_bars = |app: &mut SheetApp| -> usize {
            let pal = crate::theme::palette();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 100.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal(|ui| tabs(app, ui));
                    });
                },
            );
            out.shapes
                .iter()
                .filter(|s| {
                    matches!(
                        &s.shape,
                        egui::Shape::Rect(r)
                            if r.fill == pal.accent
                                && r.rect.width() >= 14.0
                                && (r.rect.height() - 2.5).abs() < 0.15
                    )
                })
                .count()
        };

        // 1) TableTools (100)
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 2, 1),
            columns: vec!["A".into(), "B".into()],
            column_ids: vec![1, 2],
            header_row: true,
            ..Default::default()
        });

        // 2) SparklineTools (102)
        let mut app_spark = SheetApp::new_with_context(&ctx, None);
        app_spark.wb.sheet_mut(0).sparklines.push(sheetcore::sparkline::Sparkline {
            r: 0,
            c: 0,
            rect: (0, 1, 0, 3),
            kind: sheetcore::sparkline::SparkKind::Line,
            ..Default::default()
        });

        // 3) ChartTools (101)
        let mut app_chart = SheetApp::new_with_context(&ctx, None);
        app_chart.wb.sheet_mut(0).charts.push(sheetcore::charts::Chart::default());
        app_chart.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));

        // 4) DrawingTools (105)
        let mut app_shape = SheetApp::new_with_context(&ctx, None);
        app_shape.tb_create_kind(10.0, 10.0, 80.0, 40.0, sheetcore::textbox::ShapeKind::Rect);

        // 5) PivotAnalyze (103) + PivotDesign (104)
        let mut app_piv = SheetApp::new_with_context(&ctx, None);
        app_piv.seed_pivot_demo_data();
        app_piv.open_pivot_create_wizard(None);
        let mut wiz = app_piv.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = false;
        wiz.selected_preset = Some(0);
        app_piv.create_pivot_from_wizard(wiz);
        let prect = app_piv.wb.pivots[0].rect;
        app_piv.sel = (prect.0 + 1, prect.1);
        app_piv.sel_end = app_piv.sel;

        for theme in [crate::theme::AppTheme::Light, crate::theme::AppTheme::HighContrast] {
            crate::theme::apply_app_theme(&ctx, theme);
            assert_eq!(count_top_bars(&mut app), 1, "{theme:?}: TableTools (100) must render top accent bar");
            assert_eq!(count_top_bars(&mut app_spark), 1, "{theme:?}: SparklineTools (102) must render top accent bar");
            assert_eq!(count_top_bars(&mut app_chart), 1, "{theme:?}: ChartTools (101) must render top accent bar");
            assert_eq!(count_top_bars(&mut app_shape), 1, "{theme:?}: DrawingTools (105) must render top accent bar");
            assert_eq!(
                count_top_bars(&mut app_piv),
                1,
                "{theme:?}: PivotAnalyze+Design (103/104) must render unified top accent bar"
            );
        }

        crate::theme::apply_app_theme(&ctx, orig);
    }

    #[test]
    fn compact_ribbon_bar_renders_38px_and_executes_key_commands() {
        let _env = crate::test_env::TestEnv::new("compact-ribbon-bar");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        let mut bar_h = 0.0;

        for width in [1280.0_f32, 640.0_f32] {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 120.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let resp = ui.vertical(|ui| draw_compact_ribbon_bar(&mut *app, ui)).response;
                        bar_h = resp.rect.height();
                    });
                },
            );
            assert!(
                (bar_h - ui_kit::COMPACT_RIBBON_H).abs() <= 1.0,
                "width={width}: compact ribbon height should be ~38px, got {bar_h}"
            );
            if width >= 1200.0 {
                let nodes = out.platform_output.accesskit_update.unwrap().nodes;
                for expected in ["加粗", "筛选", "AI", "冻结窗格"] {
                    assert!(
                        nodes.iter().any(|(_, n)| n.label().is_some_and(|l| l.contains(expected))),
                        "wide compact ribbon must expose {expected}"
                    );
                }
            }
        }

        // 受保护工作表下，窄视口溢出菜单必须沿用 compact_ctl_state(...).enabled（例如合并后居中置灰不可点，冻结/AI 保持可用）
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        let narrow = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(360.0, 320.0));
        let run_narrow = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(narrow),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_compact_ribbon_bar(app, ui);
                    });
                },
            )
        };
        let out = run_narrow(&mut app, vec![]);
        let more_pos = out
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .find_map(|(_, n)| {
                (n.label() == Some("更多精简工具")).then(|| {
                    let b = n.bounds().unwrap();
                    egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
                })
            })
            .expect("narrow compact ribbon should expose overflow button");
        for pressed in [true, false] {
            run_narrow(
                &mut app,
                vec![
                    egui::Event::PointerMoved(more_pos),
                    egui::Event::PointerButton {
                        pos: more_pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let popup_out = run_narrow(&mut app, vec![]);
        let popup_nodes = popup_out.platform_output.accesskit_update.unwrap().nodes;
        let merge_node = &popup_nodes
            .iter()
            .find(|(_, n)| n.label() == Some("合并后居中"))
            .expect("overflow popup should render Merge & Center")
            .1;
        assert!(
            merge_node.is_disabled(),
            "protected sheet must disable Merge & Center inside compact ribbon overflow popup"
        );
        let freeze_node = &popup_nodes
            .iter()
            .find(|(_, n)| n.label() == Some("冻结窗格"))
            .expect("overflow popup should render Freeze Panes")
            .1;
        assert!(
            !freeze_node.is_disabled(),
            "Freeze Panes should remain enabled in compact ribbon overflow popup"
        );
    }

    #[test]
    fn home_sort_filter_split_and_menu_show_active_state_and_tooltips() {
        let _env = crate::test_env::TestEnv::new("ribbon-sortfilter-active-state");
        let orig = crate::theme::current_theme();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.chrome.ribbon_tab = 1; // 开始
        {
            let sh = app.wb.sheet_mut(0);
            for (r, row) in [
                ["名称", "部门", "城市", "金额"],
                ["张三", "财务", "北京", "100"],
                ["李四", "研发", "上海", "200"],
                ["王五", "财务", "深圳", "300"],
            ]
            .into_iter()
            .enumerate()
            {
                for (c, val) in row.into_iter().enumerate() {
                    sh.set(
                        r as u32,
                        c as u32,
                        sheetcore::model::Cell {
                            value: sheetcore::model::Value::Text(val.into()),
                            formula: None,
                        },
                    );
                }
            }
        }

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1680.0, 420.0));
        let now = std::cell::Cell::new(1.0_f64);
        let run_ribbon_dt = |app: &mut SheetApp, dt: f64, events: Vec<egui::Event>| {
            let t = now.get() + dt;
            now.set(t);
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal_top(|ui| body(app, ui));
                    });
                },
            )
        };
        let run_ribbon = |app: &mut SheetApp, events: Vec<egui::Event>| {
            run_ribbon_dt(app, 0.2, events)
        };
        fn push_texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => {
                    for child in v {
                        push_texts(child, out);
                    }
                }
                _ => {}
            }
        }
        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            let mut out = Vec::new();
            for s in shapes {
                push_texts(&s.shape, &mut out);
            }
            out
        };
        let hover_ribbon = |app: &mut SheetApp, pos: egui::Pos2| {
            // 模拟真实鼠标滑入（3 帧共 60ms，使 egui pos_history 记录移动并刷新 last_move_time），
            // 再静止超过 tooltip_delay（0.5s）触发真实悬停提示。
            for dx in [6.0_f32, 3.0, 0.0] {
                let _ = run_ribbon_dt(
                    app,
                    0.02,
                    vec![egui::Event::PointerMoved(egui::pos2(pos.x - dx, pos.y))],
                );
            }
            let _ = run_ribbon_dt(app, 0.25, vec![]);
            let _ = run_ribbon_dt(app, 0.25, vec![]);
            run_ribbon_dt(app, 0.25, vec![])
        };
        let find_node = |out: &egui::FullOutput, label: &str| {
            out.platform_output
                .accesskit_update
                .as_ref()
                .expect("accesskit update")
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .map(|(_, n)| n.clone())
        };
        let rect_from_node = |n: &egui::accesskit::Node| {
            let b = n.bounds().expect("node bounds");
            Rect::from_min_max(
                egui::pos2(b.x0 as f32, b.y0 as f32),
                egui::pos2(b.x1 as f32, b.y1 as f32),
            )
        };
        let has_fill_in = |out: &egui::FullOutput, area: Rect, fill: Color32| {
            out.shapes.iter().any(|s| {
                matches!(
                    &s.shape,
                    egui::Shape::Rect(r)
                        if r.fill == fill
                            && r.rect.intersects(area)
                            && r.rect.width() >= 2.0
                            && r.rect.height() >= 8.0
                )
            })
        };
        let has_stroke_in = |out: &egui::FullOutput, area: Rect, stroke_col: Color32| {
            out.shapes.iter().any(|s| {
                matches!(
                    &s.shape,
                    egui::Shape::Rect(r)
                        if r.stroke.color == stroke_col
                            && r.stroke.width > 0.0
                            && r.rect.intersects(area)
                )
            })
        };

        // 1. 未开筛选：主按钮不高亮、toggled=False、悬停主区/箭头分别显示对应提示
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
        let pal_light = crate::theme::palette();
        let out = run_ribbon(&mut app, vec![]);
        let sf_node = find_node(&out, "排序和筛选").expect("Home Sort & Filter main button");
        let sf_arrow = find_node(&out, "排序和筛选 选项").expect("Home Sort & Filter arrow button");
        assert_eq!(sf_node.toggled(), Some(egui::accesskit::Toggled::False));
        assert_eq!(sf_node.description(), Some("切换所选区域的筛选器"));
        let sf_rect = rect_from_node(&sf_node);
        let arrow_rect = rect_from_node(&sf_arrow);
        assert!(
            !has_fill_in(&out, sf_rect, pal_light.accent_tint),
            "inactive Sort & Filter button must not paint active tint"
        );

        let hover_off = hover_ribbon(&mut app, sf_rect.center());
        let texts = collect_texts(&hover_off.shapes);
        assert!(
            texts.iter().any(|t| t.contains("切换所选区域的筛选器")),
            "hovering inactive Sort & Filter main area should show default tip, got: {texts:?}"
        );

        let hover_arrow = hover_ribbon(&mut app, arrow_rect.center());
        let arrow_texts = collect_texts(&hover_arrow.shapes);
        assert!(
            arrow_texts.iter().any(|t| t.contains("排序和筛选 选项")),
            "hovering dropdown arrow should show options tip, got: {arrow_texts:?}"
        );
        assert!(
            !arrow_texts.iter().any(|t| t.contains("切换所选区域的筛选器")),
            "hovering dropdown arrow must not duplicate main button tip, got: {arrow_texts:?}"
        );

        // 2. 选中整行启用筛选，再框选其中若干单元格 B1:C1（用户反馈场景）
        app.sel = (0, 0);
        app.sel_end = (0, sheetcore::sync::MAX_COLS - 1);
        app.start_filter();
        assert_eq!(app.wb.sheet(0).filter.as_ref().map(|f| f.range), Some((0, 0, 3, 3)));
        app.sel = (0, 1);
        app.sel_end = (0, 2);

        for theme in [crate::theme::AppTheme::Light, crate::theme::AppTheme::HighContrast] {
            crate::theme::apply_app_theme(&ctx, theme);
            let pal = crate::theme::palette();
            let _ = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
            let active_out = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
            let sf_on = find_node(&active_out, "排序和筛选").expect("active Sort & Filter button");
            assert_eq!(sf_on.toggled(), Some(egui::accesskit::Toggled::True), "{theme:?}");
            assert_eq!(
                sf_on.description(),
                Some("筛选已启用：再点一次取消"),
                "{theme:?}"
            );
            let sf_on_rect = rect_from_node(&sf_on);
            assert!(
                has_fill_in(&active_out, sf_on_rect, pal.accent_tint),
                "{theme:?}: active Sort & Filter main button must paint accent_tint highlight"
            );
            assert!(
                has_stroke_in(&active_out, sf_on_rect, pal.accent_border()),
                "{theme:?}: active Sort & Filter split button must paint accent_border outline"
            );
        }

        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
        let hover_on = hover_ribbon(&mut app, sf_rect.center());
        let on_texts = collect_texts(&hover_on.shapes);
        assert!(
            on_texts.iter().any(|t| t.contains("筛选已启用：再点一次取消")),
            "hovering active Sort & Filter main button must show cancel tip, got: {on_texts:?}"
        );

        // 3. 点开下拉菜单，验证「筛选」菜单项的高亮选中态 + 悬停提示
        for pressed in [true, false] {
            run_ribbon(
                &mut app,
                vec![
                    egui::Event::PointerMoved(arrow_rect.center()),
                    egui::Event::PointerButton {
                        pos: arrow_rect.center(),
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let menu_out = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        let item_on = find_node(&menu_out, "筛选").expect("SortFilterMenu Filter item");
        assert_eq!(item_on.toggled(), Some(egui::accesskit::Toggled::True));
        assert_eq!(item_on.description(), Some("筛选已启用：再点一次取消"));
        let item_rect = rect_from_node(&item_on);
        assert!(
            has_fill_in(&menu_out, item_rect, pal_light.accent_tint),
            "active dropdown Filter item must paint accent_tint highlight"
        );
        assert!(
            has_fill_in(&menu_out, item_rect, pal_light.accent),
            "active dropdown Filter item must paint left accent indicator bar"
        );
        assert!(
            has_stroke_in(&menu_out, item_rect, pal_light.accent_border()),
            "active dropdown Filter item must paint accent_border stroke"
        );

        let menu_hover_on = hover_ribbon(&mut app, item_rect.center());
        let menu_on_texts = collect_texts(&menu_hover_on.shapes);
        assert!(
            menu_on_texts.iter().any(|t| t.contains("筛选已启用：再点一次取消")),
            "hovering active dropdown Filter item must show cancel tip, got: {menu_on_texts:?}"
        );

        // 4. 点击下拉菜单「筛选」关闭整行筛选，再检查关闭后的未选中态与默认提示
        for pressed in [true, false] {
            run_ribbon(
                &mut app,
                vec![
                    egui::Event::PointerMoved(item_rect.center()),
                    egui::Event::PointerButton {
                        pos: item_rect.center(),
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(
            app.wb.sheet(0).filter.is_none(),
            "clicking active Filter menu item should disable existing AutoFilter"
        );
        let _ = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        let after_off = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        let sf_off = find_node(&after_off, "排序和筛选").expect("Sort & Filter after disable");
        assert_eq!(sf_off.toggled(), Some(egui::accesskit::Toggled::False));
        assert!(
            !has_fill_in(&after_off, rect_from_node(&sf_off), pal_light.accent_tint),
            "Sort & Filter button must clear active highlight after disable"
        );

        // 重新打开菜单确认未激活时「筛选」为 False 且悬停提示为「按当前区域启用筛选」
        for pressed in [true, false] {
            run_ribbon(
                &mut app,
                vec![
                    egui::Event::PointerMoved(arrow_rect.center()),
                    egui::Event::PointerButton {
                        pos: arrow_rect.center(),
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let menu_off = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        let item_off = find_node(&menu_off, "筛选").expect("SortFilterMenu Filter item when off");
        assert_eq!(item_off.toggled(), Some(egui::accesskit::Toggled::False));
        assert_eq!(item_off.description(), Some("按当前区域启用筛选"));
        let item_off_rect = rect_from_node(&item_off);
        let menu_hover_off = hover_ribbon(&mut app, item_off_rect.center());
        let menu_off_texts = collect_texts(&menu_hover_off.shapes);
        assert!(
            menu_off_texts.iter().any(|t| t.contains("按当前区域启用筛选")),
            "hovering inactive dropdown Filter item should show enable tip, got: {menu_off_texts:?}"
        );

        // 5. 保持 B1:C1 选中再次点击「筛选」：仅给 B1:C4 启用筛选，主按钮与精简工具栏均反映已启用提示
        for pressed in [true, false] {
            run_ribbon(
                &mut app,
                vec![
                    egui::Event::PointerMoved(item_off_rect.center()),
                    egui::Event::PointerButton {
                        pos: item_off_rect.center(),
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(app.wb.sheet(0).filter.as_ref().map(|f| f.range), Some((0, 1, 3, 2)));
        let reenabled = run_ribbon(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        assert_eq!(
            find_node(&reenabled, "排序和筛选").unwrap().toggled(),
            Some(egui::accesskit::Toggled::True)
        );

        // 精简功能区中的筛选按钮也应展示动态「筛选已启用：再点一次取消」悬停提示
        let run_compact_dt = |app: &mut SheetApp, dt: f64, events: Vec<egui::Event>| {
            let t = now.get() + dt;
            now.set(t);
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 120.0))),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_compact_ribbon_bar(&mut *app, ui);
                    });
                },
            )
        };
        let compact_out = run_compact_dt(&mut app, 0.2, vec![]);
        let compact_filter = find_node(&compact_out, "筛选 (Ctrl+Shift+L)")
            .expect("compact ribbon Filter button");
        assert_eq!(compact_filter.toggled(), Some(egui::accesskit::Toggled::True));
        assert_eq!(compact_filter.description(), Some("筛选已启用：再点一次取消"));
        let compact_rect = rect_from_node(&compact_filter);
        for dx in [6.0_f32, 3.0, 0.0] {
            let _ = run_compact_dt(
                &mut app,
                0.02,
                vec![egui::Event::PointerMoved(egui::pos2(
                    compact_rect.center().x - dx,
                    compact_rect.center().y,
                ))],
            );
        }
        let _ = run_compact_dt(&mut app, 0.25, vec![]);
        let _ = run_compact_dt(&mut app, 0.25, vec![]);
        let compact_hover = run_compact_dt(&mut app, 0.25, vec![]);
        let compact_texts = collect_texts(&compact_hover.shapes);
        assert!(
            compact_texts.iter().any(|t| t.contains("筛选已启用：再点一次取消")),
            "hovering active compact ribbon Filter button must show cancel tip, got: {compact_texts:?}"
        );

        crate::theme::apply_app_theme(&ctx, orig);
    }
}
