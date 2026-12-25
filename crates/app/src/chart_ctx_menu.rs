//! 图表右键上下文菜单、顶部悬浮迷你样式工具条与本机图表样式模板库。
//!
//! 设计目标（对标并超越 WPS 图表右键体验）：
//! - 顶部独立悬浮迷你工具条：`样式 ▾` / `填充 ▾` / `轮廓 ▾` / `尺寸 ▾`，实时显示当前卡片底色与边框色条；
//! - 主菜单顶部 4 图标快捷条：复制 / 剪切 / 粘贴 / 原位复刻；
//! - 零假按钮原则：严格查询 `ChartLabelCapabilities`、`is_chartex` 与工作表保护权限，不暴露无效果灰置空壳；
//! - 完整支持二级飞出子菜单：22 种图表类型一键直切、实时图表元素开关、字号与标题、高清 PNG 2×/3× 与 SVG 导出、
//!   跨工作表原子移动、排列与自由尺寸/贴合单元格控制、以及本机图表样式模板保存与一键套用。

use crate::chart_ui::{
    CHART_ASPECT_PRESETS, CHART_CATEGORIES, ChartSizeUnit, chart_category_label, chart_kind_label,
    chart_theme_label, format_chart_ratio_label,
};
use crate::i18n::{is_en, pick};
use crate::{chart_view, theme, ui_icons, ui_kit};
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::chart_engine::chart_label_capabilities;
use sheetcore::charts::{
    Chart, ChartKind, ChartPlacement, ChartStyleOpts, ChartThemeId, LabelOpts,
};
use std::path::PathBuf;

/// 精选图表卡片背景填充色板（覆盖浅色汇报纸面、柔和财务卡片与深色大屏卡片）。
pub(crate) const CHART_FILL_SWATCHES: &[([u8; 3], &str, &str)] = &[
    ([255, 255, 255], "纯白", "White"),
    ([248, 250, 252], "云雾灰", "Cloud Slate"),
    ([252, 250, 245], "暖象牙", "Warm Ivory"),
    ([240, 247, 255], "晴空浅蓝", "Sky Tint"),
    ([240, 253, 244], "薄荷浅绿", "Mint Mist"),
    ([255, 247, 237], "暖杏浅橙", "Warm Sand"),
    ([254, 242, 242], "柔雾浅红", "Rose Mist"),
    ([245, 243, 255], "淡雅熏紫", "Lavender Tint"),
    ([30, 41, 59], "深岩灰", "Dark Slate"),
    ([15, 23, 42], "午夜深蓝", "Deep Navy"),
    ([24, 24, 27], "曜石黑", "Obsidian"),
    ([17, 42, 36], "深森绿", "Forest Dark"),
];

/// 精选图表外框轮廓色板。
pub(crate) const CHART_BORDER_SWATCHES: &[([u8; 3], &str, &str)] = &[
    ([203, 213, 225], "浅灰边框", "Soft Gray"),
    ([148, 163, 184], "中性石板灰", "Slate Gray"),
    ([71, 85, 105], "深石板灰", "Dark Slate"),
    ([15, 23, 42], "墨黑", "Ink Black"),
    ([37, 99, 235], "商务蓝", "Business Blue"),
    ([14, 165, 233], "天青蓝", "Sky Blue"),
    ([16, 185, 129], "翡翠绿", "Emerald"),
    ([245, 158, 11], "琥珀橙", "Amber"),
    ([239, 68, 68], "警示红", "Crimson"),
    ([139, 92, 246], "靛紫", "Violet"),
    ([236, 72, 153], "玫红", "Rose"),
    ([180, 142, 82], "香槟金", "Champagne Gold"),
];

/// 卡片轮廓线宽预设（pt）。
pub(crate) const CHART_BORDER_WIDTHS_PT: &[(f32, &str, &str)] = &[
    (0.75, "细 0.75pt", "Thin 0.75pt"),
    (1.5, "标准 1.5pt", "Medium 1.5pt"),
    (2.25, "粗 2.25pt", "Thick 2.25pt"),
    (3.0, "特粗 3pt", "Heavy 3pt"),
];

/// 图表整体字号缩放档位（百分比）。
pub(crate) const CHART_FONT_SCALE_PRESETS: &[(u16, &str, &str)] = &[
    (85, "紧凑字号 (85%)", "Compact (85%)"),
    (100, "标准字号 (100%)", "Standard (100%)"),
    (115, "演示字号 (115%)", "Presentation (115%)"),
    (130, "大屏字号 (130%)", "Large Display (130%)"),
];

const MAX_CHART_TEMPLATES: usize = 32;

/// 顶部迷你工具条当前展开的面板。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ChartMiniTab {
    Style,
    Fill,
    Outline,
    Size,
}

/// 主菜单当前展开的飞出子菜单。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ChartCtxSubmenu {
    ChangeType,
    Elements,
    Typography,
    ExportImage,
    Templates,
    MoveSheet,
    Arrange,
}

/// 图表右键菜单交互会话态（挂在 `GridInteractionState`，焦点切换与切文档时自动清理）。
#[derive(Clone, Debug)]
pub(crate) struct ChartCtxMenuState {
    pub chart_idx: usize,
    pub chart_uid: u64,
    pub pos: Pos2,
    pub opened_pass: u64,
    pub mini_tab: Option<ChartMiniTab>,
    pub submenu: Option<ChartCtxSubmenu>,
    pub submenu_row_y: f32,
}

impl ChartCtxMenuState {
    pub(crate) fn open(chart_idx: usize, chart_uid: u64, pos: Pos2, opened_pass: u64) -> Self {
        Self {
            chart_idx,
            chart_uid,
            pos,
            opened_pass,
            mini_tab: None,
            submenu: None,
            submenu_row_y: pos.y,
        }
    }
}

/// 另存图表模板弹窗草稿态。
#[derive(Clone, Debug)]
pub(crate) struct ChartTemplateSaveModal {
    pub chart_idx: usize,
    pub chart_uid: u64,
    pub name: String,
    pub include_size: bool,
    pub error: Option<String>,
}

/// 可持久化的本机图表样式模板（仅存视觉样式与可选尺寸偏好，不含业务数据/单元格路径）。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChartTemplate {
    pub name: String,
    pub style: ChartStyleOpts,
    pub legend: bool,
    pub legend_pos: String,
    pub show_labels: bool,
    pub label_opts: LabelOpts,
    #[serde(default)]
    pub highlight_extrema: bool,
    #[serde(default)]
    pub show_growth_badge: bool,
    #[serde(default)]
    pub show_summary_bar: bool,
    #[serde(default)]
    pub placement_free: Option<bool>,
    #[serde(default)]
    pub width_emu: Option<i64>,
    #[serde(default)]
    pub height_emu: Option<i64>,
    #[serde(default)]
    pub lock_aspect: Option<bool>,
}

impl ChartTemplate {
    pub(crate) fn from_chart(name: String, ch: &Chart, include_size: bool) -> Self {
        let (placement_free, width_emu, height_emu, lock_aspect) = if include_size {
            match ch.placement {
                ChartPlacement::FreeSize {
                    width_emu,
                    height_emu,
                    ..
                } => (Some(true), Some(width_emu), Some(height_emu), Some(ch.lock_aspect)),
                ChartPlacement::CellFit => (Some(false), None, None, Some(ch.lock_aspect)),
            }
        } else {
            (None, None, None, None)
        };
        Self {
            name,
            style: ch.style.normalized(),
            legend: ch.legend,
            legend_pos: ch.legend_pos.clone(),
            show_labels: ch.show_labels,
            label_opts: ch.label_opts.clone(),
            highlight_extrema: ch.analytics.highlight_extrema,
            show_growth_badge: ch.analytics.show_growth_badge,
            show_summary_bar: ch.analytics.show_summary_bar,
            placement_free,
            width_emu,
            height_emu,
            lock_aspect,
        }
    }

    pub(crate) fn apply_to_chart(&self, ch: &mut Chart, sheet: &sheetcore::Sheet) {
        let keep_switch = ch.style.switch_row_col;
        let keep_vis = ch.style.plot_vis_only;
        let keep_blank = ch.style.blank_policy;
        ch.style = self.style.normalized();
        ch.style.switch_row_col = keep_switch;
        ch.style.plot_vis_only = keep_vis;
        ch.style.blank_policy = keep_blank;
        ch.legend = self.legend;
        ch.legend_pos = self.legend_pos.clone();
        ch.show_labels = self.show_labels;
        ch.label_opts = self.label_opts.clone();
        ch.analytics.highlight_extrema = self.highlight_extrema;
        ch.analytics.show_growth_badge = self.show_growth_badge;
        ch.analytics.show_summary_bar = self.show_summary_bar;
        if let Some(lock) = self.lock_aspect {
            ch.lock_aspect = lock;
        }
        if let Some(free) = self.placement_free {
            if free {
                let (w, h) = match (self.width_emu, self.height_emu) {
                    (Some(w), Some(h)) => (w, h),
                    _ => ch.size_emu_on_sheet(sheet),
                };
                ch.set_free_size_emu_on_sheet(sheet, w, h);
            } else {
                ch.switch_to_cell_fit_on_sheet(sheet);
            }
        }
    }
}

fn templates_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(base.join("CELLAN").join("chart-templates.json"))
}

fn load_chart_templates_result() -> Result<Vec<ChartTemplate>, String> {
    let Some(path) = templates_file_path() else {
        return Err(pick("无法确定模板存储目录", "Unable to locate template directory").into());
    };
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str::<Vec<ChartTemplate>>(&raw).map_err(|e| {
            format!(
                "{}: {e}",
                pick(
                    "图表模板文件已损坏，已中止写入以防覆盖旧模板",
                    "Chart template file is corrupted; write aborted to protect existing templates",
                )
            )
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("{err}")),
    }
}

pub(crate) fn load_chart_templates() -> Vec<ChartTemplate> {
    load_chart_templates_result().unwrap_or_default()
}

fn save_chart_templates_vec(list: &[ChartTemplate]) -> Result<(), String> {
    let Some(path) = templates_file_path() else {
        return Err(pick("无法确定模板存储目录", "Unable to locate template directory").into());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{e}"))?;
    }
    let json = serde_json::to_string_pretty(list).map_err(|e| format!("{e}"))?;
    sheetcore::atomic_file::write_retrying(&path, json.as_bytes()).map_err(|e| format!("{e}"))
}

pub(crate) fn save_chart_template(tpl: ChartTemplate) -> Result<Vec<ChartTemplate>, String> {
    let trimmed = tpl.name.trim().to_owned();
    if trimmed.is_empty() || trimmed.chars().count() > 32 {
        return Err(pick(
            "模板名称长度须为 1–32 个字符",
            "Template name must be 1–32 characters",
        )
        .into());
    }
    let mut list = load_chart_templates_result()?;
    let mut tpl = tpl;
    tpl.name = trimmed.clone();
    if let Some(existing) = list.iter_mut().find(|t| t.name.eq_ignore_ascii_case(&trimmed)) {
        *existing = tpl;
    } else {
        if list.len() >= MAX_CHART_TEMPLATES {
            return Err(pick(
                "最多保存 32 个本机图表模板，请先删除旧模板",
                "At most 32 local chart templates are supported",
            )
            .into());
        }
        list.insert(0, tpl);
    }
    save_chart_templates_vec(&list)?;
    Ok(list)
}

pub(crate) fn delete_chart_template(name: &str) -> Result<Vec<ChartTemplate>, String> {
    let mut list = load_chart_templates_result()?;
    list.retain(|t| !t.name.eq_ignore_ascii_case(name));
    save_chart_templates_vec(&list)?;
    Ok(list)
}

/// 渲染右键菜单所需的只读视图数据（零可变引用，遵循 M6 分层规范）。
pub(crate) struct ChartCtxMenuView<'a> {
    pub chart: &'a Chart,
    pub size_emu: (i64, i64),
    pub size_unit: ChartSizeUnit,
    pub can_edit_objects: bool,
    pub content_readonly_reason: Option<&'static str>,
    pub has_chart_clipboard: bool,
    pub in_collab_room: bool,
    pub active_sheet_idx: usize,
    pub sheet_names: &'a [String],
    pub templates: &'a [ChartTemplate],
}

/// 图表右键菜单发出的单次意图动作。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ChartCtxAction {
    CopyChart,
    CutChart,
    PasteChart,
    DuplicateChart,
    DeleteChart,
    SetTheme(ChartThemeId),
    ToggleCardShadow,
    ToggleRoundedBars,
    SetBgThemeDefault,
    SetBgTransparent,
    SetBgColor([u8; 3]),
    SetBorderThemeDefault,
    SetNoBorder,
    SetBorderColor([u8; 3]),
    SetBorderWidthPt(f32),
    SetSizeUnit(ChartSizeUnit),
    SetPlacementFree(bool),
    ApplyAspectRatio(u32, u32),
    SetLockAspect(bool),
    SnapToGrid,
    ChangeKind(ChartKind),
    ToggleTitle,
    EditTitleModal,
    ToggleLabels,
    ToggleLegend,
    SetLegendPos(&'static str),
    ToggleMajorGrid,
    ToggleTrendline,
    ToggleExtrema,
    ToggleGrowthBadge,
    SetFontScalePct(u16),
    SelectData,
    SwitchRowCol,
    OpenFilterPopover,
    RefreshData,
    CopyAsPicture,
    ExportPng(u32),
    ExportSvg,
    OpenSaveTemplateModal,
    ApplyTemplate(String),
    DeleteTemplate(String),
    MoveToSheet(usize),
    MoveToNewSheet,
    BringToFront,
    SendToBack,
    Rotate90Cw,
    ResetRotation,
    OpenFormatStudio,
}

/// 单帧渲染返回结果。
pub(crate) struct ChartCtxMenuOutput {
    pub action: Option<ChartCtxAction>,
    pub keep_open: bool,
    pub close: bool,
    pub occupied_rects: Vec<Rect>,
}

#[inline]
fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

fn bar_like_kind(kind: ChartKind) -> bool {
    matches!(
        kind,
        ChartKind::Column
            | ChartKind::ColumnStacked
            | ChartKind::ColumnStacked100
            | ChartKind::Bar
            | ChartKind::BarStacked
            | ChartKind::BarStacked100
            | ChartKind::Combo
            | ChartKind::Waterfall
    )
}

pub(crate) fn cartesian_kind(kind: ChartKind) -> bool {
    !matches!(
        kind,
        ChartKind::Pie
            | ChartKind::Doughnut
            | ChartKind::Radar
            | ChartKind::Funnel
            | ChartKind::Treemap
            | ChartKind::Unknown
    )
}

pub(crate) fn trendline_capable_kind(kind: ChartKind) -> bool {
    matches!(
        kind,
        ChartKind::Column
            | ChartKind::Bar
            | ChartKind::Line
            | ChartKind::Area
            | ChartKind::Scatter
            | ChartKind::Combo
    )
}

pub(crate) fn error_bars_capable_kind(kind: ChartKind) -> bool {
    matches!(
        kind,
        ChartKind::Column
            | ChartKind::ColumnStacked
            | ChartKind::ColumnStacked100
            | ChartKind::Bar
            | ChartKind::BarStacked
            | ChartKind::BarStacked100
            | ChartKind::Line
            | ChartKind::LineStacked
            | ChartKind::Area
            | ChartKind::AreaStacked
            | ChartKind::AreaStacked100
            | ChartKind::Scatter
            | ChartKind::Bubble
            | ChartKind::Combo
    )
}

pub(crate) fn smooth_capable_kind(kind: ChartKind) -> bool {
    matches!(
        kind,
        ChartKind::Line | ChartKind::LineStacked | ChartKind::Scatter
    )
}

/// 绘制图表专属右键上下文菜单 + 顶部悬浮迷你工具条 + 二级飞出子菜单。
pub(crate) fn draw_chart_context_menu(
    ctx: &egui::Context,
    state: &mut ChartCtxMenuState,
    view: &ChartCtxMenuView<'_>,
) -> ChartCtxMenuOutput {
    let en = is_en();
    let pal = theme::palette();
    let screen = ctx.screen_rect().shrink(6.0);
    let ch = view.chart;
    let can_edit_layout = view.can_edit_objects;
    let can_edit_content = view.can_edit_objects && view.content_readonly_reason.is_none();
    let content_disabled_tip = if !view.can_edit_objects {
        pick("工作表受保护，无法修改图表", "Worksheet is protected")
    } else {
        view.content_readonly_reason.unwrap_or("")
    };
    let layout_disabled_tip = pick("工作表受保护，无法调整图表", "Worksheet is protected");

    let mut action: Option<ChartCtxAction> = None;
    let mut keep_open = false;
    let mut close = false;
    let mut occupied_rects: Vec<Rect> = Vec::with_capacity(4);

    let menu_w = if en { 256.0_f32 } else { 244.0_f32 };
    let est_menu_h = 468.0_f32;
    let mini_w = menu_w;
    let mini_h = 52.0_f32;
    let mini_gap = 6.0_f32;

    // 1. 计算主菜单与顶部迷你工具条位置（优先迷你条在正上方；上方空间不足时自动翻到下方）
    let menu_x = state
        .pos
        .x
        .clamp(screen.left(), (screen.right() - menu_w).max(screen.left()));
    let top_needed = mini_h + mini_gap;
    let mut menu_y = state.pos.y;
    if menu_y + est_menu_h > screen.bottom() {
        menu_y = (screen.bottom() - est_menu_h).max(screen.top() + top_needed);
    }
    let place_mini_above = menu_y - top_needed >= screen.top();
    if place_mini_above {
        menu_y = menu_y.max(screen.top() + top_needed);
    } else {
        menu_y = menu_y.clamp(screen.top(), (screen.bottom() - est_menu_h).max(screen.top()));
    }

    // 2. 绘制主上下文菜单
    let main_area = egui::Area::new(egui::Id::new("chart_ctx_menu_main"))
        .fixed_pos(Pos2::new(menu_x, menu_y))
        .constrain_to(screen)
        .order(egui::Order::Foreground)
        .interactable(true)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::symmetric(5, 5))
                .show(ui, |ui| {
                    let inner_w = menu_w - 10.0;
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 1.5;

                    // 顶部 4 图标快捷操作条（复制 / 剪切 / 粘贴 / 原位复刻）
                    draw_top_clipboard_strip(
                        ui,
                        inner_w,
                        pal,
                        can_edit_layout,
                        view.has_chart_clipboard,
                        layout_disabled_tip,
                        &mut action,
                    );
                    draw_menu_sep(ui, pal);

                    // 分组 1：视觉与结构（图表类型 / 图表元素 / 字号与标题）
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Chart,
                        pick("更改图表类型", "Change Chart Type"),
                        None,
                        can_edit_content,
                        content_disabled_tip,
                        ChartCtxSubmenu::ChangeType,
                        state,
                    );
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::ChartEdit,
                        pick("图表元素", "Chart Elements"),
                        None,
                        can_edit_content,
                        content_disabled_tip,
                        ChartCtxSubmenu::Elements,
                        state,
                    );
                    let font_badge = (ch.style.effective_font_scale_pct() != 100)
                        .then(|| format!("{}%", ch.style.effective_font_scale_pct()));
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::FontGrow,
                        pick("字号与标题", "Font Size & Title"),
                        font_badge.as_deref(),
                        can_edit_content,
                        content_disabled_tip,
                        ChartCtxSubmenu::Typography,
                        state,
                    );

                    draw_menu_sep(ui, pal);

                    // 分组 2：数据源与筛选
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Grid,
                        pick("选择数据…", "Select Data…"),
                        "",
                        None,
                        can_edit_content,
                        false,
                        content_disabled_tip,
                    ) {
                        action = Some(ChartCtxAction::SelectData);
                    }
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Transpose,
                        pick("切换行 / 列", "Switch Row / Column"),
                        "",
                        None,
                        can_edit_content,
                        false,
                        content_disabled_tip,
                    ) {
                        action = Some(ChartCtxAction::SwitchRowCol);
                    }
                    let hidden_ser = ch.series.iter().filter(|s| s.hidden).count();
                    let hidden_cat = ch.active_hidden_category_count();
                    let filter_badge = (hidden_ser + hidden_cat > 0).then(|| {
                        if en {
                            format!("{} hidden", hidden_ser + hidden_cat)
                        } else {
                            format!("已筛 {}", hidden_ser + hidden_cat)
                        }
                    });
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Filter,
                        pick("图表筛选…", "Chart Filters…"),
                        "",
                        filter_badge.as_deref(),
                        can_edit_content,
                        false,
                        content_disabled_tip,
                    ) {
                        action = Some(ChartCtxAction::OpenFilterPopover);
                    }
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Refresh,
                        pick("刷新图表数据", "Refresh Chart Data"),
                        "",
                        None,
                        can_edit_content,
                        false,
                        content_disabled_tip,
                    ) {
                        action = Some(ChartCtxAction::RefreshData);
                    }

                    draw_menu_sep(ui, pal);

                    // 分组 3：导出图片 & 样式模板
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Image,
                        pick("导出与复制为图片", "Export & Copy Image"),
                        None,
                        true,
                        "",
                        ChartCtxSubmenu::ExportImage,
                        state,
                    );
                    let tpl_badge = (!view.templates.is_empty())
                        .then(|| format!("{}", view.templates.len()));
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::CellStyle,
                        pick("图表样式模板", "Chart Templates"),
                        tpl_badge.as_deref(),
                        true,
                        "",
                        ChartCtxSubmenu::Templates,
                        state,
                    );

                    draw_menu_sep(ui, pal);

                    // 分组 4：跨表移动 & 排列布局
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Sheet,
                        pick("移动到工作表", "Move Chart"),
                        None,
                        can_edit_content,
                        content_disabled_tip,
                        ChartCtxSubmenu::MoveSheet,
                        state,
                    );
                    let mode_badge = Some(if ch.placement.is_free() {
                        pick("自由", "Free")
                    } else {
                        pick("贴合", "Fit")
                    });
                    draw_submenu_trigger_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Orientation,
                        pick("排列与尺寸模式", "Arrange & Placement"),
                        mode_badge,
                        can_edit_layout,
                        layout_disabled_tip,
                        ChartCtxSubmenu::Arrange,
                        state,
                    );

                    draw_menu_sep(ui, pal);

                    // 分组 5：格式侧栏 & 删除
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::Settings,
                        pick("设置图表格式…", "Format Chart Area…"),
                        "",
                        None,
                        true,
                        false,
                        "",
                    ) {
                        action = Some(ChartCtxAction::OpenFormatStudio);
                    }
                    if draw_action_row(
                        ui,
                        inner_w,
                        pal,
                        ui_icons::Icon::DeleteCell,
                        pick("删除图表", "Delete Chart"),
                        "Del",
                        None,
                        can_edit_layout,
                        true,
                        layout_disabled_tip,
                    ) {
                        action = Some(ChartCtxAction::DeleteChart);
                    }
                });
        });
    let main_rect = main_area.response.rect;
    occupied_rects.push(main_rect);

    // 3. 绘制悬浮迷你工具条（紧贴主菜单上方或下方，显示当前填充色条/轮廓色条/模式徽章）
    let mini_y = if main_rect.top() - mini_gap - mini_h >= screen.top() {
        main_rect.top() - mini_gap - mini_h
    } else {
        (main_rect.bottom() + mini_gap).min((screen.bottom() - mini_h).max(screen.top()))
    };
    let mini_x = main_rect
        .left()
        .clamp(screen.left(), (screen.right() - mini_w).max(screen.left()));

    let mini_area = egui::Area::new(egui::Id::new("chart_ctx_mini_toolbar"))
        .fixed_pos(Pos2::new(mini_x, mini_y))
        .constrain_to(screen)
        .order(egui::Order::Foreground)
        .interactable(true)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::symmetric(5, 4))
                .show(ui, |ui| {
                    ui.set_width(mini_w - 10.0);
                    let th = chart_view::effective_chart_theme_for_id(
                        ch.style.theme,
                        ch.style.transparent_bg,
                    );
                    let mut eff_th = th;
                    sheetcore::chart_engine::apply_custom_style_to_theme(&mut eff_th, &ch.style);

                    let slot_w = ((mini_w - 10.0 - 9.0) / 4.0).max(48.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        // 1) 样式
                        draw_mini_tool_button(
                            ui,
                            slot_w,
                            pal,
                            ui_icons::Icon::Brush,
                            pick("样式", "Style"),
                            Some(MiniIndicator::PaletteDots([
                                rgb(eff_th.palette[0]),
                                rgb(eff_th.palette[1]),
                                rgb(eff_th.palette[2]),
                            ])),
                            can_edit_content,
                            content_disabled_tip,
                            state.mini_tab == Some(ChartMiniTab::Style),
                            || {
                                state.submenu = None;
                                state.mini_tab = if state.mini_tab == Some(ChartMiniTab::Style) {
                                    None
                                } else {
                                    Some(ChartMiniTab::Style)
                                };
                            },
                        );
                        // 2) 填充
                        let fill_ind = if ch.style.transparent_bg {
                            MiniIndicator::NoneBar
                        } else {
                            MiniIndicator::ColorBar(rgb(eff_th.bg))
                        };
                        draw_mini_tool_button(
                            ui,
                            slot_w,
                            pal,
                            ui_icons::Icon::Fill,
                            pick("填充", "Fill"),
                            Some(fill_ind),
                            can_edit_content,
                            content_disabled_tip,
                            state.mini_tab == Some(ChartMiniTab::Fill),
                            || {
                                state.submenu = None;
                                state.mini_tab = if state.mini_tab == Some(ChartMiniTab::Fill) {
                                    None
                                } else {
                                    Some(ChartMiniTab::Fill)
                                };
                            },
                        );
                        // 3) 轮廓
                        let border_ind = if ch.style.no_border {
                            MiniIndicator::NoneBar
                        } else {
                            MiniIndicator::ColorBar(rgb(eff_th.border))
                        };
                        draw_mini_tool_button(
                            ui,
                            slot_w,
                            pal,
                            ui_icons::Icon::Border,
                            pick("轮廓", "Outline"),
                            Some(border_ind),
                            can_edit_content,
                            content_disabled_tip,
                            state.mini_tab == Some(ChartMiniTab::Outline),
                            || {
                                state.submenu = None;
                                state.mini_tab = if state.mini_tab == Some(ChartMiniTab::Outline) {
                                    None
                                } else {
                                    Some(ChartMiniTab::Outline)
                                };
                            },
                        );
                        // 4) 尺寸（自由尺寸 / 贴合单元格 / 比例预设，只读扩展图也可调布局！）
                        let size_ind = if ch.placement.is_free() {
                            MiniIndicator::ColorBar(pal.accent)
                        } else {
                            MiniIndicator::ColorBar(pal.text_weak)
                        };
                        draw_mini_tool_button(
                            ui,
                            slot_w,
                            pal,
                            ui_icons::Icon::PrintGrid,
                            pick("尺寸", "Size"),
                            Some(size_ind),
                            can_edit_layout,
                            layout_disabled_tip,
                            state.mini_tab == Some(ChartMiniTab::Size),
                            || {
                                state.submenu = None;
                                state.mini_tab = if state.mini_tab == Some(ChartMiniTab::Size) {
                                    None
                                } else {
                                    Some(ChartMiniTab::Size)
                                };
                            },
                        );
                    });
                });
        });
    let mini_rect = mini_area.response.rect;
    occupied_rects.push(mini_rect);

    // 4. 展开顶部迷你工具条对应的下挂调色/样式/尺寸卡片
    if let Some(tab) = state.mini_tab {
        let drop_w = match tab {
            ChartMiniTab::Style => if en { 292.0_f32 } else { 276.0_f32 },
            ChartMiniTab::Fill | ChartMiniTab::Outline => 244.0_f32,
            ChartMiniTab::Size => if en { 274.0_f32 } else { 258.0_f32 },
        };
        let prefer_right = main_rect.right() + 6.0;
        let drop_x = if prefer_right + drop_w <= screen.right() {
            prefer_right
        } else if main_rect.left() - 6.0 - drop_w >= screen.left() {
            main_rect.left() - 6.0 - drop_w
        } else {
            mini_rect
                .left()
                .clamp(screen.left(), (screen.right() - drop_w).max(screen.left()))
        };
        let drop_y = mini_rect
            .top()
            .clamp(screen.top(), (screen.bottom() - 240.0).max(screen.top()));

        let drop_area = egui::Area::new(egui::Id::new("chart_ctx_mini_popover"))
            .fixed_pos(Pos2::new(drop_x, drop_y))
            .constrain_to(screen)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(drop_w - 20.0);
                        match tab {
                            ChartMiniTab::Style => draw_mini_style_popover(
                                ui,
                                ch,
                                pal,
                                &mut action,
                                &mut keep_open,
                            ),
                            ChartMiniTab::Fill => draw_mini_fill_popover(
                                ui,
                                ch,
                                pal,
                                &mut action,
                                &mut keep_open,
                            ),
                            ChartMiniTab::Outline => draw_mini_outline_popover(
                                ui,
                                ch,
                                pal,
                                &mut action,
                                &mut keep_open,
                            ),
                            ChartMiniTab::Size => draw_mini_size_popover(
                                ui,
                                view,
                                pal,
                                &mut action,
                                &mut keep_open,
                            ),
                        }
                    });
            });
        occupied_rects.push(drop_area.response.rect);
    }

    // 5. 展开主菜单飞出子菜单
    if let Some(sub) = state.submenu {
        let sub_w = match sub {
            ChartCtxSubmenu::ChangeType => if en { 296.0_f32 } else { 276.0_f32 },
            ChartCtxSubmenu::Elements => if en { 244.0_f32 } else { 228.0_f32 },
            ChartCtxSubmenu::Typography => if en { 226.0_f32 } else { 206.0_f32 },
            ChartCtxSubmenu::ExportImage => if en { 248.0_f32 } else { 226.0_f32 },
            ChartCtxSubmenu::Templates => if en { 244.0_f32 } else { 228.0_f32 },
            ChartCtxSubmenu::MoveSheet => if en { 226.0_f32 } else { 210.0_f32 },
            ChartCtxSubmenu::Arrange => if en { 232.0_f32 } else { 214.0_f32 },
        };
        let sub_x = if main_rect.right() + 4.0 + sub_w <= screen.right() {
            main_rect.right() + 4.0
        } else {
            (main_rect.left() - 4.0 - sub_w).max(screen.left())
        };
        let sub_y = (state.submenu_row_y - 4.0)
            .clamp(screen.top(), (screen.bottom() - 180.0).max(screen.top()));

        let sub_area = egui::Area::new(egui::Id::new("chart_ctx_submenu"))
            .fixed_pos(Pos2::new(sub_x, sub_y))
            .constrain_to(screen)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .inner_margin(egui::Margin::symmetric(6, 6))
                    .show(ui, |ui| {
                        let sw = sub_w - 12.0;
                        ui.set_width(sw);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        match sub {
                            ChartCtxSubmenu::ChangeType => {
                                draw_submenu_change_type(ui, sw, ch, pal, &mut action);
                            }
                            ChartCtxSubmenu::Elements => {
                                draw_submenu_elements(
                                    ui,
                                    sw,
                                    ch,
                                    pal,
                                    &mut action,
                                    &mut keep_open,
                                );
                            }
                            ChartCtxSubmenu::Typography => {
                                draw_submenu_typography(ui, sw, ch, pal, &mut action);
                            }
                            ChartCtxSubmenu::ExportImage => {
                                draw_submenu_export_image(ui, sw, pal, &mut action);
                            }
                            ChartCtxSubmenu::Templates => {
                                draw_submenu_templates(
                                    ui,
                                    sw,
                                    pal,
                                    can_edit_content,
                                    content_disabled_tip,
                                    view.templates,
                                    &mut action,
                                    &mut keep_open,
                                );
                            }
                            ChartCtxSubmenu::MoveSheet => {
                                draw_submenu_move_sheet(
                                    ui,
                                    sw,
                                    pal,
                                    view.active_sheet_idx,
                                    view.sheet_names,
                                    view.in_collab_room,
                                    &mut action,
                                );
                            }
                            ChartCtxSubmenu::Arrange => {
                                draw_submenu_arrange(
                                    ui,
                                    sw,
                                    ch,
                                    pal,
                                    &mut action,
                                    &mut keep_open,
                                );
                            }
                        }
                    });
            });
        occupied_rects.push(sub_area.response.rect);
    }

    // 6. 键盘 Esc 与点击外部收起（首帧防同帧误关）
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
        if state.mini_tab.is_some() {
            state.mini_tab = None;
        } else if state.submenu.is_some() {
            state.submenu = None;
        } else {
            close = true;
        }
    }
    let same_pass = ctx.cumulative_pass_nr() == state.opened_pass;
    if !same_pass {
        let clicked_outside = ctx.input(|i| {
            (i.pointer.primary_pressed() || i.pointer.secondary_pressed())
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !occupied_rects.iter().any(|r| r.contains(p)))
        });
        if clicked_outside {
            close = true;
        }
    }
    if action.is_some() && !keep_open {
        close = true;
    }

    ChartCtxMenuOutput {
        action,
        keep_open,
        close,
        occupied_rects,
    }
}

#[derive(Clone, Copy)]
enum MiniIndicator {
    ColorBar(Color32),
    NoneBar,
    PaletteDots([Color32; 3]),
}

#[allow(clippy::too_many_arguments)]
fn draw_mini_tool_button(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    icon: ui_icons::Icon,
    label: &str,
    indicator: Option<MiniIndicator>,
    enabled: bool,
    disabled_tip: &str,
    active: bool,
    on_click: impl FnOnce(),
) {
    let h = 44.0_f32;
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, h),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        pal.accent_tint
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(r, 5.0, bg);
    }
    if active && enabled {
        ui.painter().rect_stroke(
            r,
            5.0,
            Stroke::new(1.0_f32, pal.accent_border()),
            egui::StrokeKind::Inside,
        );
    }
    let icon_rect = Rect::from_center_size(Pos2::new(r.center().x, r.top() + 13.0), Vec2::splat(16.0));
    if enabled {
        ui_icons::draw_excel(ui.painter(), icon_rect, icon, pal.text, true);
    } else {
        ui_icons::draw_mono(ui.painter(), icon_rect, icon, pal.text_muted);
    }
    if let Some(ind) = indicator {
        match ind {
            MiniIndicator::ColorBar(col) => {
                let bar = Rect::from_center_size(
                    Pos2::new(r.center().x, r.top() + 23.5),
                    Vec2::new(22.0, 3.5),
                );
                ui.painter().rect_filled(bar, 1.5, col);
                ui.painter().rect_stroke(
                    bar,
                    1.5,
                    Stroke::new(0.6_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
            }
            MiniIndicator::NoneBar => {
                let bar = Rect::from_center_size(
                    Pos2::new(r.center().x, r.top() + 23.5),
                    Vec2::new(22.0, 3.5),
                );
                ui.painter().rect_stroke(
                    bar,
                    1.5,
                    Stroke::new(0.8_f32, pal.text_muted),
                    egui::StrokeKind::Inside,
                );
                ui.painter().line_segment(
                    [bar.left_bottom(), bar.right_top()],
                    Stroke::new(1.0_f32, pal.err_fg),
                );
            }
            MiniIndicator::PaletteDots(dots) => {
                for (k, col) in dots.into_iter().enumerate() {
                    ui.painter().circle_filled(
                        Pos2::new(r.center().x + (k as f32 - 1.0) * 7.0, r.top() + 23.5),
                        2.3,
                        col,
                    );
                }
            }
        }
    }
    let fg = if !enabled {
        pal.text_muted
    } else if active {
        pal.accent
    } else {
        pal.text
    };
    let text_pos = Pos2::new(r.center().x - 3.0, r.bottom() - 9.0);
    ui.painter()
        .text(text_pos, Align2::CENTER_CENTER, label, FontId::proportional(11.0), fg);
    // 矢量小下箭头
    let cx = r.right() - 7.5;
    let cy = r.bottom() - 8.5;
    ui.painter().add(egui::Shape::line(
        vec![
            Pos2::new(cx - 2.4, cy - 1.1),
            Pos2::new(cx, cy + 1.4),
            Pos2::new(cx + 2.4, cy - 1.1),
        ],
        Stroke::new(1.1_f32, if enabled { pal.text_weak } else { pal.text_muted }),
    ));
    ui_kit::a11y_name(&resp, label, enabled, Some(active));
    ui_kit::focus_ring(ui, &resp, r, 5.0);
    let resp = if !enabled && !disabled_tip.is_empty() {
        resp.on_hover_text(disabled_tip)
    } else {
        resp
    };
    if enabled && resp.clicked() {
        on_click();
    }
}

fn draw_top_clipboard_strip(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    can_edit_layout: bool,
    has_chart_clip: bool,
    layout_disabled_tip: &str,
    action: &mut Option<ChartCtxAction>,
) {
    let strip_h = 34.0_f32;
    let (strip_r, _) = ui.allocate_exact_size(Vec2::new(w, strip_h), Sense::hover());
    let bg_r = strip_r.shrink2(Vec2::new(2.0, 1.0));
    ui.painter().rect_filled(bg_r, 5.0, pal.header_bg);

    let items = [
        (
            ui_icons::Icon::Copy,
            pick("复制图表 (Ctrl+C)", "Copy Chart (Ctrl+C)"),
            true,
            "",
            ChartCtxAction::CopyChart,
        ),
        (
            ui_icons::Icon::Cut,
            pick("剪切图表 (Ctrl+X)", "Cut Chart (Ctrl+X)"),
            can_edit_layout,
            layout_disabled_tip,
            ChartCtxAction::CutChart,
        ),
        (
            ui_icons::Icon::Paste,
            if has_chart_clip {
                pick("粘贴图表 (Ctrl+V)", "Paste Chart (Ctrl+V)")
            } else {
                pick("剪贴板暂无图表", "No chart on clipboard")
            },
            can_edit_layout && has_chart_clip,
            if !can_edit_layout {
                layout_disabled_tip
            } else {
                pick("请先复制或剪切一个图表", "Copy or cut a chart first")
            },
            ChartCtxAction::PasteChart,
        ),
        (
            ui_icons::Icon::Plus,
            pick("原位复刻副本 (Ctrl+D)", "Duplicate Chart (Ctrl+D)"),
            can_edit_layout,
            layout_disabled_tip,
            ChartCtxAction::DuplicateChart,
        ),
    ];

    let slot_w = bg_r.width() / items.len() as f32;
    for (idx, (icon, tip, enabled, dis_tip, act)) in items.into_iter().enumerate() {
        let hit = Rect::from_min_size(
            bg_r.min + Vec2::new(idx as f32 * slot_w, 0.0),
            Vec2::new(slot_w, bg_r.height()),
        );
        let resp = ui.interact(
            hit,
            ui.id().with(("chart_ctx_clip_btn", idx)),
            if enabled { Sense::click() } else { Sense::hover() },
        );
        if enabled && resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let btn_bg = if !enabled {
            Color32::TRANSPARENT
        } else if resp.is_pointer_button_down_on() {
            pal.pressed
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        if btn_bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(hit.shrink(2.0), 4.0, btn_bg);
        }
        let glyph = Rect::from_center_size(hit.center(), Vec2::splat(16.0));
        if enabled {
            ui_icons::draw_excel(ui.painter(), glyph, icon, pal.text, true);
        } else {
            ui_icons::draw_mono(ui.painter(), glyph, icon, pal.text_muted);
        }
        ui_kit::a11y_name(&resp, tip, enabled, None);
        ui_kit::focus_ring(ui, &resp, hit.shrink(2.0), 4.0);
        let resp = resp.on_hover_text(if enabled { tip } else { dis_tip });
        if enabled && resp.clicked() {
            *action = Some(act);
        }
    }
}

fn draw_menu_sep(ui: &mut egui::Ui, pal: theme::ThemePalette) {
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(r.left() + 8.0, r.center().y),
            Pos2::new(r.right() - 8.0, r.center().y),
        ],
        Stroke::new(1.0_f32, pal.card_border),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_action_row(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    icon: ui_icons::Icon,
    label: &str,
    shortcut: &str,
    badge: Option<&str>,
    enabled: bool,
    danger: bool,
    disabled_tip: &str,
) -> bool {
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, 27.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov = enabled && resp.hovered();
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if danger && hov {
        Color32::from_rgba_unmultiplied(pal.err_fg.r(), pal.err_fg.g(), pal.err_fg.b(), 26)
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if hov {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(r, 4.0, bg);
    }
    let icon_r = Rect::from_center_size(Pos2::new(r.left() + 16.0, r.center().y), Vec2::splat(15.0));
    let fg = if !enabled {
        pal.text_muted
    } else if danger {
        pal.err_fg
    } else {
        pal.text
    };
    if !enabled {
        ui_icons::draw_mono(ui.painter(), icon_r, icon, pal.text_muted);
    } else if danger {
        ui_icons::draw_mono(ui.painter(), icon_r, icon, pal.err_fg);
    } else {
        ui_icons::draw_excel(ui.painter(), icon_r, icon, pal.text, true);
    }
    ui.painter().text(
        Pos2::new(r.left() + 32.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        fg,
    );
    if let Some(b) = badge {
        let g = ui
            .painter()
            .layout_no_wrap(b.to_owned(), FontId::proportional(10.0), pal.accent);
        let bw = g.size().x + 10.0;
        let br = Rect::from_min_size(
            Pos2::new(r.right() - bw - 8.0, r.center().y - 8.5),
            Vec2::new(bw, 17.0),
        );
        ui.painter().rect_filled(br, 8.0, pal.accent_tint);
        ui.painter().galley(
            Pos2::new(br.left() + 5.0, br.center().y - g.size().y * 0.5),
            g,
            pal.accent,
        );
    } else if !shortcut.is_empty() {
        ui.painter().text(
            Pos2::new(r.right() - 8.0, r.center().y),
            Align2::RIGHT_CENTER,
            shortcut,
            FontId::proportional(11.0),
            if enabled { pal.text_weak } else { pal.text_muted },
        );
    }
    ui_kit::a11y_name(&resp, label, enabled, None);
    ui_kit::focus_ring(ui, &resp, r, 4.0);
    let resp = if !enabled && !disabled_tip.is_empty() {
        resp.on_hover_text(disabled_tip)
    } else {
        resp
    };
    enabled && resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn draw_submenu_trigger_row(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    icon: ui_icons::Icon,
    label: &str,
    badge: Option<&str>,
    enabled: bool,
    disabled_tip: &str,
    sub: ChartCtxSubmenu,
    state: &mut ChartCtxMenuState,
) {
    let active = enabled && state.submenu == Some(sub);
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, 27.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        state.mini_tab = None;
        state.submenu = Some(sub);
        state.submenu_row_y = r.top();
    }
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        pal.accent_tint
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(r, 4.0, bg);
    }
    let icon_r = Rect::from_center_size(Pos2::new(r.left() + 16.0, r.center().y), Vec2::splat(15.0));
    let fg = if !enabled {
        pal.text_muted
    } else if active {
        pal.accent
    } else {
        pal.text
    };
    if enabled {
        ui_icons::draw_excel(ui.painter(), icon_r, icon, pal.text, true);
    } else {
        ui_icons::draw_mono(ui.painter(), icon_r, icon, pal.text_muted);
    }
    ui.painter().text(
        Pos2::new(r.left() + 32.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        fg,
    );
    // 右侧小徽章（若有）+ 矢量右箭头
    let arrow_x = r.right() - 10.0;
    if let Some(b) = badge {
        let g = ui
            .painter()
            .layout_no_wrap(b.to_owned(), FontId::proportional(10.0), pal.text_weak);
        let bw = g.size().x + 8.0;
        let br = Rect::from_min_size(
            Pos2::new(arrow_x - bw - 8.0, r.center().y - 8.0),
            Vec2::new(bw, 16.0),
        );
        ui.painter().rect_filled(br, 7.0, pal.header_bg);
        ui.painter().galley(
            Pos2::new(br.left() + 4.0, br.center().y - g.size().y * 0.5),
            g,
            pal.text_weak,
        );
    }
    let cy = r.center().y;
    ui.painter().add(egui::Shape::line(
        vec![
            Pos2::new(arrow_x - 2.0, cy - 3.2),
            Pos2::new(arrow_x + 1.5, cy),
            Pos2::new(arrow_x - 2.0, cy + 3.2),
        ],
        Stroke::new(1.2_f32, if enabled { pal.text_weak } else { pal.text_muted }),
    ));
    ui_kit::a11y_name(&resp, label, enabled, Some(active));
    ui_kit::focus_ring(ui, &resp, r, 4.0);
    let resp = if !enabled && !disabled_tip.is_empty() {
        resp.on_hover_text(disabled_tip)
    } else {
        resp
    };
    if enabled && resp.clicked() {
        state.mini_tab = None;
        state.submenu = Some(sub);
        state.submenu_row_y = r.top();
    }
}

fn draw_sub_item(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    label: &str,
    checked: bool,
    enabled: bool,
    icon: Option<ui_icons::Icon>,
) -> bool {
    let (r, resp) = ui.allocate_exact_size(
        Vec2::new(w, 25.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if enabled && (resp.hovered() || checked) {
        ui.painter().rect_filled(
            r,
            4.0,
            if resp.hovered() {
                pal.hover
            } else {
                pal.accent_tint
            },
        );
    }
    let left_pad = if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(r.left() + 14.0, r.center().y), Vec2::splat(14.0));
        if enabled {
            ui_icons::draw_excel(ui.painter(), ir, ic, pal.text, true);
        } else {
            ui_icons::draw_mono(ui.painter(), ir, ic, pal.text_muted);
        }
        28.0
    } else {
        if checked {
            let cx = r.left() + 11.0;
            let cy = r.center().y;
            ui.painter().add(egui::Shape::line(
                vec![
                    Pos2::new(cx - 3.5, cy - 0.2),
                    Pos2::new(cx - 0.8, cy + 2.8),
                    Pos2::new(cx + 4.2, cy - 3.2),
                ],
                Stroke::new(1.6_f32, pal.accent),
            ));
        }
        24.0
    };
    ui.painter().text(
        Pos2::new(r.left() + left_pad, r.center().y),
        Align2::LEFT_CENTER,
        label,
        if checked {
            ui_kit::medium_in(ui.ctx(), 12.0)
        } else {
            FontId::proportional(12.0)
        },
        if !enabled {
            pal.text_muted
        } else if checked {
            pal.accent
        } else {
            pal.text
        },
    );
    ui_kit::a11y_name(&resp, label, enabled, Some(checked));
    ui_kit::focus_ring(ui, &resp, r, 4.0);
    enabled && resp.clicked()
}

// =============================================================================
// 顶部迷你工具条 4 个展开面板（样式 / 填充 / 轮廓 / 尺寸）
// =============================================================================

fn draw_mini_style_popover(
    ui: &mut egui::Ui,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    ui_kit::dialog_section_title(ui, pick("出版配色主题", "Chart Styles"));
    ui.add_space(4.0);
    let swatch_w = ((ui.available_width() - 6.0) * 0.5).clamp(110.0, 146.0);
    ui.horizontal_wrapped(|ui| {
        for &tid in ChartThemeId::all() {
            let spec = chart_view::effective_chart_theme_for_id(tid, false);
            let sel = ch.style.theme == tid;
            let (r, resp) = ui.allocate_exact_size(Vec2::new(swatch_w, 26.0), Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let p = ui.painter();
            p.rect_filled(r, 4.0, rgb(spec.bg));
            p.rect_stroke(
                r,
                4.0,
                if sel {
                    Stroke::new(1.8_f32, pal.accent)
                } else if resp.hovered() {
                    Stroke::new(1.2_f32, pal.accent_border())
                } else {
                    Stroke::new(1.0_f32, rgb(spec.border))
                },
                egui::StrokeKind::Inside,
            );
            for k in 0..4 {
                p.circle_filled(
                    Pos2::new(r.min.x + 10.0 + k as f32 * 8.5, r.center().y),
                    3.2,
                    rgb(spec.palette[k]),
                );
            }
            let lbl = chart_theme_label(tid);
            let mut tjob = egui::text::LayoutJob::simple_singleline(
                lbl.to_owned(),
                if sel {
                    ui_kit::medium_in(ui.ctx(), 11.0)
                } else {
                    FontId::proportional(11.0)
                },
                rgb(spec.title_fg),
            );
            tjob.wrap = egui::text::TextWrapping::truncate_at_width((r.width() - 48.0).max(20.0));
            let tg = p.layout_job(tjob);
            p.galley(
                Pos2::new(r.min.x + 44.0, r.center().y - tg.size().y * 0.5),
                tg,
                rgb(spec.title_fg),
            );
            ui_kit::a11y_name(&resp, lbl, true, Some(sel));
            ui_kit::focus_ring(ui, &resp, r, 4.0);
            if resp.clicked() && !sel {
                *action = Some(ChartCtxAction::SetTheme(tid));
                *keep_open = true;
            }
        }
    });
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    let mut shadow = ch.style.show_card_shadow;
    if ui_kit::checkbox(ui, &mut shadow, pick("卡片柔和投影", "Soft card shadow")).changed() {
        *action = Some(ChartCtxAction::ToggleCardShadow);
        *keep_open = true;
    }
    if bar_like_kind(ch.kind) {
        let mut rounded = ch.style.rounded_bars;
        if ui_kit::checkbox(ui, &mut rounded, pick("柱体微圆角", "Rounded bar corners")).changed() {
            *action = Some(ChartCtxAction::ToggleRoundedBars);
            *keep_open = true;
        }
    }
}

fn draw_mini_fill_popover(
    ui: &mut egui::Ui,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    ui_kit::dialog_section_title(ui, pick("图表卡片填充", "Chart Area Fill"));
    ui.add_space(4.0);
    let is_auto = !ch.style.transparent_bg && ch.style.bg_color.is_none();
    ui.horizontal(|ui| {
        if ui_kit::dialog_chip(
            ui,
            is_auto,
            pick("跟随主题", "Auto Theme"),
            false,
            22.0,
            "",
        )
        .clicked()
            && !is_auto
        {
            *action = Some(ChartCtxAction::SetBgThemeDefault);
            *keep_open = true;
        }
        if ui_kit::dialog_chip(
            ui,
            ch.style.transparent_bg,
            pick("无填充（透明）", "No Fill"),
            false,
            22.0,
            "",
        )
        .clicked()
            && !ch.style.transparent_bg
        {
            *action = Some(ChartCtxAction::SetBgTransparent);
            *keep_open = true;
        }
    });
    ui.add_space(6.0);
    draw_color_swatch_grid(
        ui,
        pal,
        CHART_FILL_SWATCHES,
        if ch.style.transparent_bg {
            None
        } else {
            ch.style.bg_color
        },
        |c| {
            *action = Some(ChartCtxAction::SetBgColor(c));
            *keep_open = true;
        },
    );
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(pick(
            "选择深色底纹时会自动适配高对比度浅色文字",
            "Dark fills automatically adapt text contrast",
        ))
        .size(11.0)
        .color(pal.text_weak),
    );
}

fn draw_mini_outline_popover(
    ui: &mut egui::Ui,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    ui_kit::dialog_section_title(ui, pick("图表外框轮廓", "Chart Area Outline"));
    ui.add_space(4.0);
    let is_auto = !ch.style.no_border && ch.style.border_color.is_none() && ch.style.border_width_pt <= 0.0;
    ui.horizontal(|ui| {
        if ui_kit::dialog_chip(
            ui,
            is_auto,
            pick("跟随主题", "Auto Theme"),
            false,
            22.0,
            "",
        )
        .clicked()
            && !is_auto
        {
            *action = Some(ChartCtxAction::SetBorderThemeDefault);
            *keep_open = true;
        }
        if ui_kit::dialog_chip(
            ui,
            ch.style.no_border,
            pick("无轮廓", "No Outline"),
            false,
            22.0,
            "",
        )
        .clicked()
            && !ch.style.no_border
        {
            *action = Some(ChartCtxAction::SetNoBorder);
            *keep_open = true;
        }
    });
    ui.add_space(6.0);
    draw_color_swatch_grid(
        ui,
        pal,
        CHART_BORDER_SWATCHES,
        if ch.style.no_border {
            None
        } else {
            ch.style.border_color
        },
        |c| {
            *action = Some(ChartCtxAction::SetBorderColor(c));
            *keep_open = true;
        },
    );
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(pick("边框粗细", "Stroke Weight"))
            .size(11.0)
            .color(pal.text_weak),
    );
    ui.add_space(3.0);
    let cur_pt = if ch.style.no_border {
        0.0
    } else {
        ch.style.effective_border_width_pt()
    };
    ui.horizontal_wrapped(|ui| {
        for &(pt, zh, en_lbl) in CHART_BORDER_WIDTHS_PT {
            let sel = !ch.style.no_border && (cur_pt - pt).abs() <= 0.05;
            if ui_kit::dialog_chip(ui, sel, pick(zh, en_lbl), false, 21.0, "").clicked() {
                *action = Some(ChartCtxAction::SetBorderWidthPt(pt));
                *keep_open = true;
            }
        }
    });
}

fn draw_mini_size_popover(
    ui: &mut egui::Ui,
    view: &ChartCtxMenuView<'_>,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    let ch = view.chart;
    let is_free = ch.placement.is_free();
    let (w_emu, h_emu) = view.size_emu;

    ui.horizontal(|ui| {
        ui_kit::dialog_section_title(ui, pick("尺寸与比例", "Size & Ratio"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui_kit::dialog_chip(ui, view.size_unit == ChartSizeUnit::Px, "px", false, 19.0, "")
                .clicked()
            {
                *action = Some(ChartCtxAction::SetSizeUnit(ChartSizeUnit::Px));
                *keep_open = true;
            }
            if ui_kit::dialog_chip(ui, view.size_unit == ChartSizeUnit::Cm, "cm", false, 19.0, "")
                .clicked()
            {
                *action = Some(ChartCtxAction::SetSizeUnit(ChartSizeUnit::Cm));
                *keep_open = true;
            }
        });
    });
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if ui_kit::dialog_chip(ui, is_free, pick("自由尺寸", "Free Size"), false, 22.0, "")
            .clicked()
            && !is_free
        {
            *action = Some(ChartCtxAction::SetPlacementFree(true));
            *keep_open = true;
        }
        if ui_kit::dialog_chip(
            ui,
            !is_free,
            pick("贴合单元格", "Fit to Cells"),
            false,
            22.0,
            "",
        )
        .clicked()
            && is_free
        {
            *action = Some(ChartCtxAction::SetPlacementFree(false));
            *keep_open = true;
        }
        if is_free && ui_kit::small_action(ui, pick("对齐网格", "Snap Grid")).clicked() {
            *action = Some(ChartCtxAction::SnapToGrid);
            *keep_open = true;
        }
    });
    ui.add_space(6.0);
    let cur_ratio = (w_emu.max(1) as f64) / (h_emu.max(1) as f64);
    ui.horizontal_wrapped(|ui| {
        for &(num, den, label) in CHART_ASPECT_PRESETS {
            let target = num as f64 / den as f64;
            let active = is_free && ((cur_ratio - target) / target).abs() <= 0.015;
            if ui_kit::dialog_chip(ui, active, label, false, 21.0, "").clicked() {
                *action = Some(ChartCtxAction::ApplyAspectRatio(num, den));
                *keep_open = true;
            }
        }
    });
    ui.add_space(4.0);
    let mut lock = ch.lock_aspect;
    if ui_kit::checkbox(ui, &mut lock, pick("锁定纵横比", "Lock aspect ratio")).changed() {
        *action = Some(ChartCtxAction::SetLockAspect(lock));
        *keep_open = true;
    }
    ui.add_space(4.0);
    let ratio_str = format_chart_ratio_label(w_emu, h_emu);
    let summary = format!(
        "{:.2} × {:.2} cm · {:.0} × {:.0} px · {ratio_str}",
        ChartPlacement::emu_to_cm(w_emu),
        ChartPlacement::emu_to_cm(h_emu),
        ChartPlacement::emu_to_px(w_emu),
        ChartPlacement::emu_to_px(h_emu),
    );
    ui.label(egui::RichText::new(summary).size(11.0).color(pal.text_weak));
}

pub(crate) fn draw_color_swatch_grid(
    ui: &mut egui::Ui,
    pal: theme::ThemePalette,
    swatches: &[([u8; 3], &str, &str)],
    selected: Option<[u8; 3]>,
    mut on_pick: impl FnMut([u8; 3]),
) {
    let cols = 6usize;
    let gap = 5.0_f32;
    let cell = ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).clamp(24.0, 34.0);
    for row in swatches.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &(c, zh, en_lbl) in row {
                let is_sel = selected == Some(c);
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(cell), Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let fill = rgb(c);
                ui.painter().rect_filled(r, 4.0, fill);
                ui.painter().rect_stroke(
                    r,
                    4.0,
                    if is_sel {
                        Stroke::new(2.0_f32, pal.accent)
                    } else if resp.hovered() {
                        Stroke::new(1.4_f32, pal.accent_border())
                    } else {
                        Stroke::new(1.0_f32, pal.card_border)
                    },
                    egui::StrokeKind::Inside,
                );
                if is_sel {
                    let lum = c[0] as u32 * 299 + c[1] as u32 * 587 + c[2] as u32 * 114;
                    let tick_col = if lum < 140_000 { Color32::WHITE } else { Color32::from_rgb(17, 24, 39) };
                    let ctr = r.center();
                    ui.painter().add(egui::Shape::line(
                        vec![
                            Pos2::new(ctr.x - 4.0, ctr.y),
                            Pos2::new(ctr.x - 1.0, ctr.y + 3.2),
                            Pos2::new(ctr.x + 4.5, ctr.y - 3.2),
                        ],
                        Stroke::new(1.8_f32, tick_col),
                    ));
                }
                let tip = pick(zh, en_lbl);
                ui_kit::a11y_name(&resp, tip, true, Some(is_sel));
                ui_kit::focus_ring(ui, &resp, r, 4.0);
                if resp.on_hover_text(tip).clicked() {
                    on_pick(c);
                }
            }
        });
        ui.add_space(4.0);
    }
}

// =============================================================================
// 7 个二级飞出子菜单实现
// =============================================================================

fn draw_submenu_change_type(
    ui: &mut egui::Ui,
    w: f32,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
) {
    ui_kit::dialog_section_title(ui, pick("一键切换图表类型", "Switch Chart Type"));
    ui.add_space(4.0);
    egui::ScrollArea::vertical()
        .id_salt("chart_ctx_kind_scroll")
        .max_height(330.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width((w - 6.0).max(160.0));
            for (cat_name, kinds) in CHART_CATEGORIES {
                ui.label(
                    egui::RichText::new(chart_category_label(cat_name))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                ui.horizontal_wrapped(|ui| {
                    for &k in *kinds {
                        let active = ch.kind == k;
                        if ui_kit::dialog_chip(ui, active, chart_kind_label(k), false, 22.0, "")
                            .clicked()
                            && !active
                        {
                            *action = Some(ChartCtxAction::ChangeKind(k));
                        }
                    }
                });
                ui.add_space(4.0);
            }
        });
}

fn draw_submenu_elements(
    ui: &mut egui::Ui,
    w: f32,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    let caps = chart_label_capabilities(ch);
    ui_kit::dialog_section_title(ui, pick("快速开关图表元素", "Chart Elements"));
    ui.add_space(4.0);

    let mut has_title = !ch.title.is_empty();
    if ui_kit::checkbox(ui, &mut has_title, pick("图表标题", "Chart Title")).changed() {
        *action = Some(ChartCtxAction::ToggleTitle);
        *keep_open = true;
    }
    if caps.supports_value {
        let mut show_labels = ch.show_labels
            || ch.label_opts.show_cat
            || ch.label_opts.show_ser
            || ch.label_opts.show_pct;
        if ui_kit::checkbox(ui, &mut show_labels, pick("数据标签", "Data Labels")).changed() {
            *action = Some(ChartCtxAction::ToggleLabels);
            *keep_open = true;
        }
    }
    let mut legend = ch.legend;
    if ui_kit::checkbox(ui, &mut legend, pick("图例", "Legend")).changed() {
        *action = Some(ChartCtxAction::ToggleLegend);
        *keep_open = true;
    }
    if ch.legend {
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            for (code, zh, en_lbl) in [
                ("r", "右", "Right"),
                ("t", "顶", "Top"),
                ("b", "底", "Bottom"),
                ("l", "左", "Left"),
            ] {
                let active = ch.legend_pos == code || (code == "r" && ch.legend_pos.is_empty());
                if ui_kit::dialog_chip(ui, active, pick(zh, en_lbl), false, 19.0, "").clicked()
                    && !active
                {
                    *action = Some(ChartCtxAction::SetLegendPos(code));
                    *keep_open = true;
                }
            }
        });
    }
    if cartesian_kind(ch.kind) {
        let mut grid = ch.y_axis.show_major_grid;
        if ui_kit::checkbox(ui, &mut grid, pick("主要网格线", "Primary Gridlines")).changed() {
            *action = Some(ChartCtxAction::ToggleMajorGrid);
            *keep_open = true;
        }
    }
    if trendline_capable_kind(ch.kind) {
        let mut has_tl = ch.series.iter().any(|s| !s.trendlines.is_empty());
        if ui_kit::checkbox(ui, &mut has_tl, pick("趋势线", "Trendline")).changed() {
            *action = Some(ChartCtxAction::ToggleTrendline);
            *keep_open = true;
        }
    }
    if cartesian_kind(ch.kind) {
        let mut extrema = ch.analytics.highlight_extrema;
        if ui_kit::checkbox(ui, &mut extrema, pick("高低极值标注", "Highlight Extrema")).changed() {
            *action = Some(ChartCtxAction::ToggleExtrema);
            *keep_open = true;
        }
        let mut growth = ch.analytics.show_growth_badge;
        if ui_kit::checkbox(ui, &mut growth, pick("首末增长率徽章", "Growth Badge")).changed() {
            *action = Some(ChartCtxAction::ToggleGrowthBadge);
            *keep_open = true;
        }
    }
    draw_menu_sep(ui, pal);
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("编辑标题与副标题…", "Edit Title & Subtitle…"),
        false,
        true,
        Some(ui_icons::Icon::RichText),
    ) {
        *action = Some(ChartCtxAction::EditTitleModal);
        *keep_open = false;
    }
}

fn draw_submenu_typography(
    ui: &mut egui::Ui,
    w: f32,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
) {
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("编辑标题与副标题…", "Edit Title & Subtitle…"),
        false,
        true,
        Some(ui_icons::Icon::RichText),
    ) {
        *action = Some(ChartCtxAction::EditTitleModal);
    }
    draw_menu_sep(ui, pal);
    let cur = ch.style.effective_font_scale_pct();
    for &(pct, zh, en_lbl) in CHART_FONT_SCALE_PRESETS {
        if draw_sub_item(ui, w, pal, pick(zh, en_lbl), cur == pct, true, None) {
            *action = Some(ChartCtxAction::SetFontScalePct(pct));
        }
    }
}

fn draw_submenu_export_image(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
) {
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("复制为高清图片", "Copy as Picture"),
        false,
        true,
        Some(ui_icons::Icon::PastePic),
    ) {
        *action = Some(ChartCtxAction::CopyAsPicture);
    }
    draw_menu_sep(ui, pal);
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("另存为高清图片 (PNG 2×)…", "Save as PNG (2× HD)…"),
        false,
        true,
        Some(ui_icons::Icon::Image),
    ) {
        *action = Some(ChartCtxAction::ExportPng(192));
    }
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("另存为超清图片 (PNG 3×)…", "Save as PNG (3× Ultra)…"),
        false,
        true,
        Some(ui_icons::Icon::Image),
    ) {
        *action = Some(ChartCtxAction::ExportPng(288));
    }
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("另存为无损矢量图 (SVG)…", "Save as Vector SVG…"),
        false,
        true,
        Some(ui_icons::Icon::PdfExport),
    ) {
        *action = Some(ChartCtxAction::ExportSvg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_submenu_templates(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    can_edit_content: bool,
    disabled_tip: &str,
    templates: &[ChartTemplate],
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("另存为样式模板…", "Save as Chart Template…"),
        false,
        true,
        Some(ui_icons::Icon::Plus),
    ) {
        *action = Some(ChartCtxAction::OpenSaveTemplateModal);
    }
    draw_menu_sep(ui, pal);
    if templates.is_empty() {
        ui.label(
            egui::RichText::new(pick(
                "暂无已保存模板。保存后可一键复用配色、背景、轮廓与尺寸比例。",
                "No saved templates yet. Save once to reuse styling & ratio across charts.",
            ))
            .size(11.0)
            .color(pal.text_weak),
        );
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("chart_ctx_tpl_scroll")
        .max_height(220.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width((w - 4.0).max(160.0));
            for tpl in templates {
                ui.horizontal(|ui| {
                    let row_w = (w - 30.0).max(120.0);
                    let (r, resp) = ui.allocate_exact_size(
                        Vec2::new(row_w, 25.0),
                        if can_edit_content {
                            Sense::click()
                        } else {
                            Sense::hover()
                        },
                    );
                    if can_edit_content && resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        ui.painter().rect_filled(r, 4.0, pal.hover);
                    }
                    let spec = chart_view::effective_chart_theme_for_id(
                        tpl.style.theme,
                        tpl.style.transparent_bg,
                    );
                    ui.painter().circle_filled(
                        Pos2::new(r.left() + 11.0, r.center().y),
                        4.0,
                        rgb(spec.palette[0]),
                    );
                    ui.painter().text(
                        Pos2::new(r.left() + 22.0, r.center().y),
                        Align2::LEFT_CENTER,
                        &tpl.name,
                        FontId::proportional(12.0),
                        if can_edit_content { pal.text } else { pal.text_muted },
                    );
                    let resp = if !can_edit_content && !disabled_tip.is_empty() {
                        resp.on_hover_text(disabled_tip)
                    } else {
                        resp.on_hover_text(pick("点击套用此图表模板", "Click to apply template"))
                    };
                    if can_edit_content && resp.clicked() {
                        *action = Some(ChartCtxAction::ApplyTemplate(tpl.name.clone()));
                    }
                    if ui_kit::close_icon_button(ui, pick("删除模板", "Delete template")).clicked() {
                        *action = Some(ChartCtxAction::DeleteTemplate(tpl.name.clone()));
                        *keep_open = true;
                    }
                });
            }
        });
}

fn draw_submenu_move_sheet(
    ui: &mut egui::Ui,
    w: f32,
    pal: theme::ThemePalette,
    active_sheet_idx: usize,
    sheet_names: &[String],
    in_collab_room: bool,
    action: &mut Option<ChartCtxAction>,
) {
    let mut any_other = false;
    egui::ScrollArea::vertical()
        .id_salt("chart_ctx_move_sheet_scroll")
        .max_height(240.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width((w - 4.0).max(150.0));
            for (idx, name) in sheet_names.iter().enumerate() {
                let is_cur = idx == active_sheet_idx;
                if !is_cur {
                    any_other = true;
                }
                let lbl = if is_cur {
                    if is_en() {
                        format!("{name} (current)")
                    } else {
                        format!("{name}（当前）")
                    }
                } else {
                    name.clone()
                };
                if draw_sub_item(ui, (w - 4.0).max(150.0), pal, &lbl, is_cur, !is_cur, None) {
                    *action = Some(ChartCtxAction::MoveToSheet(idx));
                }
            }
        });
    if !any_other {
        ui.label(
            egui::RichText::new(pick(
                "当前工作簿仅有一张工作表",
                "Only one worksheet in this workbook",
            ))
            .size(11.0)
            .color(pal.text_weak),
        );
    }
    draw_menu_sep(ui, pal);
    let can_new = !in_collab_room;
    let new_lbl = if can_new {
        pick("新建工作表并移入", "Move to New Worksheet")
    } else {
        pick("新建工作表并移入（离线可用）", "New Sheet (Offline Only)")
    };
    if draw_sub_item(
        ui,
        w,
        pal,
        new_lbl,
        false,
        can_new,
        Some(ui_icons::Icon::Plus),
    ) {
        *action = Some(ChartCtxAction::MoveToNewSheet);
    }
}

fn draw_submenu_arrange(
    ui: &mut egui::Ui,
    w: f32,
    ch: &Chart,
    pal: theme::ThemePalette,
    action: &mut Option<ChartCtxAction>,
    keep_open: &mut bool,
) {
    if draw_sub_item(ui, w, pal, pick("置于顶层", "Bring to Front"), false, true, None) {
        *action = Some(ChartCtxAction::BringToFront);
    }
    if draw_sub_item(ui, w, pal, pick("置于底层", "Send to Back"), false, true, None) {
        *action = Some(ChartCtxAction::SendToBack);
    }
    if draw_sub_item(ui, w, pal, pick("顺时针旋转 90°", "Rotate Right 90°"), false, true, None) {
        *action = Some(ChartCtxAction::Rotate90Cw);
    }
    let rotated = ch.rotation.rem_euclid(360 * 60_000) != 0;
    if draw_sub_item(ui, w, pal, pick("复位旋转 (0°)", "Reset Rotation (0°)"), false, rotated, None) {
        *action = Some(ChartCtxAction::ResetRotation);
    }
    draw_menu_sep(ui, pal);
    let is_free = ch.placement.is_free();
    if draw_sub_item(ui, w, pal, pick("自由尺寸（不随单元格变形）", "Free Size"), is_free, true, None)
        && !is_free
    {
        *action = Some(ChartCtxAction::SetPlacementFree(true));
        *keep_open = true;
    }
    if draw_sub_item(ui, w, pal, pick("贴合单元格（随行列拉伸）", "Fit to Cells"), !is_free, true, None)
        && is_free
    {
        *action = Some(ChartCtxAction::SetPlacementFree(false));
        *keep_open = true;
    }
    if draw_sub_item(ui, w, pal, pick("对齐到单元格网格", "Snap to Cell Grid"), false, is_free, None) {
        *action = Some(ChartCtxAction::SnapToGrid);
    }
    if draw_sub_item(
        ui,
        w,
        pal,
        pick("锁定纵横比", "Lock Aspect Ratio"),
        ch.lock_aspect,
        true,
        None,
    ) {
        *action = Some(ChartCtxAction::SetLockAspect(!ch.lock_aspect));
        *keep_open = true;
    }
}

/// 另存为图表样式模板弹窗的结果。
pub(crate) enum SaveTemplateModalOutcome {
    KeepOpen,
    Cancel,
    Confirm { name: String, include_size: bool },
}

/// 渲染「另存为图表模板」模态弹窗（严格复用 `ui_kit::window` / `singleline_edit` / `footer_ok_cancel`）。
pub(crate) fn draw_save_template_modal(
    ctx: &egui::Context,
    modal: &mut ChartTemplateSaveModal,
) -> SaveTemplateModalOutcome {
    let pal = theme::palette();
    let en = is_en();
    let mut open = true;
    let mut save = false;
    let mut cancel = false;

    ui_kit::window(
        ctx,
        pick("另存为图表模板", "Save as Chart Template"),
        if en { 380.0_f32 } else { 360.0_f32 },
    )
    .collapsible(false)
    .open(&mut open)
    .show(ctx, |ui| {
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(pick(
                    "保存当前图表的配色主题、卡片填充、轮廓、字号、标签与图例样式，便于后续一键复用。",
                    "Save theme, card fill, outline, font scale, labels, and legend for one-click reuse.",
                ))
                .size(11.0)
                .color(pal.text_weak),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(pick("模板名称", "Name"));
                let r = ui_kit::singleline_edit(ui, &mut modal.name, |te| {
                    te.desired_width(230.0)
                        .hint_text(pick("如：月报深蓝 16:9", "e.g. Executive 16:9"))
                });
                ui_kit::autofocus(ui, &r);
                if ui_kit::text_edit_enter_submitted(ui, &r) {
                    save = true;
                }
            });
            ui.add_space(6.0);
            ui_kit::checkbox(
                ui,
                &mut modal.include_size,
                pick("同时保存尺寸模式与固定长宽", "Also save size mode & dimensions"),
            );
            if let Some(err) = &modal.error {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(err).size(11.0).color(pal.err_fg));
            }
        });
        let can_ok = !modal.name.trim().is_empty();
        let (ok_c, cancel_c) = ui_kit::footer_ok_cancel(
            ui,
            pick("保存模板", "Save"),
            can_ok,
            pick("取消", "Cancel"),
        );
        if ok_c {
            save = true;
        }
        if cancel_c {
            cancel = true;
        }
    });

    if save {
        SaveTemplateModalOutcome::Confirm {
            name: modal.name.trim().to_owned(),
            include_size: modal.include_size,
        }
    } else if cancel || !open {
        SaveTemplateModalOutcome::Cancel
    } else {
        SaveTemplateModalOutcome::KeepOpen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn sample_template(name: &str) -> ChartTemplate {
        let ch = sheetcore::charts::Chart::default();
        ChartTemplate::from_chart(name.into(), &ch, false)
    }

    #[test]
    fn chart_templates_atomic_save_keeps_existing_on_lock_or_corruption_and_leaves_no_tmp() {
        let _env = TestEnv::new("chart-templates-atomic");
        let path = templates_file_path().expect("templates file path");
        let dir = path.parent().expect("templates dir");

        let list1 = save_chart_template(sample_template("模板A")).expect("save A");
        assert_eq!(list1.len(), 1);
        let list2 = save_chart_template(sample_template("模板B")).expect("save B");
        assert_eq!(list2.len(), 2);
        let names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["chart-templates.json"], "no leftover tmp files");
        let before_bytes = std::fs::read(&path).unwrap();

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Hold the target without delete-sharing so replacement fails after retries;
            // the original file must stay intact (never removed before rename) and no tmp left.
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only (blocks rename/delete)
                .open(&path)
                .unwrap();
            let err = save_chart_template(sample_template("模板C"));
            assert!(err.is_err(), "locked chart-templates.json must fail cleanly");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                before_bytes,
                "failed save must never delete or corrupt existing chart templates"
            );
            let names_after_fail: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(names_after_fail, vec!["chart-templates.json"]);
            drop(held);

            // Brief transient lock (~60ms) succeeds via `atomic_file::write_retrying`.
            let held_brief = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                drop(held_brief);
            });
            let list3 = save_chart_template(sample_template("模板C")).expect("retry succeeds");
            release.join().unwrap();
            assert_eq!(list3.len(), 3);
        }

        // Corrupted JSON must NOT be silently treated as empty and overwritten on save/delete.
        std::fs::write(&path, b"{broken").unwrap();
        assert!(load_chart_templates().is_empty(), "UI read gracefully returns empty");
        assert!(save_chart_template(sample_template("模板D")).is_err());
        assert!(delete_chart_template("模板A").is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{broken",
            "corrupted file must remain untouched rather than being wiped"
        );
    }
}
