//! 现代化超越 Excel 的 Chart Studio 交互界面：
//! - 智能新建图表向导（自动框选当前数据区 + 数据画像分析 + Top-N 场景化推荐 + 22 种全图型库 + 实时 GPU 交互预览 + 8 套主题 + 无需先保存文件）
//! - 右侧可停靠非模态「Chart Studio 设计器」（外观/数据/坐标轴/标签/分析五大页签，实时 WYSIWYG 联动画布，全操作一步可撤销/重做）
//! - 选中图表自动在工作表网格上用系列颜色高亮源数据区域（分类区/系列名/数值区/气泡体量区）
//! - 图表右键/悬浮条快捷操作（主题切换/行列互换/数据标签/趋势线/设计器/高清矢量 SVG 导出/克隆/删除）
//! - 图表双击标题快速重命名弹窗与全内存可撤销图表管理器

use crate::i18n::{is_en, pick};
use crate::sheet_edit_target::SheetEditTarget;
use crate::ui_kit::PickField;
use crate::{cell_name, chart_view, ui_kit, SheetApp};
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::chart_engine::{
    analyze_selection, build_smart_chart, chart_control_capabilities, chart_has_visible_data_labels,
    chart_label_capabilities,
    clear_all_data_labels, effective_label_position, enable_default_data_labels,
    pie_labels_use_callout, series_rgb, switch_row_column, ChartRecommendation, SelectionProfile,
};
use sheetcore::charts::{
    AxisConfig, BlankPolicy, Chart, ChartKind, ChartNameSource, ChartPlacement, ChartThemeId,
    EMU_PER_CM, EMU_PER_PX, ErrorBar, ErrorBarDir, ErrorBarKind, LineDash, MAX_CHART_H_EMU,
    MAX_CHART_W_EMU, MIN_CHART_H_EMU, MIN_CHART_W_EMU, MarkerStyle, RefLineAxis, RefLineMode,
    ReferenceLine, Series, Trendline, TrendlineKind,
};
use sheetcore::model::SharedList;
use sheetcore::undo::ChartUndoEdit;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChartStudioTab {
    #[default]
    Style,
    Data,
    Axes,
    Labels,
    Analytics,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChartAxisTab {
    #[default]
    YPrimary,
    YSecondary,
    X,
}

fn shift_chart_anchor_in_bounds(
    anchor: (u32, u32, u32, u32),
    step_r: i32,
    step_c: i32,
) -> (u32, u32, u32, u32) {
    let max_r = sheetcore::sync::MAX_ROWS - 1;
    let max_c = sheetcore::sync::MAX_COLS - 1;
    let dr = anchor.2.saturating_sub(anchor.0).min(max_r);
    let dc = anchor.3.saturating_sub(anchor.1).min(max_c);
    let max_r0 = max_r.saturating_sub(dr);
    let max_c0 = max_c.saturating_sub(dc);
    let r0 = (i64::from(anchor.0) + i64::from(step_r)).clamp(0, i64::from(max_r0)) as u32;
    let c0 = (i64::from(anchor.1) + i64::from(step_c)).clamp(0, i64::from(max_c0)) as u32;
    (r0, c0, r0 + dr, c0 + dc)
}

fn chart_anchor_collides(ch: &Chart, existing: &[Chart]) -> bool {
    existing.iter().any(|c| {
        if ch.placement.is_free() && c.placement.is_free() {
            c.anchor.0 == ch.anchor.0
                && c.anchor.1 == ch.anchor.1
                && c.placement == ch.placement
        } else {
            c.anchor == ch.anchor
        }
    })
}

fn resolve_non_overlapping_chart_anchor(ch: &mut Chart, existing: &[Chart]) {
    let max_r = sheetcore::sync::MAX_ROWS - 1;
    let max_c = sheetcore::sync::MAX_COLS - 1;
    let dr = ch.anchor.2.saturating_sub(ch.anchor.0).min(max_r);
    let dc = ch.anchor.3.saturating_sub(ch.anchor.1).min(max_c);
    let max_r0 = max_r.saturating_sub(dr);
    let max_c0 = max_c.saturating_sub(dc);
    let base_r0 = ch.anchor.0.min(max_r0);
    let base_c0 = ch.anchor.1.min(max_c0);
    ch.anchor = (base_r0, base_c0, base_r0 + dr, base_c0 + dc);
    if !chart_anchor_collides(ch, existing) {
        return;
    }
    let limit = existing.len().saturating_add(1);
    let mut cur = ch.anchor;
    for _ in 0..limit {
        let next_r = cur.0.saturating_add(2);
        let next_c = cur.1.saturating_add(1);
        if next_r > max_r0 || next_c > max_c0 {
            break;
        }
        cur = (next_r, next_c, next_r + dr, next_c + dc);
        ch.anchor = cur;
        if !chart_anchor_collides(ch, existing) {
            return;
        }
    }
    for (sr, sc) in [
        (-2i32, -1i32),
        (2, -1),
        (-2, 1),
        (0, -1),
        (-2, 0),
        (0, 1),
        (2, 0),
        (-1, 0),
        (1, 0),
    ] {
        let mut cand = (base_r0, base_c0, base_r0 + dr, base_c0 + dc);
        for _ in 0..limit {
            let next_r = i64::from(cand.0) + i64::from(sr);
            let next_c = i64::from(cand.1) + i64::from(sc);
            if next_r < 0
                || next_r > i64::from(max_r0)
                || next_c < 0
                || next_c > i64::from(max_c0)
            {
                break;
            }
            let nr = next_r as u32;
            let nc = next_c as u32;
            cand = (nr, nc, nr + dr, nc + dc);
            ch.anchor = cand;
            if !chart_anchor_collides(ch, existing) {
                return;
            }
        }
    }
}

/// 图表尺寸显示与输入单位（支持厘米 `cm` 与像素 `px` 一键切换，96 DPI: 1 cm = 360000 EMU）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChartSizeUnit {
    #[default]
    Cm,
    Px,
}

pub(crate) const CHART_ASPECT_PRESETS: &[(u32, u32, &str)] = &[
    (16, 9, "16:9"),
    (4, 3, "4:3"),
    (3, 2, "3:2"),
    (1, 1, "1:1"),
    (2, 1, "2:1"),
];

pub(crate) fn format_chart_ratio_label(w_emu: i64, h_emu: i64) -> String {
    let w = w_emu.max(1) as f64;
    let h = h_emu.max(1) as f64;
    let r = w / h;
    for &(n, d, label) in [
        (16u32, 9u32, "16:9"),
        (16, 10, "16:10"),
        (4, 3, "4:3"),
        (3, 2, "3:2"),
        (1, 1, "1:1"),
        (2, 1, "2:1"),
        (3, 4, "3:4"),
        (9, 16, "9:16"),
    ]
    .iter()
    {
        let target = n as f64 / d as f64;
        if ((r - target) / target).abs() <= 0.015 {
            return label.to_string();
        }
    }
    format!("{r:.2}:1")
}

pub(crate) fn format_chart_size_hud(w_emu: i64, h_emu: i64, unit: ChartSizeUnit) -> String {
    let ratio = format_chart_ratio_label(w_emu, h_emu);
    match unit {
        ChartSizeUnit::Cm => format!(
            "{:.2} × {:.2} cm ({ratio})",
            ChartPlacement::emu_to_cm(w_emu),
            ChartPlacement::emu_to_cm(h_emu)
        ),
        ChartSizeUnit::Px => format!(
            "{:.0} × {:.0} px ({ratio})",
            ChartPlacement::emu_to_px(w_emu),
            ChartPlacement::emu_to_px(h_emu)
        ),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChartCreateWizard {
    pub source_sheet_idx: usize,
    pub source_sheet_name: String,
    pub source_rect: (u32, u32, u32, u32),
    pub source_text: String,
    source_sheet_id: u64,
    pub profile: SelectionProfile,
    pub recs: Vec<ChartRecommendation>,
    pub selected_kind: ChartKind,
    pub switch_row_col: bool,
    pub theme: ChartThemeId,
    pub title: String,
    pub subtitle: String,
    pub highlight_extrema: bool,
    pub show_growth_badge: bool,
    pub show_summary_bar: bool,
    pub gallery_cat: usize,
    /// 新建图表定位预设：0 = 自由 16:9（默认），1 = 自由 4:3，2 = 自由 1:1，3 = 贴合单元格
    pub placement_preset: u8,
    pub pivot_id: Option<u64>,
    pub pivot_source: String,
    pub preview_chart: Chart,
}

// 表和图表的下标都可能被复用。ChartUid 的 PartialEq 用于内容比较，身份必须取 raw()。
#[derive(PartialEq, Eq, Hash)]
struct ChartSourceKey {
    doc_uid: u64,
    sheet_id: u64,
    chart_uid: u64,
    // 即使对象未切换，撤销、重做或重命名也可能改变引用。
    range: String,
}

/// A grid click normally clears Chart Studio. Keep the editor binding and
/// draft until the picker returns to the original sheet.
pub(crate) struct ChartPickState {
    key: ChartSourceKey,
    revision: u64,
    chart: usize,
    series: usize,
    chart_tab: bool,
    transposed: bool,
    draft: String,
    dirty: bool,
    picked: Option<SheetEditTarget>,
}

fn studio_hidden_categories(chart: &Chart) -> usize {
    chart.active_hidden_category_count()
}

fn studio_custom_error_bars(chart: &Chart, series: usize) -> bool {
    chart.series.get(series).is_some_and(|s| !s.raw_custom_err_bars.is_empty())
}

fn toggle_waterfall_total(chart: &mut Chart, index: usize, currently_total: bool) -> bool {
    if chart.kind != ChartKind::Waterfall { return false; }
    let opts = &mut chart.analytics;
    opts.waterfall_totals.retain(|&i| i != index);
    opts.waterfall_deltas.retain(|&i| i != index);
    if currently_total {
        opts.waterfall_deltas.push(index);
    } else {
        opts.waterfall_totals.push(index);
    }
    true
}


/// Rebind data while retaining series settings. Match surviving columns/rows
/// first, then fall back to series order for a move to a different range.
/// Never reuse one series twice.
pub(crate) fn rebind_chart_data(chart: &mut Chart, mut rebuilt: Chart) -> bool {
    if rebuilt.series.is_empty() || chart.source_range == rebuilt.source_range {
        return false;
    }
    let origin = |series: &Series| {
        sheetcore::charts::parse_ref_rect(&series.val_ref)
            .map(|(sheet, (row, col, _, _))| (sheet, row, col))
    };
    let mut locations = std::collections::HashMap::new();
    for (i, series) in chart.series.iter().enumerate() {
        if let Some(key) = origin(series) {
            locations.entry(key).or_insert(i);
        }
    }
    let mut reserved = vec![false; chart.series.len()];
    let matched: Vec<_> = rebuilt.series.iter().map(|series| {
        let i = locations.remove(&origin(series)?)?;
        reserved[i] = true;
        Some(i)
    }).collect();
    for (i, (next, matched)) in rebuilt.series.iter_mut().zip(matched).enumerate() {
        let Some(old) = matched.or_else(|| (reserved.get(i) == Some(&false)).then_some(i)) else {
            continue;
        };
        let data = std::mem::take(next);
        *next = Series {
            name: data.name,
            name_ref: data.name_ref,
            cat_ref: data.cat_ref,
            val_ref: data.val_ref,
            size_ref: data.size_ref,
            cats: data.cats,
            vals: data.vals,
            xv: data.xv,
            sizes: data.sizes,
            source_hidden: data.source_hidden,
            ..std::mem::take(&mut chart.series[old])
        };
    }
    chart.series = rebuilt.series;
    chart.source_range = rebuilt.source_range;
    chart.hidden_categories.clear();
    true
}

const MAX_CHART_REFRESH_CACHE_SHEETS: usize = 8;

/// Per-sheet chart live-refresh cache retained across sheet/tab switches (bounded LRU by
/// `(doc_uid, sheet.identity)`). Snapshots inside `source_snaps` are keyed by referenced
/// sheet `identity` rather than `sheet_idx` so sheet insertions/reorders never misattribute.
struct SheetChartRefreshCache {
    data_fp: u64,
    chart_meta_fp: u64,
    source_snaps: std::collections::HashMap<u64, (sheetcore::Sheet, (u64, u64, u64))>,
    styles: Option<sheetcore::style::StyleTable>,
    lru_tick: u64,
}

/// Lightweight metadata row used by `draw_modern_chart_manager` so rendering the Chart
/// Manager dialog never deep-clones series point arrays or holds an extra `SharedList` Arc.
struct ChartManagerRow {
    kind: ChartKind,
    title: String,
    series_len: usize,
    anchor: (u32, u32, u32, u32),
    placement: ChartPlacement,
    is_chartex: bool,
}

/// 图表筛选器草稿状态（支持多选勾选、全选/半选三态、名称页签切换，点「应用」后一次提交可撤销）
#[derive(Clone, Debug)]
pub(crate) struct ChartFilterDraft {
    /// 0 = 数值（系列与类别筛选），1 = 名称（系列/类别名称自动或无）
    pub tab: u8,
    pub series_expanded: bool,
    pub cats_expanded: bool,
    pub search_query: String,
    /// 各系列勾选态（true = 显示，false = 隐藏），长度与 chart.series 对齐
    pub series_checked: Vec<bool>,
    /// 隐藏的 0-based 类别下标（保持升序去重）
    pub hidden_categories: Vec<usize>,
    pub series_name_mode: ChartNameSource,
    pub cat_name_mode: ChartNameSource,
}

impl ChartFilterDraft {
    pub(crate) fn from_chart(ch: &Chart) -> Self {
        let cat_count = ch.category_count();
        let mut hidden_categories: Vec<usize> = ch
            .hidden_categories
            .iter()
            .copied()
            .filter(|&i| i < cat_count)
            .collect();
        hidden_categories.sort_unstable();
        hidden_categories.dedup();
        Self {
            tab: 0,
            series_expanded: true,
            cats_expanded: true,
            search_query: String::new(),
            series_checked: ch.series.iter().map(|s| !s.hidden).collect(),
            hidden_categories,
            series_name_mode: ch.series_name_mode,
            cat_name_mode: ch.cat_name_mode,
        }
    }

    pub(crate) fn is_cat_hidden(&self, idx: usize) -> bool {
        self.hidden_categories.binary_search(&idx).is_ok()
    }

    pub(crate) fn set_cat_hidden(&mut self, idx: usize, hidden: bool) {
        match (self.hidden_categories.binary_search(&idx), hidden) {
            (Ok(pos), false) => {
                self.hidden_categories.remove(pos);
            }
            (Err(pos), true) => {
                self.hidden_categories.insert(pos, idx);
            }
            _ => {}
        }
    }

    pub(crate) fn normalize_for_chart(&mut self, ch: &Chart) {
        if self.series_checked.len() < ch.series.len() {
            for s in &ch.series[self.series_checked.len()..] {
                self.series_checked.push(!s.hidden);
            }
        } else if self.series_checked.len() > ch.series.len() {
            self.series_checked.truncate(ch.series.len());
        }
        let cat_count = ch.category_count();
        self.hidden_categories.retain(|&i| i < cat_count);
        self.hidden_categories.sort_unstable();
        self.hidden_categories.dedup();
    }

    pub(crate) fn differs_from(&self, ch: &Chart) -> bool {
        if self.series_name_mode != ch.series_name_mode || self.cat_name_mode != ch.cat_name_mode {
            return true;
        }
        if ch
            .series
            .iter()
            .enumerate()
            .any(|(i, s)| self.series_checked.get(i).copied().unwrap_or(!s.hidden) == s.hidden)
        {
            return true;
        }
        let cat_count = ch.category_count();
        let mut cur_hidden: Vec<usize> = ch
            .hidden_categories
            .iter()
            .copied()
            .filter(|&i| i < cat_count)
            .collect();
        cur_hidden.sort_unstable();
        cur_hidden.dedup();
        let mut next_hidden: Vec<usize> = self
            .hidden_categories
            .iter()
            .copied()
            .filter(|&i| i < cat_count)
            .collect();
        next_hidden.sort_unstable();
        next_hidden.dedup();
        cur_hidden != next_hidden
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ChartPopoverBody {
    Elements,
    Styles,
    Filter(ChartFilterDraft),
}

#[derive(Clone, Debug)]
pub(crate) struct ChartPopoverState {
    pub chart_idx: usize,
    pub chart_uid: u64,
    pub anchor_rect: Rect,
    pub opened_pass: u64,
    pub body: ChartPopoverBody,
}

impl ChartPopoverState {
    pub(crate) fn kind(&self) -> chart_view::ChartSidePopoverKind {
        match self.body {
            ChartPopoverBody::Elements => chart_view::ChartSidePopoverKind::Elements,
            ChartPopoverBody::Styles => chart_view::ChartSidePopoverKind::Styles,
            ChartPopoverBody::Filter(_) => chart_view::ChartSidePopoverKind::Filter,
        }
    }
}

pub(crate) struct ChartStudioState {
    pub wizard: Option<ChartCreateWizard>,
    pub active_tab: ChartStudioTab,
    pub axis_tab: ChartAxisTab,
    pub size_unit: ChartSizeUnit,
    pub selected_series: usize,
    pub source_edit_buf: String,
    source_edit_key: Option<ChartSourceKey>,
    picked_source: Option<SheetEditTarget>,
    source_edit_revision: u64,
    pub source_edit_dirty: bool,
    pub axis_bounds_warn: bool,
    pub new_ref_label: String,
    pub new_ref_val: String,
    pub new_ref_low: String,
    pub new_ref_high: String,
    pub new_ref_color: [u8; 3],
    pub new_tl_kind: usize,
    pub new_tl_poly_order: u8,
    pub new_tl_ma_period: u8,
    pub new_tl_forward: String,
    pub new_tl_backward: String,
    pub inline_title_modal: Option<crate::canvas_objects::ObjectDraft<(String, String)>>,
    pub last_refresh_sig: (u64, u64, u64, usize, u64),
    sheet_refresh_cache: std::collections::HashMap<(u64, u64), SheetChartRefreshCache>,
    refresh_cache_clock: u64,
    pub refresh_eval_count: u64,
    /// 连续输入/拖动控件修改前捕获的快照，松手/失焦时合并提交为单条 `ChartUndoEdit`
    pub pending_undo: Option<(usize, String, SharedList<Chart>)>,
    /// 大图表异步 SVG 导出后台回传通道
    pub bg_svg_export_rx: Option<std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>>,
    /// 图表右侧竖排快捷按钮弹出的悬浮面板（图表元素 / 图表样式 / 图表筛选器）
    pub active_popover: Option<Box<ChartPopoverState>>,
    /// 最近一帧选中图表的屏幕矩形与右侧竖排浮钮条矩形
    pub last_selected_chart_rect: Option<Rect>,
    pub last_side_bar_rect: Option<Rect>,
    /// 最近一帧画布渲染的 egui pass 编号（防同帧点击立即误关浮窗）
    pub last_ui_pass: u64,
    /// 「另存为图表样式模板」弹窗状态
    pub template_save_modal: Option<Box<crate::chart_ctx_menu::ChartTemplateSaveModal>>,
    /// 本机图表样式模板懒加载缓存（首次右键或保存/删除时同步）
    pub templates_cache: Option<Vec<crate::chart_ctx_menu::ChartTemplate>>,
}

impl ChartStudioState {
    pub(crate) fn clear_source_editor(&mut self) {
        self.source_edit_key = None;
        self.picked_source = None;
        self.source_edit_buf.clear();
        self.source_edit_dirty = false;
    }
}

impl Default for ChartStudioState {
    fn default() -> Self {
        Self {
            wizard: None,
            active_tab: ChartStudioTab::Style,
            axis_tab: ChartAxisTab::YPrimary,
            size_unit: ChartSizeUnit::Cm,
            selected_series: 0,
            source_edit_buf: String::new(),
            source_edit_key: None,
            picked_source: None,
            source_edit_revision: 0,
            source_edit_dirty: false,
            axis_bounds_warn: false,
            new_ref_label: "目标线".into(),
            new_ref_val: "100".into(),
            new_ref_low: "80".into(),
            new_ref_high: "120".into(),
            new_ref_color: [220, 76, 62],
            new_tl_kind: 0,
            new_tl_poly_order: 2,
            new_tl_ma_period: 3,
            new_tl_forward: "0".into(),
            new_tl_backward: "0".into(),
            inline_title_modal: None,
            last_refresh_sig: (u64::MAX, u64::MAX, u64::MAX, usize::MAX, u64::MAX),
            sheet_refresh_cache: std::collections::HashMap::new(),
            refresh_cache_clock: 0,
            refresh_eval_count: 0,
            pending_undo: None,
            bg_svg_export_rx: None,
            active_popover: None,
            last_selected_chart_rect: None,
            last_side_bar_rect: None,
            last_ui_pass: 0,
            template_save_modal: None,
            templates_cache: None,
        }
    }
}

pub(crate) const CHART_CATEGORIES: &[(&str, &[ChartKind])] = &[
    (
        "柱形/条形",
        &[
            ChartKind::Column,
            ChartKind::ColumnStacked,
            ChartKind::ColumnStacked100,
            ChartKind::Bar,
            ChartKind::BarStacked,
            ChartKind::BarStacked100,
        ],
    ),
    (
        "折线/面积",
        &[
            ChartKind::Line,
            ChartKind::LineStacked,
            ChartKind::Area,
            ChartKind::AreaStacked,
            ChartKind::AreaStacked100,
        ],
    ),
    (
        "组合/瀑布",
        &[ChartKind::Combo, ChartKind::Waterfall, ChartKind::Funnel],
    ),
    (
        "占比/层级",
        &[ChartKind::Pie, ChartKind::Doughnut, ChartKind::Treemap],
    ),
    (
        "统计/相关",
        &[
            ChartKind::Scatter,
            ChartKind::Bubble,
            ChartKind::Histogram,
            ChartKind::BoxWhisker,
            ChartKind::Radar,
        ],
    ),
];

const AXIS_NUM_FMT_PRESETS: &[(&str, &str)] = &[
    ("自动", ""),
    ("整数", "#,##0"),
    ("两位小数", "#,##0.00"),
    ("人民币", "¥#,##0"),
    ("百分比", "0.0%"),
    ("千位", "#,##0,\"千\""),
    ("科学计数", "0.00E+00"),
];

pub(crate) const CHART_SOURCE_CAT_COLOR: Color32 = Color32::from_rgb(139, 92, 246);
pub(crate) const CHART_SOURCE_NAME_COLOR: Color32 = Color32::from_rgb(16, 185, 129);
pub(crate) const CHART_SOURCE_VAL_COLOR: Color32 = Color32::from_rgb(37, 99, 235);
pub(crate) const CHART_SOURCE_SIZE_COLOR: Color32 = Color32::from_rgb(245, 158, 11);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChartSourceHighlightBox {
    pub(crate) rect: (u32, u32, u32, u32),
    pub(crate) color: Color32,
    pub(crate) fill_alpha: u8,
}

/// 绘制被冻结/拆分象限或视口裁切后的图表源区外框可见外沿（内描 `t` px，
/// 所有几何严格落在 `qclip` 内且不画冻结接缝内边）。
fn paint_chart_source_quad_outer_edges(
    qp: &egui::Painter,
    qraw: Rect,
    qclip: Rect,
    vis: Rect,
    edges: [bool; 4],
    t: f32,
    color: Color32,
) {
    let [left, right, top, bottom] = edges;
    if left {
        let x0 = qraw.left().max(qclip.left());
        let x1 = (qraw.left() + t).min(qraw.right()).min(qclip.right());
        if x1 > x0 {
            qp.rect_filled(
                Rect::from_min_max(Pos2::new(x0, vis.top()), Pos2::new(x1, vis.bottom())),
                0.0,
                color,
            );
        }
    }
    if right {
        let x0 = (qraw.right() - t).max(qraw.left()).max(qclip.left());
        let x1 = qraw.right().min(qclip.right());
        if x1 > x0 {
            qp.rect_filled(
                Rect::from_min_max(Pos2::new(x0, vis.top()), Pos2::new(x1, vis.bottom())),
                0.0,
                color,
            );
        }
    }
    if top {
        let y0 = qraw.top().max(qclip.top());
        let y1 = (qraw.top() + t).min(qraw.bottom()).min(qclip.bottom());
        if y1 > y0 {
            qp.rect_filled(
                Rect::from_min_max(Pos2::new(vis.left(), y0), Pos2::new(vis.right(), y1)),
                0.0,
                color,
            );
        }
    }
    if bottom {
        let y0 = (qraw.bottom() - t).max(qraw.top()).max(qclip.top());
        let y1 = qraw.bottom().min(qclip.bottom());
        if y1 > y0 {
            qp.rect_filled(
                Rect::from_min_max(Pos2::new(vis.left(), y0), Pos2::new(vis.right(), y1)),
                0.0,
                color,
            );
        }
    }
}

#[inline]
fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

pub(crate) fn chart_kind_label(kind: ChartKind) -> &'static str {
    if !is_en() {
        return kind.label();
    }
    match kind {
        ChartKind::Column => "Column",
        ChartKind::ColumnStacked => "Stacked Column",
        ChartKind::ColumnStacked100 => "100% Stacked Column",
        ChartKind::Bar => "Bar",
        ChartKind::BarStacked => "Stacked Bar",
        ChartKind::BarStacked100 => "100% Stacked Bar",
        ChartKind::Line => "Line",
        ChartKind::LineStacked => "Stacked Line",
        ChartKind::Area => "Area",
        ChartKind::AreaStacked => "Stacked Area",
        ChartKind::AreaStacked100 => "100% Stacked Area",
        ChartKind::Pie => "Pie",
        ChartKind::Doughnut => "Doughnut",
        ChartKind::Scatter => "Scatter",
        ChartKind::Bubble => "Bubble",
        ChartKind::Radar => "Radar",
        ChartKind::Combo => "Combo",
        ChartKind::Waterfall => "Waterfall",
        ChartKind::Funnel => "Funnel",
        ChartKind::Treemap => "Treemap",
        ChartKind::Histogram => "Histogram",
        ChartKind::BoxWhisker => "Box & Whisker",
        ChartKind::Unknown => "Advanced / Unknown",
    }
}

pub(crate) fn chart_theme_label(tid: ChartThemeId) -> &'static str {
    if !is_en() {
        return tid.label();
    }
    match tid {
        ChartThemeId::CellanModern => "Modern",
        ChartThemeId::Financial => "Financial",
        ChartThemeId::Executive => "Executive",
        ChartThemeId::Morandi => "Morandi",
        ChartThemeId::ColorblindSafe => "Colorblind Safe",
        ChartThemeId::DarkBi => "Dark BI",
        ChartThemeId::Monochrome => "Monochrome",
        ChartThemeId::OfficeClassic => "Office Classic",
    }
}

fn trendline_kind_label(kind: TrendlineKind) -> &'static str {
    if !is_en() {
        return kind.label();
    }
    match kind {
        TrendlineKind::Linear => "Linear",
        TrendlineKind::Polynomial(_) => "Polynomial",
        TrendlineKind::Exponential => "Exponential",
        TrendlineKind::Logarithmic => "Logarithmic",
        TrendlineKind::Power => "Power",
        TrendlineKind::MovingAverage(_) => "Moving Average",
    }
}

fn ref_line_mode_label(mode: &RefLineMode) -> &'static str {
    if !is_en() {
        return mode.label();
    }
    match mode {
        RefLineMode::Fixed(_) => "Constant Line",
        RefLineMode::Mean => "Mean Line",
        RefLineMode::Median => "Median Line",
        RefLineMode::Min => "Min Line",
        RefLineMode::Max => "Max Line",
        RefLineMode::Percentile(_) => "Percentile Line",
        RefLineMode::Band { .. } => "Target Band",
        RefLineMode::StdDevBand => "Mean ±1σ Band",
    }
}

pub(crate) fn chart_category_label(zh: &'static str) -> &'static str {
    if !is_en() {
        return zh;
    }
    match zh {
        "柱形/条形" => "Column / Bar",
        "折线/面积" => "Line / Area",
        "组合/瀑布" => "Combo / Waterfall",
        "占比/层级" => "Pie / Hierarchy",
        "统计/相关" => "Stats / Scatter",
        _ => zh,
    }
}

fn axis_num_fmt_label(zh: &'static str) -> &'static str {
    if !is_en() {
        return zh;
    }
    match zh {
        "自动" => "Auto",
        "整数" => "Integer",
        "两位小数" => "2 Decimals",
        "人民币" => "CNY (¥)",
        "百分比" => "Percent",
        "千位" => "Thousands",
        "科学计数" => "Scientific",
        _ => zh,
    }
}

fn rec_badge_label(zh: &'static str) -> &'static str {
    if !is_en() {
        return zh;
    }
    match zh {
        "分布推荐" => "Distribution",
        "统计异常" => "Outliers",
        "增减拆解" => "Variance",
        "智能双轴" => "Dual Axis",
        "时间趋势" => "Time Trend",
        "结构演进" => "Composition",
        "相关分析" => "Correlation",
        "三维洞察" => "3D Insight",
        "转化漏斗" => "Funnel",
        "结构占比" => "Proportions",
        "体量对比" => "Size Compare",
        "经典对比" => "Comparison",
        "构成堆积" => "Stacked",
        _ => zh,
    }
}

fn rec_title_text(title: &str) -> String {
    if !is_en() {
        return title.to_string();
    }
    match title {
        "数据分布直方图" => "Distribution Histogram",
        "箱线图分析" => "Box & Whisker Analysis",
        "增减瀑布图" => "Waterfall Chart",
        "双轴组合对比图" => "Dual-Axis Combo Chart",
        "趋势折线图" => "Trend Line Chart",
        "堆积面积趋势图" => "Stacked Area Trend",
        "XY 相关性散点图" => "XY Scatter Correlation",
        "三维气泡图" => "3D Bubble Chart",
        "阶段转化漏斗图" => "Conversion Funnel",
        "占比圆环 KPI 图" => "Doughnut KPI Chart",
        "矩形树图" => "Treemap",
        "横向对比条形图" => "Horizontal Bar Comparison",
        "簇状对比柱状图" => "Clustered Column Comparison",
        "堆积柱状图" => "Stacked Column Chart",
        _ => title,
    }
    .to_string()
}

fn rec_reason_text(rec: &ChartRecommendation, profile: &SelectionProfile) -> String {
    if !is_en() {
        return rec.reason.clone();
    }
    match rec.reason.as_str() {
        "直观呈现四分位数、中位数、均值及异常离群点" => {
            "Displays quartiles, median, mean, and statistical outliers".into()
        }
        "检测到正负变动或总计项，瀑布桥图可清晰拆解增减贡献" => {
            "Positive/negative variance or totals detected; ideal for bridge breakdown".into()
        }
        "首列为时间/周期维度，折线图最直观展示走势与拐点" => {
            "First column looks temporal; line chart clearly shows trends and inflections".into()
        }
        "同时呈现总体规模演进与各分项结构贡献" => {
            "Shows total volume evolution alongside each component's contribution".into()
        }
        "两列均为连续数值，适合分析相关性与叠加回归趋势线" => {
            "Both columns are numeric; ideal for correlation and regression trendlines".into()
        }
        "三列数值可同时表达 X/Y 坐标与气泡体量三维关系" => {
            "Three numeric columns encode X, Y, and bubble size simultaneously".into()
        }
        "数据逐级递减，漏斗图自动计算每步转化率与总留存" => {
            "Values decrease step by step; shows stage conversion and overall retention".into()
        }
        "全正数占比结构，圆环中心可直出总额 KPI 与牵引线百分比" => {
            "All-positive shares with center total KPI and percentage callouts".into()
        }
        "按面积精确对比各分类体量，比饼图更易区分接近占比" => {
            "Compares proportions by area; easier than pie charts for similar values".into()
        }
        "分类较多，横向条形图标签不拥挤且便于排名阅读" => {
            "Many categories; horizontal bars keep labels legible and easy to rank".into()
        }
        "多维度直观对比各项数值高低，最通用的商业图表" => {
            "Clear side-by-side comparison across categories".into()
        }
        "清晰展示各期总额与内部构成比例" => {
            "Compares period totals and internal part-to-whole composition".into()
        }
        _ => match rec.kind {
            ChartKind::Histogram => format!(
                "Single numeric column ({} rows); auto-binned frequency distribution & Pareto curve",
                profile.rows.saturating_sub(u32::from(profile.has_header_row)).max(1)
            ),
            ChartKind::Combo => format!(
                "Series scales differ by {:.1}×; smaller series plotted on secondary line axis",
                profile.scale_ratio
            ),
            _ => rec.reason.clone(),
        },
    }
}

pub(crate) fn label_position_display(kind: ChartKind, code: &str) -> &'static str {
    match code {
        "outEnd" => match kind {
            ChartKind::Pie | ChartKind::Doughnut => pick("外侧牵引", "Outside End"),
            ChartKind::Funnel => pick("外侧右侧", "Outside Right"),
            ChartKind::Bar | ChartKind::BarStacked | ChartKind::BarStacked100 => {
                pick("外侧末端", "Outside End")
            }
            _ => pick("外侧顶端", "Outside End"),
        },
        "ctr" => match kind {
            ChartKind::Pie | ChartKind::Doughnut => pick("扇区居中", "Center"),
            _ => pick("居中", "Center"),
        },
        "inEnd" => match kind {
            ChartKind::Pie | ChartKind::Doughnut => pick("扇区靠外", "Inside End"),
            ChartKind::Treemap => pick("顶部对齐", "Top Inside"),
            ChartKind::Bar | ChartKind::BarStacked | ChartKind::BarStacked100 => {
                pick("内侧末端", "Inside End")
            }
            _ => pick("内侧顶端", "Inside End"),
        },
        "inBase" => match kind {
            ChartKind::Treemap => pick("底部对齐", "Bottom Inside"),
            ChartKind::Bar | ChartKind::BarStacked | ChartKind::BarStacked100 => {
                pick("内侧基端", "Inside Base")
            }
            _ => pick("内侧底端", "Inside Base"),
        },
        "t" => pick("上方", "Above"),
        "b" => pick("下方", "Below"),
        "l" => pick("左侧", "Left"),
        "r" => pick("右侧", "Right"),
        "" if kind == ChartKind::Radar => pick("沿辐射方向", "Radial"),
        _ => pick("自动", "Auto"),
    }
}

/// 右侧「图表设计」侧栏分组卡片：在 `surface_subtle` 面板底色上绘制独立白卡，
/// 统一恢复标准控件间距（`6×6`），彻底隔绝外层 `item_spacing = ZERO` 泄漏。
fn studio_section_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let pal = crate::theme::palette();
    egui::Frame::NONE
        .fill(pal.card_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(f32::from(crate::tokens::surface::CARD_R))
        .shadow(ui_kit::card_shadow(pal, 4, 1))
        .inner_margin(egui::Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(80.0));
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            add_contents(ui);
        });
}

/// 表单左侧对齐标签（弱化正文字色、左对齐固定列宽，保证多行表单边缘整齐）。
fn studio_field_label(ui: &mut egui::Ui, text: &str, width: f32) {
    let pal = crate::theme::palette();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.label(egui::RichText::new(text).size(12.0).color(pal.text_weak));
        },
    );
}

/// 纯矢量双向箭头 +「行列互换」按钮（替代易缺字豆腐块的 Unicode `⇄`）。
fn swap_row_col_button(ui: &mut egui::Ui, compact: bool) -> egui::Response {
    let pal = crate::theme::palette();
    let label = pick("行列互换", "Switch Row/Col");
    let font = ui_kit::medium_in(ui.ctx(), if compact { ui_kit::T_SMALL } else { ui_kit::T_BODY });
    let text_w = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), pal.text)
        .size()
        .x;
    let icon_sz = if compact { 12.0 } else { 14.0 };
    let h = if compact { 22.0 } else { 26.0 };
    let pad_x = if compact { 7.0 } else { 10.0 };
    let gap = 4.0;
    let w = (pad_x * 2.0 + icon_sz + gap + text_w).ceil();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    let border = if resp.hovered() || resp.has_focus() {
        pal.accent
    } else {
        pal.card_border
    };
    ui.painter().rect(
        rect,
        4.0,
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let icon_r = Rect::from_center_size(
        Pos2::new(rect.left() + pad_x + icon_sz * 0.5, rect.center().y),
        Vec2::splat(icon_sz),
    );
    crate::ui_icons::draw_swap_vector(ui.painter(), icon_r, pal.text);
    ui.painter().text(
        Pos2::new(icon_r.right() + gap, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        pal.text,
    );
    resp
}

fn find_category_index(kind: ChartKind) -> usize {
    CHART_CATEGORIES
        .iter()
        .position(|(_, list)| list.contains(&kind))
        .unwrap_or(0)
}

fn collect_chart_ref_sheets(
    reference: &str,
    sheets: &[sheetcore::model::Sheet],
    default_sheet_idx: usize,
    out: &mut Vec<usize>,
    fallback_all: &mut bool,
) {
    let text = reference.trim();
    if text.is_empty() {
        return;
    }
    let text = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text);
    let bytes = text.as_bytes();
    let mut quoted = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        if !at_end && bytes[i] == b'\'' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if at_end || (!quoted && bytes[i] == b',') {
            let area = text[start..i].trim();
            if !area.is_empty() {
                // Find unquoted `!` separating sheet name and range.
                let mut q2 = false;
                let mut bang = None;
                for (j, b) in area.bytes().enumerate() {
                    if b == b'\'' {
                        q2 = !q2;
                    } else if b == b'!' && !q2 {
                        bang = Some(j);
                        break;
                    }
                }
                if let Some(pos) = bang {
                    let raw = area[..pos].trim();
                    let unquoted = if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
                        raw[1..raw.len() - 1].replace("''", "'")
                    } else {
                        raw.to_string()
                    };
                    if let Some(idx) = sheets.iter().position(|s| s.name.eq_ignore_ascii_case(&unquoted)) {
                        if !out.contains(&idx) {
                            out.push(idx);
                        }
                    } else {
                        *fallback_all = true;
                    }
                } else if !out.contains(&default_sheet_idx) {
                    out.push(default_sheet_idx);
                }
            }
            start = i + 1;
        }
        i += 1;
    }
}

fn collect_chart_ref_rects(
    reference: &str,
    sheets: &[sheetcore::model::Sheet],
    default_sheet_idx: usize,
    out: &mut std::collections::HashMap<usize, Vec<(u32, u32, u32, u32)>>,
) -> bool {
    let text = reference.trim();
    if text.is_empty() {
        return true;
    }
    let text = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text);
    let bytes = text.as_bytes();
    let mut quoted = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= bytes.len() {
        let at_end = i == bytes.len();
        if !at_end && bytes[i] == b'\'' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if at_end || (!quoted && bytes[i] == b',') {
            let area = text[start..i].trim();
            if !area.is_empty() {
                let Some((sheet_opt, rect)) = sheetcore::charts::parse_ref_rect(area) else {
                    return false;
                };
                let si = if let Some(name) = sheet_opt {
                    let Some(idx) = sheets
                        .iter()
                        .position(|s| s.name.eq_ignore_ascii_case(&name))
                    else {
                        return false;
                    };
                    idx
                } else {
                    default_sheet_idx
                };
                out.entry(si).or_default().push(rect);
            }
            start = i + 1;
        }
        i += 1;
    }
    !quoted
}

fn collect_chart_series_rects(
    chart: &Chart,
    sheets: &[sheetcore::model::Sheet],
    default_sheet_idx: usize,
) -> Option<std::collections::HashMap<usize, Vec<(u32, u32, u32, u32)>>> {
    let mut out = std::collections::HashMap::new();
    for s in &chart.series {
        if !collect_chart_ref_rects(&s.name_ref, sheets, default_sheet_idx, &mut out)
            || !collect_chart_ref_rects(&s.cat_ref, sheets, default_sheet_idx, &mut out)
            || !collect_chart_ref_rects(&s.val_ref, sheets, default_sheet_idx, &mut out)
            || !collect_chart_ref_rects(&s.size_ref, sheets, default_sheet_idx, &mut out)
        {
            return None;
        }
    }
    Some(out)
}

fn collect_chart_source_rects(
    chart: &Chart,
    sheets: &[sheetcore::model::Sheet],
    default_sheet_idx: usize,
) -> Option<std::collections::HashMap<usize, Vec<(u32, u32, u32, u32)>>> {
    let mut out = collect_chart_series_rects(chart, sheets, default_sheet_idx)?;
    if !collect_chart_ref_rects(&chart.title_ref, sheets, default_sheet_idx, &mut out)
        || !collect_chart_ref_rects(&chart.x_axis.title_ref, sheets, default_sheet_idx, &mut out)
        || !collect_chart_ref_rects(&chart.y_axis.title_ref, sheets, default_sheet_idx, &mut out)
        || !collect_chart_ref_rects(&chart.y2_axis.title_ref, sheets, default_sheet_idx, &mut out)
    {
        return None;
    }
    Some(out)
}

// 多表系列无法用单个区域表示，不能把不同表的坐标拼接成一个可提交的范围。
fn inferred_editor_range(chart: &Chart, sheets: &[sheetcore::Sheet], active: usize) -> Option<String> {
    let refs = collect_chart_series_rects(chart, sheets, active)?;
    if refs.len() != 1 {
        return None;
    }
    let (si, areas) = refs.into_iter().next()?;
    let bounds = areas.into_iter().reduce(|a, b| {
        (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
    })?;
    let area = sheetcore::table::a1(bounds);
    Some(if si == active {
        area
    } else {
        format!("'{}'!{area}", sheets[si].name.replace('\'', "''"))
    })
}

// A picker always supplies an absolute, sheet-qualified address. Imported
// series often yield an unqualified bounding box with the same coordinates.
fn same_chart_source(original: &str, proposed: &str, sheets: &[sheetcore::Sheet], own: usize) -> bool {
    if original.is_empty() {
        return false;
    }
    if original == proposed {
        return true;
    }
    let resolve = |address: &str| {
        let (name, rect) = sheetcore::charts::parse_ref_rect(address)?;
        let sheet = match name {
            Some(name) => sheets.iter().find(|s| s.name.eq_ignore_ascii_case(&name)),
            None => sheets.get(own),
        }?;
        Some((sheet.identity, rect))
    };
    resolve(original).is_some_and(|source| resolve(proposed) == Some(source))
}

fn set_chart_kind(chart: &mut sheetcore::charts::Chart, kind: ChartKind) {
    chart.kind = kind;
    if kind != ChartKind::Combo {
        for series in &mut chart.series {
            series.kind = None;
        }
    }
}

impl SheetApp {
    fn prune_chart_refresh_cache(&mut self) {
        if self.chart_studio.sheet_refresh_cache.is_empty() {
            return;
        }
        let active_doc_uid = self.doc_uid;
        let live_docs: Vec<u64> = std::iter::once(active_doc_uid)
            .chain(self.workspace.tabs.iter().filter_map(|slot| match slot {
                crate::doc_session::TabSlot::Active => None,
                crate::doc_session::TabSlot::Parked(doc) => Some(doc.core.doc_uid),
            }))
            .collect();
        let sheets = &self.wb.sheets;
        self.chart_studio
            .sheet_refresh_cache
            .retain(|&(doc_uid, sheet_id), _| {
                if !live_docs.contains(&doc_uid) {
                    return false;
                }
                if doc_uid == active_doc_uid {
                    return sheets
                        .iter()
                        .any(|s| s.identity == sheet_id && !s.charts.is_empty());
                }
                true
            });
    }

    fn store_chart_refresh_cache(
        &mut self,
        cache_key: (u64, u64),
        data_fp: u64,
        chart_meta_fp: u64,
        ref_sheets: &[usize],
        fallback_all: bool,
        styles: sheetcore::style::StyleTable,
    ) {
        self.chart_studio.refresh_cache_clock =
            self.chart_studio.refresh_cache_clock.wrapping_add(1);
        let lru_tick = self.chart_studio.refresh_cache_clock;
        let mut source_snaps = std::collections::HashMap::new();
        if !fallback_all {
            source_snaps.reserve(ref_sheets.len());
            for &si in ref_sheets {
                let s = &self.wb.sheets[si];
                source_snaps.insert(
                    s.identity,
                    (
                        s.search_snapshot(),
                        (
                            s.hidden_rows.revision(),
                            s.hidden_rows_user.revision(),
                            s.hidden_cols.revision(),
                        ),
                    ),
                );
            }
        }
        self.chart_studio.sheet_refresh_cache.insert(
            cache_key,
            SheetChartRefreshCache {
                data_fp,
                chart_meta_fp: if fallback_all { 0 } else { chart_meta_fp },
                source_snaps,
                styles: Some(styles),
                lru_tick,
            },
        );
        while self.chart_studio.sheet_refresh_cache.len() > MAX_CHART_REFRESH_CACHE_SHEETS {
            if let Some(evict_key) = self
                .chart_studio
                .sheet_refresh_cache
                .iter()
                .filter(|&(&k, _)| k != cache_key)
                .min_by_key(|(_, v)| v.lru_tick)
                .map(|(&k, _)| k)
            {
                self.chart_studio.sheet_refresh_cache.remove(&evict_key);
            } else {
                break;
            }
        }
    }

    /// 单元格/公式/筛选变动时，实时刷新当前工作表全部图表的缓存数据（支持跨表与 `plot_vis_only` 筛选隐藏行）。
    pub(crate) fn sync_live_charts(&mut self) {
        let cur_sheet_id = self
            .wb
            .sheets
            .get(self.sheet_idx)
            .map_or(0, |s| s.identity);
        let sig = (
            self.doc_uid,
            self.workspace.wb_epoch,
            self.doc_gen,
            self.sheet_idx,
            cur_sheet_id,
        );
        if self.chart_studio.last_refresh_sig == sig {
            return;
        }
        self.chart_studio.last_refresh_sig = sig;
        // Evict entries for closed workbooks, deleted sheets, or sheets whose charts were all deleted,
        // WITHOUT purging snapshots for other intact chart sheets on sheet switch!
        self.prune_chart_refresh_cache();
        if self.sheet_idx >= self.wb.sheets.len()
            || self.wb.sheets[self.sheet_idx].charts.is_empty()
        {
            return;
        }
        let cache_key = (self.doc_uid, cur_sheet_id);
        // Only recompute chart caches when a referenced source sheet's cell/style/visibility
        // revision or chart source references actually changed — edits to unrelated sheets,
        // tab switches, OR unrelated cells outside every chart's source ranges skip cloning/refreshing `Chart`s!
        let mut ref_sheets: Vec<usize> = Vec::new();
        let mut fallback_all = false;
        let (chart_meta_fp, data_fp) = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.doc_uid.hash(&mut h);
            let cur_sh = &self.wb.sheets[self.sheet_idx];
            cur_sh.identity.hash(&mut h);
            (self.wb.date_system as u8).hash(&mut h);
            cur_sh.charts.len().hash(&mut h);
            for ch in cur_sh.charts.iter() {
                ch.uid.raw().hash(&mut h);
                std::mem::discriminant(&ch.kind).hash(&mut h);
                ch.style.plot_vis_only.hash(&mut h);
                ch.pivot_source.is_empty().hash(&mut h);
                ch.title_ref.hash(&mut h);
                ch.x_axis.title_ref.hash(&mut h);
                ch.y_axis.title_ref.hash(&mut h);
                ch.y2_axis.title_ref.hash(&mut h);
                collect_chart_ref_sheets(&ch.title_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                collect_chart_ref_sheets(&ch.x_axis.title_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                collect_chart_ref_sheets(&ch.y_axis.title_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                collect_chart_ref_sheets(&ch.y2_axis.title_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                ch.series.len().hash(&mut h);
                for s in &ch.series {
                    s.name_ref.hash(&mut h);
                    s.cat_ref.hash(&mut h);
                    s.val_ref.hash(&mut h);
                    s.size_ref.hash(&mut h);
                    s.kind.map(|k| std::mem::discriminant(&k)).hash(&mut h);
                    collect_chart_ref_sheets(&s.name_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                    collect_chart_ref_sheets(&s.cat_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                    collect_chart_ref_sheets(&s.val_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                    collect_chart_ref_sheets(&s.size_ref, &self.wb.sheets, self.sheet_idx, &mut ref_sheets, &mut fallback_all);
                }
            }
            let meta_fp = h.finish();
            self.wb.styles.len().hash(&mut h);
            if fallback_all {
                for s in &self.wb.sheets {
                    s.identity.hash(&mut h);
                    s.cell_revision().hash(&mut h);
                    s.display_style_revision().hash(&mut h);
                    s.hidden_rows.revision().hash(&mut h);
                    s.hidden_rows_user.revision().hash(&mut h);
                    s.hidden_cols.revision().hash(&mut h);
                }
            } else {
                ref_sheets.sort_unstable();
                for &si in &ref_sheets {
                    let s = &self.wb.sheets[si];
                    s.identity.hash(&mut h);
                    s.cell_revision().hash(&mut h);
                    s.display_style_revision().hash(&mut h);
                    s.hidden_rows.revision().hash(&mut h);
                    s.hidden_rows_user.revision().hash(&mut h);
                    s.hidden_cols.revision().hash(&mut h);
                }
            }
            (meta_fp, h.finish())
        };

        // Fast path 1: exact cache hit for this sheet (including returning after sheet/tab switches).
        if let Some(entry) = self.chart_studio.sheet_refresh_cache.get_mut(&cache_key)
            && entry.data_fp == data_fp
            && (fallback_all || entry.chart_meta_fp == chart_meta_fp)
            && entry
                .styles
                .as_ref()
                .is_some_and(|st| st.ptr_eq(&self.wb.styles))
        {
            self.chart_studio.refresh_cache_clock =
                self.chart_studio.refresh_cache_clock.wrapping_add(1);
            entry.lru_tick = self.chart_studio.refresh_cache_clock;
            return;
        }

        // Fast path 2: per-range diff against retained sheet snapshots (also works after sheet switches!).
        let can_diff_ranges = !fallback_all
            && self
                .chart_studio
                .sheet_refresh_cache
                .get(&cache_key)
                .is_some_and(|entry| {
                    entry.chart_meta_fp == chart_meta_fp
                        && entry.styles.is_some()
                        && ref_sheets.iter().all(|&si| {
                            entry.source_snaps.contains_key(&self.wb.sheets[si].identity)
                        })
                });

        if can_diff_ranges {
            let entry = self.chart_studio.sheet_refresh_cache.get(&cache_key).unwrap();
            let prior_styles = entry.styles.as_ref().unwrap();
            let styles_changed = !prior_styles.ptr_eq(&self.wb.styles);
            let cur_sh = &self.wb.sheets[self.sheet_idx];
            let mut dirty_charts: Vec<usize> = Vec::new();
            for (ci, ch) in cur_sh.charts.iter().enumerate() {
                let Some(rect_map) =
                    collect_chart_source_rects(ch, &self.wb.sheets, self.sheet_idx)
                else {
                    // Dynamic / named / whole-axis ref: conservatively refresh!
                    dirty_charts.push(ci);
                    continue;
                };
                let mut chart_dirty = false;
                for (si, rects) in rect_map {
                    if rects.is_empty() {
                        continue;
                    }
                    let cur_src = &self.wb.sheets[si];
                    let Some((prior_snap, prior_vis)) = entry.source_snaps.get(&cur_src.identity)
                    else {
                        chart_dirty = true;
                        break;
                    };
                    if ch.style.plot_vis_only {
                        let cur_vis = (
                            cur_src.hidden_rows.revision(),
                            cur_src.hidden_rows_user.revision(),
                            cur_src.hidden_cols.revision(),
                        );
                        if *prior_vis != cur_vis {
                            chart_dirty = true;
                            break;
                        }
                    }
                    if !cur_src.same_cells_in(prior_snap, &rects, false) {
                        chart_dirty = true;
                        break;
                    }
                    if (cur_src.display_style_revision() != prior_snap.display_style_revision()
                        || styles_changed)
                        && !cur_src.same_display_styles_in(
                            prior_snap,
                            &rects,
                            &self.wb.styles,
                            prior_styles,
                        )
                    {
                        chart_dirty = true;
                        break;
                    }
                }
                if chart_dirty {
                    dirty_charts.push(ci);
                }
            }
            let styles = self.wb.styles.clone();
            if dirty_charts.is_empty() {
                self.store_chart_refresh_cache(
                    cache_key,
                    data_fp,
                    chart_meta_fp,
                    &ref_sheets,
                    false,
                    styles,
                );
                return;
            }
            self.chart_studio.refresh_eval_count =
                self.chart_studio.refresh_eval_count.wrapping_add(1);
            let sys = self.wb.date_system;
            let mut updates: Vec<(usize, Chart)> = Vec::new();
            for &ci in &dirty_charts {
                let orig = &self.wb.sheets[self.sheet_idx].charts[ci];
                let mut cloned = orig.clone();
                sheetcore::charts::refresh_chart_from_sheets(
                    &mut cloned,
                    &self.wb.sheets,
                    self.sheet_idx,
                    Some(&styles),
                    sys,
                );
                if cloned != *orig {
                    updates.push((ci, cloned));
                }
            }
            if !updates.is_empty() {
                let mut charts: Vec<Chart> = self.wb.sheets[self.sheet_idx]
                    .charts
                    .iter()
                    .cloned()
                    .collect();
                for (ci, ch) in updates {
                    charts[ci] = ch;
                }
                self.wb.sheets[self.sheet_idx].charts = SharedList::from(charts);
            }
            self.store_chart_refresh_cache(
                cache_key,
                data_fp,
                chart_meta_fp,
                &ref_sheets,
                false,
                styles,
            );
            return;
        }

        // Cold sheet or chart reference/metadata changed: refresh only charts with active references.
        self.chart_studio.refresh_eval_count = self.chart_studio.refresh_eval_count.wrapping_add(1);
        let sys = self.wb.date_system;
        let styles = self.wb.styles.clone();
        let chart_count = self.wb.sheets[self.sheet_idx].charts.len();
        let mut updates: Vec<(usize, Chart)> = Vec::new();
        for ci in 0..chart_count {
            let orig = &self.wb.sheets[self.sheet_idx].charts[ci];
            let is_populated_pivot = !orig.pivot_source.is_empty()
                && orig
                    .series
                    .iter()
                    .any(|s| !s.vals.is_empty() || !s.cats.is_empty());
            let has_title_ref = !orig.title_ref.is_empty()
                || !orig.x_axis.title_ref.is_empty()
                || !orig.y_axis.title_ref.is_empty()
                || !orig.y2_axis.title_ref.is_empty();
            let has_any_ref = has_title_ref
                || orig.series.iter().any(|s| {
                    !s.name_ref.is_empty()
                        || !s.cat_ref.is_empty()
                        || !s.val_ref.is_empty()
                        || !s.size_ref.is_empty()
                });
            if (is_populated_pivot && !has_title_ref) || !has_any_ref {
                continue;
            }
            let mut cloned = orig.clone();
            sheetcore::charts::refresh_chart_from_sheets(
                &mut cloned,
                &self.wb.sheets,
                self.sheet_idx,
                Some(&styles),
                sys,
            );
            if cloned != *orig {
                updates.push((ci, cloned));
            }
        }
        if !updates.is_empty() {
            let mut charts: Vec<Chart> = self.wb.sheets[self.sheet_idx]
                .charts
                .iter()
                .cloned()
                .collect();
            for (ci, ch) in updates {
                charts[ci] = ch;
            }
            self.wb.sheets[self.sheet_idx].charts = SharedList::from(charts);
        }
        self.store_chart_refresh_cache(
            cache_key,
            data_fp,
            chart_meta_fp,
            &ref_sheets,
            fallback_all,
            styles,
        );
    }

    /// 打开「智能新建图表向导」：单格自动扩选当前数据区，支持未保存的空白工作簿！
    pub(crate) fn open_chart_create_wizard(&mut self, preset_kind: Option<ChartKind>) {
        // WPS 对齐：若当前光标落在已构建的数据透视表内，插入图表自动绑定为联动数据透视图
        let pivot_model = self.active_pivot().cloned();
        if let Some(p) = &pivot_model
            && let Err(reason) = crate::pivot_ui::pivot_chart_capacity(p)
        {
            self.set_status_warn(reason);
            return;
        }
        let pivot_binding = pivot_model
            .as_ref()
            .and_then(|p| self.pivot_chart_rect_and_source(p).map(|(pr, ps)| (p.id, pr, ps)));
        let (pivot_id, rect, pivot_source) = if let Some((pid, pr, ps)) = pivot_binding {
            (Some(pid), pr, ps)
        } else {
            let mut r = self.sel_rect();
            if r.0 == r.2 && r.1 == r.3 {
                let expanded = Self::current_region_fast(self.wb.sheet(self.sheet_idx), r.0, r.1);
                if expanded.2 > expanded.0 || expanded.3 > expanded.1 {
                    r = expanded;
                }
            }
            (None, r, String::new())
        };
        if rect.2 <= rect.0 && rect.3 <= rect.1 {
            self.status = pick(
                "请先选中包含数据的区域（或点击数据表内任意单元格）再插入图表",
                "Select a data range (or any cell inside a data table) before inserting a chart",
            )
            .into();
            return;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let sheet_name = sh.name.clone();
        let (profile, recs) = analyze_selection(sh, rect, Some(&self.wb.styles), self.wb.date_system);
        let chosen_kind = preset_kind
            .or_else(|| recs.first().map(|r| r.kind))
            .unwrap_or(ChartKind::Column);
        let default_title = pivot_model
            .as_ref()
            .filter(|_| pivot_id.is_some())
            .map(|p| p.name.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                recs.iter()
                    .find(|r| r.kind == chosen_kind)
                    .map(|r| rec_title_text(&r.title))
                    .filter(|t| !t.is_empty())
            })
            .unwrap_or_else(|| chart_kind_label(chosen_kind).to_string());
        let mut preview = pivot_model
            .as_ref()
            .filter(|_| pivot_id.is_some())
            .and_then(|p| {
                crate::pivot_ui::pivot_chart(
                    p,
                    sh,
                    &self.wb.styles,
                    self.wb.date_system,
                    chosen_kind,
                )
            })
            .unwrap_or_else(|| {
                build_smart_chart(
                    sh,
                    &sheet_name,
                    rect,
                    &default_title,
                    chosen_kind,
                    false,
                    Some(&self.wb.styles),
                    self.wb.date_system,
                )
            });
        preview.title = default_title.clone();
        preview.style.theme = ChartThemeId::CellanModern;
        preview.pivot_source = pivot_source.clone();
        preview.placement = ChartPlacement::default_free();
        preview.sync_free_anchor_span_on_sheet(sh);
        let source_text = sheetcore::table::a1(rect);
        let gallery_cat = find_category_index(chosen_kind);
        self.dialogs.collab_chart_app.chart_mgr = false;
        self.chart_studio.wizard = Some(ChartCreateWizard {
            source_sheet_idx: self.sheet_idx,
            source_sheet_name: sheet_name,
            source_rect: rect,
            source_text,
            source_sheet_id: sh.identity,
            profile,
            recs,
            selected_kind: chosen_kind,
            switch_row_col: false,
            theme: ChartThemeId::CellanModern,
            title: default_title,
            subtitle: String::new(),
            highlight_extrema: false,
            show_growth_badge: false,
            show_summary_bar: false,
            gallery_cat,
            placement_preset: 0,
            pivot_id,
            pivot_source,
            preview_chart: preview,
        });
    }

    fn rebuild_wizard_preview(&self, w: &mut ChartCreateWizard) {
        let Some(sh) = self.wb.sheets.get(w.source_sheet_idx) else {
            return;
        };
        let mut ch = w
            .pivot_id
            .filter(|_| !w.pivot_source.is_empty())
            .and_then(|pid| self.wb.pivots.iter().find(|p| p.id == pid))
            .and_then(|p| {
                crate::pivot_ui::pivot_chart(
                    p,
                    sh,
                    &self.wb.styles,
                    self.wb.date_system,
                    w.selected_kind,
                )
            })
            .unwrap_or_else(|| {
                build_smart_chart(
                    sh,
                    &w.source_sheet_name,
                    w.source_rect,
                    &w.title,
                    w.selected_kind,
                    w.switch_row_col,
                    Some(&self.wb.styles),
                    self.wb.date_system,
                )
            });
        ch.title = w.title.clone();
        ch.subtitle = w.subtitle.clone();
        ch.style.theme = w.theme;
        ch.analytics.highlight_extrema = w.highlight_extrema;
        ch.analytics.show_growth_badge = w.show_growth_badge;
        ch.analytics.show_summary_bar = w.show_summary_bar;
        ch.pivot_source = w.pivot_source.clone();
        match w.placement_preset {
            1 => {
                ch.placement = ChartPlacement::free_px(0, 0, 520.0, 390.0);
                ch.sync_free_anchor_span_on_sheet(sh);
            }
            2 => {
                ch.placement = ChartPlacement::free_px(0, 0, 420.0, 420.0);
                ch.sync_free_anchor_span_on_sheet(sh);
            }
            3 => {
                ch.placement = ChartPlacement::CellFit;
            }
            _ => {
                ch.placement = ChartPlacement::default_free();
                ch.sync_free_anchor_span_on_sheet(sh);
            }
        }
        w.preview_chart = ch;
    }

    /// 打开右侧 Chart Studio 设计器（经由单一非 AI 侧边栏槽位以 Preempted 顶掉原占槽面板）
    pub(crate) fn open_chart_studio_for_selected(&mut self) {
        if self.chart_at_sel().is_none() {
            if !self.wb.sheet(self.sheet_idx).charts.is_empty() {
                self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
            } else {
                self.status = pick("当前工作表没有可设计的图表", "No charts to edit on this worksheet").into();
                return;
            }
        }
        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
    }

    pub(super) fn object_edit_allowed(&mut self, action: &str) -> bool {
        if self.doc.collab.room_lost {
            self.set_status_warn(if is_en() {
                format!("Collaboration disconnected. Reconnect before {action}")
            } else {
                format!("协作连接中断，重连后再{action}")
            });
            return false;
        }
        if self.waiting_for_shared_snapshot() {
            return false;
        }
        if self.doc.collab.in_snapshot {
            self.status = "正在接收共享工作簿，完成同步后即可编辑".into();
            return false;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::EditObjects, action) {
            return false;
        }
        if let Some(net) = &self.net
            && !net.supports_canvas_object_tx()
        {
            let msg = if net.hosting {
                if is_en() {
                    format!(
                        "A legacy peer is in this room; ask all peers to upgrade before {action}"
                    )
                } else {
                    format!(
                        "房间内有旧版协作成员，暂不支持协同「{action}」，请通知成员升级客户端后再试"
                    )
                }
            } else if is_en() {
                format!("Host uses an older collaboration protocol; upgrade host before {action}")
            } else {
                format!(
                    "当前协作宿主版本较旧，暂不支持协同「{action}」，请升级宿主客户端后再试"
                )
            };
            self.set_status_warn(msg);
            return false;
        }
        true
    }

    /// Pivot reports have their own offline outbox. Chart object edits do not:
    /// a reconnecting client must decline them before changing the local canvas.
    fn pivot_chart_transport_ready(&mut self, action: &str) -> bool {
        let unavailable = self.net.as_ref().is_some_and(|n| !n.is_live())
            || (self.doc.collab.room_lost
                && (self.net.is_none() || self.is_shared_client_source()
                    || self.doc.collab.guest_rejoin.is_some()));
        if unavailable {
            self.set_status_warn(if is_en() {
                format!("Disconnected. Reconnect before {action}. No chart changes were made.")
            } else {
                format!("协作已断开，重连后才能{action}。已保留原图表。")
            });
        }
        !unavailable
    }

    pub(super) fn chart_edit_allowed(&mut self, idx: usize, action: &str) -> bool {
        let is_pivot_chart = self
            .wb
            .sheets
            .get(self.sheet_idx)
            .and_then(|sh| sh.charts.get(idx))
            .is_some_and(|ch| !ch.pivot_source.is_empty());
        if is_pivot_chart && !self.pivot_chart_transport_ready(action) {
            return false;
        }
        if is_pivot_chart && self.doc.collab.room_lost {
            !self.waiting_for_shared_snapshot()
                && !self.prot_denied(sheetcore::protection::ProtOp::EditObjects, action)
        } else {
            self.object_edit_allowed(action)
        }
    }

    pub(super) fn submit_charts_patch_in_room(
        &mut self,
        sh_idx: usize,
        label: &str,
        after: Vec<Chart>,
        deleted_after: Vec<(String, String)>,
    ) -> Result<u64, String> {
        let patch = sheetcore::canvas_sync::CanvasObjectsPatch::prepare_charts(
            &self.wb,
            sh_idx,
            &after,
            &deleted_after,
            label,
        )
        .map_err(|e| e.message())?;
        self.submit_canvas_objects_in_room(patch)
    }

    /// 立即向当前表插入一张纯内存图表（支持未保存工作簿，进入撤销栈，自动选中并打开设计器）。
    pub(crate) fn insert_chart_in_memory(&mut self, mut ch: Chart) -> Option<usize> {
        if !ch.pivot_source.is_empty() && !self.pivot_chart_transport_ready("插入图表") {
            return None;
        }
        let allowed = if !ch.pivot_source.is_empty() && self.doc.collab.room_lost {
            !self.waiting_for_shared_snapshot()
                && !self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "插入图表")
        } else {
            self.object_edit_allowed("插入图表")
        };
        if !allowed { return None; }
        self.flush_chart_pending_undo();
        let sh_idx = self.sheet_idx;
        let existing_count = self.wb.sheets[sh_idx].charts.len() as u32;
        // 若锚点与现有图表重叠，向右下错开，避免新旧图表完全叠在一起
        let offset_r = (existing_count % 5) * 2;
        let offset_c = (existing_count % 5) * 2;
        if ch.anchor == (0, 0, 0, 0) || ch.anchor.2 <= ch.anchor.0 || ch.anchor.3 <= ch.anchor.1 {
            ch.anchor = (1 + offset_r, 4 + offset_c, 16 + offset_r, 12 + offset_c);
        }
        resolve_non_overlapping_chart_anchor(&mut ch, &self.wb.sheets[sh_idx].charts);
        if ch.placement.is_free() {
            ch.placement = ch.placement.normalized();
            ch.sync_free_anchor_span_on_sheet(&self.wb.sheets[sh_idx]);
        }
        ch.content_dirty = true;
        ch.sync_axis_compat();

        let charts_before = self.wb.sheets[sh_idx].charts.clone();
        let deleted_before = self.wb.sheets[sh_idx].deleted_charts.clone();
        let kind_label = ch.kind.label();
        let kind_disp = chart_kind_label(ch.kind);
        let series_cnt = ch.series.len();

        if self.net.is_some() && !self.doc.collab.room_lost {
            let mut after = charts_before.to_vec();
            after.push(ch);
            let expected_idx = after.len() - 1;
            return match self.submit_charts_patch_in_room(
                sh_idx,
                &format!("插入{kind_label}"),
                after,
                deleted_before,
            ) {
                Ok(tx_id) => {
                    self.ai.pending_canvas_room_tx = Some(tx_id);
                    Some(expected_idx)
                }
                Err(err) => {
                    self.set_status_warn(err);
                    None
                }
            };
        }

        let sh = self.wb.sheet_mut(sh_idx);
        sh.charts.push(ch);
        let new_idx = sh.charts.len() - 1;
        sh.charts_dirty = true;
        let charts_after = sh.charts.clone();
        let deleted_after = sh.deleted_charts.clone();

        self.commit_chart_tx(
            format!("插入{kind_label}"),
            (sh_idx, self.sel.0, self.sel.1),
            ChartUndoEdit {
                sheet: sh_idx,
                charts_before,
                charts_after,
                deleted_before,
                deleted_after,
            },
        );
        self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(new_idx));
        self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
        self.chart_studio.selected_series = 0;
        self.chrome.ribbon_tab = 101;
        self.set_status_info(if is_en() {
            format!("Inserted {kind_disp} ({series_cnt} series, Ctrl+Z to undo)")
        } else {
            format!("已插入{kind_label}（{series_cnt} 个系列，Ctrl+Z 可撤销）")
        });
        Some(new_idx)
    }

    pub(crate) fn chart_content_readonly_reason(&self, idx: usize) -> Option<&'static str> {
        let ch = self.wb.sheets.get(self.sheet_idx)?.charts.get(idx)?;
        if ch.is_chartex {
            Some(pick(
                "该图表为 Excel 2016 扩展图表（cx:*），当前以只读方式保留原始图表数据，避免保存时丢失；请点击「复制为可编辑图表」后再修改",
                "This is an Excel 2016 extended chart (cx:*), preserved read-only to prevent data loss; click \"Duplicate as Editable Chart\" to edit.",
            ))
        } else if matches!(ch.kind, ChartKind::Unknown) {
            Some(pick(
                "该图表为外部高级/3D 部件，已按只读方式保留原图表样式，不可在此修改内容",
                "This is an external advanced/3D chart part, preserved read-only.",
            ))
        } else {
            None
        }
    }

    /// 修改指定下标的图表并立即写入单条撤销记录（按钮、复选框、下拉选择等离散动作使用）。
    pub(crate) fn mutate_chart_at(
        &mut self,
        idx: usize,
        label: &str,
        f: impl FnOnce(&mut Chart) -> bool,
    ) -> bool {
        if !self.chart_edit_allowed(idx, label) { return false; }
        if let Some(reason) = self.chart_content_readonly_reason(idx) {
            self.set_status_warn(reason);
            return false;
        }
        self.flush_chart_pending_undo();
        let sh_idx = self.sheet_idx;
        if idx >= self.wb.sheets[sh_idx].charts.len() {
            return false;
        }
        let charts_before = self.wb.sheets[sh_idx].charts.clone();
        let deleted_before = self.wb.sheets[sh_idx].deleted_charts.clone();
        if self.net.is_some() && !self.doc.collab.room_lost {
            let mut after = charts_before.to_vec();
            let titles = after[idx].titles();
            if !f(&mut after[idx]) {
                return false;
            }
            after[idx].unlink_edited_titles(&titles);
            after[idx].content_dirty = true;
            after[idx].sync_axis_compat();
            return match self.submit_charts_patch_in_room(sh_idx, label, after, deleted_before) {
                Ok(tx_id) => {
                    self.ai.pending_canvas_room_tx = Some(tx_id);
                    true
                }
                Err(err) => {
                    self.set_status_warn(err);
                    false
                }
            };
        }
        let changed = {
            let sh = self.wb.sheet_mut(sh_idx);
            let ch = &mut sh.charts[idx];
            let titles = ch.titles();
            if f(ch) {
                ch.unlink_edited_titles(&titles);
                ch.content_dirty = true;
                ch.sync_axis_compat();
                sh.charts_dirty = true;
                true
            } else {
                false
            }
        };
        if !changed {
            return false;
        }
        let charts_after = self.wb.sheets[sh_idx].charts.clone();
        let deleted_after = self.wb.sheets[sh_idx].deleted_charts.clone();
        self.commit_chart_tx(
            label,
            (sh_idx, self.sel.0, self.sel.1),
            ChartUndoEdit {
                sheet: sh_idx,
                charts_before,
                charts_after,
                deleted_before,
                deleted_after,
            },
        );
        true
    }

    /// 修改指定下标的图表绘图级布局（定位模式、自由尺寸、纵横比锁定等），
    /// 不覆写未改动的 `chartN.xml` / `chartExN.xml`，适用于全部图表（含只读扩展图表）。
    pub(crate) fn mutate_chart_layout_at(
        &mut self,
        idx: usize,
        label: &str,
        f: impl FnOnce(&mut Chart) -> bool,
    ) -> bool {
        if !self.chart_edit_allowed(idx, label) {
            return false;
        }
        self.flush_chart_pending_undo();
        let sh_idx = self.sheet_idx;
        if idx >= self.wb.sheets[sh_idx].charts.len() {
            return false;
        }
        let charts_before = self.wb.sheets[sh_idx].charts.clone();
        let deleted_before = self.wb.sheets[sh_idx].deleted_charts.clone();
        let mut after = charts_before.to_vec();
        if !f(&mut after[idx]) {
            return false;
        }
        if self.net.is_some() && !self.doc.collab.room_lost {
            return match self.submit_charts_patch_in_room(sh_idx, label, after, deleted_before) {
                Ok(tx_id) => {
                    self.ai.pending_canvas_room_tx = Some(tx_id);
                    true
                }
                Err(err) => {
                    self.set_status_warn(err);
                    false
                }
            };
        }
        let charts_after = SharedList::from(after);
        self.wb.apply_sheet_charts(sh_idx, charts_after.clone());
        let deleted_after = self.wb.sheets[sh_idx].deleted_charts.clone();
        self.commit_chart_tx(
            label,
            (sh_idx, self.sel.0, self.sel.1),
            ChartUndoEdit {
                sheet: sh_idx,
                charts_before,
                charts_after,
                deleted_before,
                deleted_after,
            },
        );
        true
    }

    /// 切换指定图表的定位模式：`free = true` 切为自由尺寸，`false` 切为贴合单元格。
    pub(crate) fn set_chart_placement_mode(&mut self, ci: usize, free: bool) -> bool {
        let label = if free {
            "切换图表为自由尺寸"
        } else {
            "切换图表为贴合单元格"
        };
        if !self.chart_edit_allowed(ci, label) {
            return false;
        }
        let next = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(ci) else {
                return false;
            };
            let mut draft = ch.clone_without_series_data();
            let changed = if free {
                draft.switch_to_free_size_on_sheet(sh)
            } else {
                draft.switch_to_cell_fit_on_sheet(sh)
            };
            changed.then_some((draft.anchor, draft.placement))
        };
        let Some((next_anchor, next_placement)) = next else {
            return false;
        };
        let ok = self.mutate_chart_layout_at(ci, label, |ch| {
            if ch.anchor == next_anchor && ch.placement == next_placement {
                return false;
            }
            ch.anchor = next_anchor;
            ch.placement = next_placement;
            true
        });
        if ok {
            self.set_status_info(if free {
                pick(
                    "已切换为自由尺寸（改列宽/行高不变形，按 Alt 拖动可吸附网格）",
                    "Switched to Free Size (fixed dimensions; hold Alt while dragging to snap)",
                )
            } else {
                pick(
                    "已切换为贴合单元格（四边对齐网格线并随列宽/行高缩放）",
                    "Switched to Fit to Cells (snapped to grid lines)",
                )
            });
        }
        ok
    }

    /// 功能区快捷切换当前选中图表的「贴合单元格 / 自由尺寸」模式。
    pub(crate) fn toggle_selected_chart_fit_to_cells(&mut self) -> bool {
        let Some(ci) = self.interaction.selected_chart() else {
            return false;
        };
        let currently_fit = self
            .wb
            .sheet(self.sheet_idx)
            .charts
            .get(ci)
            .is_some_and(|ch| ch.placement.is_cell_fit());
        self.set_chart_placement_mode(ci, currently_fit)
    }

    /// 一次性将自由尺寸图表四边对齐到最近的单元格网格线（继续保持自由尺寸模式）。
    pub(crate) fn snap_chart_to_grid(&mut self, ci: usize) -> bool {
        let label = "对齐图表到网格";
        if !self.chart_edit_allowed(ci, label) {
            return false;
        }
        let next = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(ci) else {
                return false;
            };
            let mut draft = ch.clone_without_series_data();
            draft
                .snap_free_to_grid_on_sheet(sh)
                .then_some((draft.anchor, draft.placement))
        };
        let Some((next_anchor, next_placement)) = next else {
            return false;
        };
        let ok = self.mutate_chart_layout_at(ci, label, |ch| {
            if ch.anchor == next_anchor && ch.placement == next_placement {
                return false;
            }
            ch.anchor = next_anchor;
            ch.placement = next_placement;
            true
        });
        if ok {
            self.set_status_info(pick(
                "已将图表对齐到最近单元格网格（保持自由尺寸不变形）",
                "Chart snapped to nearest cell grid (kept in Free Size mode)",
            ));
        }
        ok
    }

    /// 精确设置图表宽高（EMU）；若当前为贴合单元格模式会自动切换为自由尺寸。
    pub(crate) fn set_chart_size_emu(&mut self, ci: usize, width_emu: i64, height_emu: i64) -> bool {
        let label = "设置图表尺寸";
        if !self.chart_edit_allowed(ci, label) {
            return false;
        }
        let next = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(ci) else {
                return false;
            };
            let mut draft = ch.clone_without_series_data();
            draft
                .set_free_size_emu_on_sheet(sh, width_emu, height_emu)
                .then_some((draft.anchor, draft.placement))
        };
        let Some((next_anchor, next_placement)) = next else {
            return false;
        };
        self.mutate_chart_layout_at(ci, label, |ch| {
            if ch.anchor == next_anchor && ch.placement == next_placement {
                return false;
            }
            ch.anchor = next_anchor;
            ch.placement = next_placement;
            true
        })
    }

    /// 开关图表的纵横比锁定标志。
    pub(crate) fn set_chart_lock_aspect(&mut self, ci: usize, lock: bool) -> bool {
        let label = if lock {
            "锁定图表纵横比"
        } else {
            "取消锁定图表纵横比"
        };
        self.mutate_chart_layout_at(ci, label, |ch| {
            if ch.lock_aspect == lock {
                return false;
            }
            ch.lock_aspect = lock;
            true
        })
    }

    /// 将图表调整为指定常用比例（如 16:9 / 4:3 / 1:1），保持宽度并自动切换为自由尺寸。
    pub(crate) fn apply_chart_aspect_ratio(&mut self, ci: usize, num: u32, den: u32) -> bool {
        let label = "设置图表比例";
        if !self.chart_edit_allowed(ci, label) {
            return false;
        }
        let next = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(ci) else {
                return false;
            };
            let mut draft = ch.clone_without_series_data();
            draft
                .apply_aspect_ratio_on_sheet(sh, num, den)
                .then_some((draft.anchor, draft.placement))
        };
        let Some((next_anchor, next_placement)) = next else {
            return false;
        };
        let ok = self.mutate_chart_layout_at(ci, label, |ch| {
            if ch.anchor == next_anchor && ch.placement == next_placement {
                return false;
            }
            ch.anchor = next_anchor;
            ch.placement = next_placement;
            true
        });
        if ok {
            self.set_status_info(if is_en() {
                format!("Chart aspect ratio set to {num}:{den}")
            } else {
                format!("已将图表比例调整为 {num}:{den}")
            });
        }
        ok
    }

    pub(crate) fn mutate_selected_chart(
        &mut self,
        label: &str,
        f: impl FnOnce(&mut Chart) -> bool,
    ) -> bool {
        let Some(ci) = self.interaction.selected_chart() else {
            return false;
        };
        self.mutate_chart_at(ci, label, f)
    }

    /// 连续控件（输入框/滑块/取色器）修改前捕获一次基准快照，保证整个输入/拖动过程只生成 1 条撤销记录。
    fn capture_chart_pending_undo(&mut self, label: &str) {
        let sh_idx = self.sheet_idx;
        if self
            .chart_studio
            .pending_undo
            .as_ref()
            .is_none_or(|(s, l, _)| *s != sh_idx || l != label)
        {
            self.flush_chart_pending_undo();
            let sh = &self.wb.sheets[sh_idx];
            self.chart_studio.pending_undo = Some((sh_idx, label.to_owned(), sh.charts.clone()));
        }
    }

    pub(crate) fn flush_chart_pending_undo(&mut self) {
        let Some((sh_idx, label, charts_before)) =
            self.chart_studio.pending_undo.take()
        else {
            return;
        };
        let Some(sh) = self.wb.sheets.get(sh_idx) else {
            return;
        };
        // A continuous Studio edit only owns chart contents. A save receipt
        // arriving while the field has focus may retire an unrelated removal.
        // Use the current queue on both sides so undo cannot replay the receipt.
        if sh.charts == charts_before {
            return;
        }
        let charts_after = sh.charts.clone();
        let deleted_after = sh.deleted_charts.clone();
        if self.net.is_some() && !self.doc.collab.room_lost {
            // Revert transient preview back to host-confirmed state before CAS submission.
            self.wb.preview_sheet_charts(sh_idx, charts_before);
            if let Err(err) = self.submit_charts_patch_in_room(
                sh_idx,
                &label,
                charts_after.to_vec(),
                deleted_after,
            ) {
                self.set_status_warn(err);
            }
            return;
        }
        self.commit_chart_tx(
            label,
            (sh_idx, self.sel.0, self.sel.1),
            ChartUndoEdit {
                sheet: sh_idx,
                charts_before,
                charts_after,
                deleted_before: deleted_after.clone(),
                deleted_after,
            },
        );
    }

    pub(crate) fn reorder_chart(&mut self, idx: usize, front: bool) {
        if !self.chart_edit_allowed(idx, "调整图表层级") { return; }
        self.flush_chart_pending_undo();
        let si = self.sheet_idx;
        if self.net.is_some() && !self.doc.collab.room_lost {
            let sh = self.wb.sheet(si);
            if idx >= sh.charts.len() { return; }
            let target = if front { sh.charts.len() - 1 } else { 0 };
            let depth = if front { sh.pictures.len() } else { 0 };
            if target == idx && sh.charts[idx].picture_depth.min(sh.pictures.len()) == depth {
                return;
            }
            let mut after = sh.charts.to_vec();
            after[idx].picture_depth = depth;
            let chart = after.remove(idx);
            after.insert(target, chart);
            let deleted = sh.deleted_charts.clone();
            if let Err(err) = self.submit_charts_patch_in_room(si, "调整图表层级", after, deleted) {
                self.set_status_warn(err);
            }
            return;
        }
        let sh = self.wb.sheet_mut(si);
        if idx >= sh.charts.len() { return; }
        let target = if front { sh.charts.len() - 1 } else { 0 };
        let depth = if front { sh.pictures.len() } else { 0 };
        if target == idx && sh.charts[idx].picture_depth.min(sh.pictures.len()) == depth { return; }
        let before = sh.charts.clone();
        sh.charts[idx].picture_depth = depth;
        let chart = sh.charts.remove(idx);
        sh.charts.insert(target, chart);
        sh.charts_dirty = true;
        let edit = ChartUndoEdit {
            sheet: si, charts_before: before, charts_after: sh.charts.clone(),
            deleted_before: sh.deleted_charts.clone(), deleted_after: sh.deleted_charts.clone(),
        };
        self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(target));
        self.commit_chart_tx("调整图表层级", (si, self.sel.0, self.sel.1), edit);
    }

    /// 删除指定下标的图表（纯内存 + 登记 `deleted_charts` 以便保存时清理 zip 部件 + 完整可撤销）。
    pub(crate) fn delete_chart_at(&mut self, idx: usize) {
        if !self.chart_edit_allowed(idx, "删除图表") { return; }
        self.flush_chart_pending_undo();
        let sh_idx = self.sheet_idx;
        if idx >= self.wb.sheets[sh_idx].charts.len() {
            return;
        }
        let charts_before = self.wb.sheets[sh_idx].charts.clone();
        let deleted_before = self.wb.sheets[sh_idx].deleted_charts.clone();

        if self.net.is_some() && !self.doc.collab.room_lost {
            let mut after = charts_before.to_vec();
            let removed = after.remove(idx);
            let mut deleted_after = deleted_before;
            if !removed.part.is_empty() && !removed.drawing.is_empty() {
                deleted_after.push((removed.drawing.clone(), removed.part.clone()));
            }
            match self.submit_charts_patch_in_room(sh_idx, "删除图表", after, deleted_after) {
                Ok(tx_id) => {
                    self.ai.pending_canvas_room_tx = Some(tx_id);
                }
                Err(err) => self.set_status_warn(err),
            }
            return;
        }

        let removed = {
            let sh = self.wb.sheet_mut(sh_idx);
            let ch = sh.charts.remove(idx);
            if !ch.part.is_empty() && !ch.drawing.is_empty() {
                sh.deleted_charts.push((ch.drawing.clone(), ch.part.clone()));
            }
            sh.charts_dirty = true;
            ch
        };
        let charts_after = self.wb.sheets[sh_idx].charts.clone();
        let deleted_after = self.wb.sheets[sh_idx].deleted_charts.clone();
        self.commit_chart_tx(
            "删除图表",
            (sh_idx, self.sel.0, self.sel.1),
            ChartUndoEdit {
                sheet: sh_idx,
                charts_before,
                charts_after,
                deleted_before,
                deleted_after,
            },
        );
        if self.interaction.selected_chart() == Some(idx) {
            self.clear_canvas_focus();
        } else if let Some(sel) = self.interaction.selected_chart()
            && sel > idx
        {
            self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(sel - 1));
        }
        let name = if removed.title.is_empty() {
            chart_kind_label(removed.kind)
        } else {
            removed.title.as_str()
        };
        self.set_status_info(if is_en() {
            format!("Deleted chart \"{name}\" (Ctrl+Z to restore)")
        } else {
            format!("已删除图表「{name}」（Ctrl+Z 可恢复）")
        });
    }

    pub(crate) fn delete_selected_chart(&mut self) {
        if let Some(ci) = self.interaction.selected_chart() {
            self.delete_chart_at(ci);
        }
    }

    /// 克隆指定图表并向右下错开 2 行 1 列（自动清空 `part`/`drawing` 以便作为新部件保存）。
    pub(crate) fn duplicate_chart_at(&mut self, idx: usize) {
        let Some(orig) = self.wb.sheet(self.sheet_idx).charts.get(idx).cloned() else {
            return;
        };
        if matches!(orig.kind, ChartKind::Unknown) {
            self.set_status_warn(pick(
                "该外部高级/未知图表类型暂不支持复制副本（仅原样保留原图）",
                "This external/unsupported chart type cannot be duplicated (original is preserved).",
            ));
            return;
        }
        let mut copy = orig;
        copy.uid = sheetcore::charts::ChartUid::next();
        copy.part.clear();
        copy.drawing.clear();
        copy.is_chartex = false;
        copy.anchor = shift_chart_anchor_in_bounds(copy.anchor, 2, 1);
        if !copy.title.is_empty() {
            copy.title = if is_en() {
                format!("{} (Copy)", copy.title)
            } else {
                format!("{} (副本)", copy.title)
            };
        }
        if self.insert_chart_in_memory(copy).is_some() {
            self.status = pick("已复制图表副本", "Chart duplicated").into();
        }
    }

    /// 懒加载并缓存本机图表样式模板列表（`TestEnv` 中隔离到临时 `LOCALAPPDATA`）。
    pub(crate) fn chart_templates(&mut self) -> &[crate::chart_ctx_menu::ChartTemplate] {
        if self.chart_studio.templates_cache.is_none() {
            self.chart_studio.templates_cache =
                Some(crate::chart_ctx_menu::load_chart_templates());
        }
        self.chart_studio.templates_cache.as_deref().unwrap_or(&[])
    }

    /// 复制或剪切指定图表到内部图表剪贴板（自动补齐跨表引用前缀，支持跨工作表 `Ctrl+V` 粘贴）。
    pub(crate) fn copy_chart_at(&mut self, ci: usize, cut: bool) -> bool {
        if cut && !self.chart_edit_allowed(ci, "剪切图表") {
            return true;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let Some(mut ch) = sh.charts.get(ci).cloned() else {
            return false;
        };
        if matches!(ch.kind, ChartKind::Unknown) {
            self.set_status_warn(pick(
                "该外部高级/未知图表类型暂不支持复制或剪切（仅原样保留原图）",
                "This external/unsupported chart type cannot be copied or cut (original is preserved).",
            ));
            return true;
        }
        let src_sheet_name = sh.name.clone();
        ch.qualify_unqualified_refs_with_sheet(&src_sheet_name);
        let sheet = sh.identity();
        self.start_canvas_object_clip();
        self.clipboard.chart_clip_obj = Some(Box::new((self.doc_uid, sheet, src_sheet_name, ch, cut)));
        self.status = if cut {
            pick("已选中待移动图表，请在本工作簿内粘贴。原图保留到移动成功",
                "Paste in this workbook to move the chart. The original stays until then.")
        } else {
            pick("已复制图表，可在本工作簿内粘贴", "Chart copied for this workbook.")
        }.into();
        true
    }

    /// 粘贴内部图表剪贴板到当前工作表（跨表粘贴自动落于当前选区并保留自由尺寸与数据源链接）。
    pub(crate) fn paste_chart_clipboard(&mut self) -> bool {
        let Some((uid, sid, src_sheet_name, mut copy, cut)) = self.clipboard.chart_clip_obj.as_deref().cloned() else {
            return false;
        };
        if !self.object_edit_allowed("粘贴图表") {
            return true;
        }
        if matches!(copy.kind, ChartKind::Unknown) {
            self.set_status_warn(pick(
                "该外部高级/未知图表类型暂不支持粘贴（仅原样保留原图）",
                "This external/unsupported chart type cannot be pasted (original is preserved).",
            ));
            return true;
        }
        let Some(src) = self.wb.sheets.iter().position(|s| {
            uid == self.doc_uid && s.identity() == sid && s.name == src_sheet_name
        }) else {
            self.set_status_warn(pick(
                "图表仍引用原工作簿。请回到原表粘贴，或复制为图片后跨簿粘贴。",
                "Chart data belongs to the original workbook. Return there, or copy as a picture.",
            ));
            return true;
        };
        let same_sheet = src == self.sheet_idx;
        let origin = copy.uid;
        copy.uid = sheetcore::charts::ChartUid::next();
        copy.part.clear();
        copy.drawing.clear();
        copy.is_chartex = false;
        copy.content_dirty = true;
        if same_sheet {
            copy.anchor = (
                copy.anchor.0.saturating_add(2),
                copy.anchor.1.saturating_add(1),
                copy.anchor.2.saturating_add(2),
                copy.anchor.3.saturating_add(1),
            );
        } else {
            let (sr, sc) = self.sel;
            let dr = copy.anchor.2.saturating_sub(copy.anchor.0).max(1);
            let dc = copy.anchor.3.saturating_sub(copy.anchor.1).max(1);
            copy.anchor = (sr, sc, sr.saturating_add(dr), sc.saturating_add(dc));
            if let ChartPlacement::FreeSize {
                width_emu,
                height_emu,
                ..
            } = copy.placement
            {
                copy.placement = ChartPlacement::FreeSize {
                    col_off: 0,
                    row_off: 0,
                    width_emu,
                    height_emu,
                }
                .normalized();
            }
        }
        if copy.placement.is_free() {
            copy.sync_free_anchor_span_on_sheet(self.wb.sheet(self.sheet_idx));
        }
        if cut {
            let Some(ci) = self.wb.sheet(src).charts.iter().position(|ch| ch.uid == origin) else {
                self.set_status_warn(pick("原图表已变动，请重新剪切", "Chart changed. Cut it again."));
                return true;
            };
            if self.wb.sheet(src).is_hidden() {
                self.set_status_warn(pick("原工作表已隐藏，请先取消隐藏", "Unhide the original sheet first."));
                return true;
            }
            self.flush_chart_pending_undo();
            let moved = if same_sheet {
                self.mutate_chart_at(ci,"移动图表",|ch| {
                    ch.anchor = copy.anchor;
                    ch.placement = copy.placement;
                    true
                })
            } else {
                self.move_chart_from_sheet(src,ci,self.sheet_idx,(self.sheet_idx,self.sel.0,self.sel.1))
            };
            if moved { self.clipboard.chart_clip_obj = None; }
            return true;
        }
        if self.insert_chart_in_memory(copy).is_some() {
            self.status = pick("已粘贴图表（可撤销）", "Chart pasted (Ctrl+Z to undo)").into();
        }
        true
    }

    fn scale_chart_export(w: f32, h: f32, lo: (f32, f32), hi: (f32, f32)) -> (f32, f32) {
        let (w, h) = (w.max(1.), h.max(1.));
        let scale = (lo.0 / w).max(lo.1 / h).max(1.).min((hi.0 / w).min(hi.1 / h));
        ((w * scale).max(1.), (h * scale).max(1.))
    }

    /// 纯内存渲染图表为指定 DPI 的 PNG 字节流（遵循当前自由尺寸 / 贴合单元格精确比例）。
    pub(crate) fn render_chart_png_bytes(
        sh: &sheetcore::Sheet,
        ch: &Chart,
        dpi: u32,
        date_system: sheetcore::DateSystem,
    ) -> Result<Vec<u8>, String> {
        let (w_px, h_px) = ch.size_px_on_sheet(sh);
        let (w, h) =
            Self::scale_chart_export(w_px as f32 * 0.75, h_px as f32 * 0.75, (72., 54.), (1600., 1200.));
        let mut ops = sheetcore::print::Out::default();
        sheetcore::print::draw_chart_in_bounds_in(ch, (0.0, 0.0, w, h), false, date_system, &mut ops);
        crate::native_print::render_out_to_png_bytes(w, h, dpi.clamp(72, 360), &ops)
            .map_err(|e| format!("{e}"))
    }

    /// 导出高清 PNG 图片文件（2× = 192 DPI / 3× = 288 DPI），原子落盘且不覆盖活动工作簿。
    pub(crate) fn export_chart_png_dialog(&mut self, idx: usize, dpi: u32) {
        let (title, png_res) = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(idx) else {
                return;
            };
            (
                ch.title.clone(),
                Self::render_chart_png_bytes(sh, ch, dpi, self.wb.date_system),
            )
        };
        let png = match png_res {
            Ok(bytes) => bytes,
            Err(err) => {
                self.set_status_warn(if is_en() {
                    format!("Failed to render chart PNG: {err}")
                } else {
                    format!("渲染图表图片失败：{err}")
                });
                return;
            }
        };
        let default_name = if title.trim().is_empty() {
            format!("chart_{}.png", idx + 1)
        } else {
            let clean: String = title
                .chars()
                .map(|c| match c {
                    '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            format!("{clean}.png")
        };
        let Some(path) = crate::native_dialog::FileDialog::new()
            .add_filter(pick("PNG 高清图片", "PNG Image"), &["png"])
            .set_file_name(&default_name)
            .save_file()
        else {
            return;
        };
        let Some(target) = self.selected_export_target(&path) else {
            return;
        };
        match target.write_export(|stage| Ok(std::fs::write(stage, &png)?)) {
            Ok(()) => {
                self.status = if is_en() {
                    format!("Saved chart PNG ({dpi} DPI): {}", path.display())
                } else {
                    format!("已另存为高清图表图片（{dpi} DPI）：{}", path.display())
                };
            }
            Err(e) => {
                self.set_status_warn(if is_en() {
                    format!("Failed to save chart PNG: {e}")
                } else {
                    format!("保存图表图片失败：{e}")
                });
            }
        }
    }

    /// 跨工作表原子移动图表（自动补齐源工作表引用，支持本地单步撤销与局域网原子房间事务）。
    pub(crate) fn move_chart_to_sheet(&mut self, ci: usize, target_sheet: usize) -> bool {
        if !self.chart_edit_allowed(ci, "移动图表") {
            return false;
        }
        self.flush_chart_pending_undo();
        let src_sheet = self.sheet_idx;
        let focus = (src_sheet, self.sel.0, self.sel.1);
        self.move_chart_from_sheet(src_sheet, ci, target_sheet, focus)
    }

    fn move_chart_from_sheet(
        &mut self,
        src_sheet: usize,
        ci: usize,
        target_sheet: usize,
        focus: (usize, u32, u32),
    ) -> bool {
        if self.wb.sheets.get(target_sheet).is_none_or(|sh| sh.is_hidden()) {
            self.set_status_warn(pick("目标工作表已隐藏或不可访问", "The target worksheet is hidden or unavailable"));
            return false;
        }
        let patch = match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_move_chart(
            &self.wb,
            src_sheet,
            ci,
            target_sheet,
            "移动图表",
        ) {
            Ok(p) => p,
            Err(err) => {
                self.set_status_warn(err.message());
                return false;
            }
        };
        self.submit_prepared_chart_move(patch, target_sheet, focus)
    }

    fn submit_prepared_chart_move(
        &mut self,
        patch: sheetcore::canvas_sync::CanvasObjectsPatch,
        target_sheet: usize,
        focus: (usize, u32, u32),
    ) -> bool {
        if self.net.is_some() && !self.doc.collab.room_lost {
            match self.submit_canvas_objects_in_room(patch) {
                Ok(tx_id) => {
                    self.ai.pending_canvas_room_tx = Some(tx_id);
                    return true;
                }
                Err(err) => {
                    self.set_status_warn(err);
                    return false;
                }
            }
        }
        let target_name = self
            .wb
            .sheets
            .get(target_sheet)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        match self.execute_local_tx(
            sheetcore::tx::TxIntent::from_canvas_objects(std::sync::Arc::new(patch), true),
            Some("移动图表".into()),
            focus,
        ) {
            Ok(_) => {
                if self.sheet_idx != target_sheet && !self.switch_sheet_view(target_sheet) {
                    // The transaction succeeded. Never apply the destination's
                    // object index to a different sheet if navigation failed.
                    self.clear_canvas_focus();
                    self.set_status_warn(pick("已移动图表，但未能切换到目标工作表", "Chart moved, but the destination could not be activated"));
                    return true;
                }
                let new_idx = self
                    .wb
                    .sheet(target_sheet)
                    .charts
                    .len()
                    .saturating_sub(1);
                self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(new_idx));
                self.set_status_info(if is_en() {
                    format!("Moved chart to \"{target_name}\" (Ctrl+Z to undo)")
                } else {
                    format!("已将图表移动到「{target_name}」（Ctrl+Z 可撤销）")
                });
                true
            }
            Err(_) => {
                self.set_status_warn(pick("移动图表失败", "Failed to move chart"));
                false
            }
        }
    }

    /// 新建工作表并将指定图表移入（本地离线模式可用）。
    pub(crate) fn move_chart_to_new_sheet(&mut self, ci: usize) -> bool {
        if self.net.is_some() && !self.doc.collab.room_lost {
            self.set_status_warn(pick(
                "协作房间请先新建工作表，再从「移动到工作表」选择目标表",
                "Create the sheet first in a shared session, then move the chart to it",
            ));
            return false;
        }
        if !self.chart_edit_allowed(ci, "移动图表") {
            return false;
        }
        if let Some(reason) = self.chart_content_readonly_reason(ci) {
            self.set_status_warn(reason);
            return false;
        }
        if self
            .wb
            .protection
            .as_ref()
            .is_some_and(|p| p.lock_structure)
        {
            self.set_status_warn(pick(
                "工作簿结构受保护，无法新建工作表",
                "Workbook structure is protected; cannot add a worksheet",
            ));
            return false;
        }
        self.flush_chart_pending_undo();
        let src_sheet = self.sheet_idx;
        let prev_focus = (src_sheet, self.sel.0, self.sel.1);
        let base = pick("图表", "Chart");
        let mut n = 1usize;
        let name = loop {
            let cand = format!("{base} {n}");
            if !self
                .wb
                .sheets
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&cand))
            {
                break cand;
            }
            n += 1;
        };
        let sheet = Box::new(sheetcore::model::Sheet::new_blank(&name));
        let patch = match sheetcore::canvas_sync::CanvasObjectsPatch::prepare_move_chart_to_append(
            &self.wb,
            src_sheet,
            ci,
            &sheet,
            "移动图表",
        ) {
            Ok(patch) => patch,
            Err(err) => {
                self.set_status_warn(err.message());
                return false;
            }
        };
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append { sheet },
        );
        if self
            .execute_local_tx(intent, Some(format!("新建工作表「{name}」")), prev_focus)
            .is_err()
        {
            self.set_status_warn(pick("无法新建图表工作表", "Failed to create chart worksheet"));
            return false;
        }
        let target_sheet = self.wb.sheets.len().saturating_sub(1);
        self.submit_prepared_chart_move(patch, target_sheet, prev_focus)
    }

    /// 立即从源工作表引用刷新指定图表的系列缓存。
    pub(crate) fn refresh_chart_data_at(&mut self, ci: usize) -> bool {
        if let Some(reason) = self.chart_content_readonly_reason(ci) {
            self.set_status_warn(reason);
            return false;
        }
        let Some(orig) = self.wb.sheet(self.sheet_idx).charts.get(ci).cloned() else {
            return false;
        };
        let sys = self.wb.date_system;
        let styles = self.wb.styles.clone();
        let mut ch_copy = orig.clone();
        sheetcore::charts::refresh_chart_from_sheets(
            &mut ch_copy,
            &self.wb.sheets,
            self.sheet_idx,
            Some(&styles),
            sys,
        );
        if ch_copy != orig {
            let ok = self.mutate_chart_at(ci, "刷新图表系列引用", |ch| {
                *ch = ch_copy;
                true
            });
            if ok && (self.net.is_none() || self.doc.collab.room_lost) {
                self.status = pick(
                    "已按引用刷新所有系列数据",
                    "Refreshed all series from cell references",
                )
                .into();
            }
            ok
        } else {
            self.status = pick("系列数据已是最新", "Series data is already up to date").into();
            false
        }
    }

    /// 套用指定名称的本机图表样式模板到当前图表（可单步撤销，协作同步）。
    pub(crate) fn apply_chart_template_by_name(&mut self, ci: usize, name: &str) -> bool {
        let Some(tpl) = self
            .chart_templates()
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .cloned()
        else {
            self.set_status_warn(pick("找不到该图表模板", "Chart template not found"));
            return false;
        };
        let sheet_snap = self.wb.sheet(self.sheet_idx).clone();
        let ok = self.mutate_chart_at(ci, "套用图表模板", |ch| {
            let before_style = ch.style.clone();
            let before_legend = (ch.legend, ch.legend_pos.clone());
            let before_labels = (ch.show_labels, ch.label_opts.clone());
            let before_analytics = ch.analytics.clone();
            let before_layout = (ch.anchor, ch.placement, ch.lock_aspect);
            tpl.apply_to_chart(ch, &sheet_snap);
            ch.style != before_style
                || (ch.legend, ch.legend_pos.clone()) != before_legend
                || (ch.show_labels, ch.label_opts.clone()) != before_labels
                || ch.analytics != before_analytics
                || (ch.anchor, ch.placement, ch.lock_aspect) != before_layout
        });
        if ok && (self.net.is_none() || self.doc.collab.room_lost) {
            self.status = if is_en() {
                format!("Applied chart template \"{}\"", tpl.name)
            } else {
                format!("已套用图表模板「{}」", tpl.name)
            };
        }
        ok
    }

    /// 功能区入口：对当前选中的图表执行与右键菜单相同的动作。
    pub(crate) fn selected_chart_action(&mut self, act: crate::chart_ctx_menu::ChartCtxAction) {
        if let Some(ci) = self.interaction.selected_chart() {
            self.apply_chart_ctx_action(ci, act);
        }
    }

    /// 分发图表右键菜单与顶部迷你工具条的所有动作。
    pub(crate) fn apply_chart_ctx_action(
        &mut self,
        ci: usize,
        act: crate::chart_ctx_menu::ChartCtxAction,
    ) {
        use crate::chart_ctx_menu::ChartCtxAction as A;
        if ci >= self.wb.sheet(self.sheet_idx).charts.len() {
            return;
        }
        self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        match act {
            A::CopyChart => {
                self.copy_chart_at(ci, false);
            }
            A::CutChart => {
                self.copy_chart_at(ci, true);
            }
            A::PasteChart => {
                self.paste_chart_clipboard();
            }
            A::DuplicateChart => self.duplicate_chart_at(ci),
            A::DeleteChart => self.delete_chart_at(ci),
            A::SetTheme(tid) => {
                self.mutate_chart_at(ci, "切换图表主题", |ch| {
                    if ch.style.theme == tid {
                        return false;
                    }
                    ch.style.theme = tid;
                    true
                });
            }
            A::ToggleCardShadow => {
                self.mutate_chart_at(ci, "切换卡片投影", |ch| {
                    ch.style.show_card_shadow = !ch.style.show_card_shadow;
                    true
                });
            }
            A::ToggleRoundedBars => {
                self.mutate_chart_at(ci, "切换柱体圆角", |ch| {
                    ch.style.rounded_bars = !ch.style.rounded_bars;
                    true
                });
            }
            A::SetBgThemeDefault => {
                self.mutate_chart_at(ci, "重置图表背景填充", |ch| {
                    if !ch.style.transparent_bg && ch.style.bg_color.is_none() {
                        return false;
                    }
                    ch.style.transparent_bg = false;
                    ch.style.bg_color = None;
                    true
                });
            }
            A::SetBgTransparent => {
                self.mutate_chart_at(ci, "设为无填充透明背景", |ch| {
                    if ch.style.transparent_bg && ch.style.bg_color.is_none() {
                        return false;
                    }
                    ch.style.transparent_bg = true;
                    ch.style.bg_color = None;
                    true
                });
            }
            A::SetBgColor(c) => {
                self.mutate_chart_at(ci, "设置图表背景填充色", |ch| {
                    if !ch.style.transparent_bg && ch.style.bg_color == Some(c) {
                        return false;
                    }
                    ch.style.transparent_bg = false;
                    ch.style.bg_color = Some(c);
                    true
                });
            }
            A::SetBorderThemeDefault => {
                self.mutate_chart_at(ci, "重置图表外框轮廓", |ch| {
                    if !ch.style.no_border
                        && ch.style.border_color.is_none()
                        && ch.style.border_width_pt == 0.0
                    {
                        return false;
                    }
                    ch.style.no_border = false;
                    ch.style.border_color = None;
                    ch.style.border_width_pt = 0.0;
                    true
                });
            }
            A::SetNoBorder => {
                self.mutate_chart_at(ci, "隐藏图表外框轮廓", |ch| {
                    if ch.style.no_border {
                        return false;
                    }
                    ch.style.no_border = true;
                    ch.style.border_color = None;
                    ch.style.border_width_pt = 0.0;
                    true
                });
            }
            A::SetBorderColor(c) => {
                self.mutate_chart_at(ci, "设置图表外框颜色", |ch| {
                    if !ch.style.no_border && ch.style.border_color == Some(c) {
                        return false;
                    }
                    ch.style.no_border = false;
                    ch.style.border_color = Some(c);
                    true
                });
            }
            A::SetBorderWidthPt(pt) => {
                let norm = (pt.clamp(0.5, 6.0) * 100.0).round() / 100.0;
                self.mutate_chart_at(ci, "设置图表外框线宽", |ch| {
                    if !ch.style.no_border && (ch.style.border_width_pt - norm).abs() < 0.005 {
                        return false;
                    }
                    ch.style.no_border = false;
                    ch.style.border_width_pt = norm;
                    true
                });
            }
            A::SetSizeUnit(u) => {
                self.chart_studio.size_unit = u;
            }
            A::SetPlacementFree(free) => {
                self.set_chart_placement_mode(ci, free);
            }
            A::ApplyAspectRatio(num, den) => {
                self.apply_chart_aspect_ratio(ci, num, den);
            }
            A::SetLockAspect(lock) => {
                self.set_chart_lock_aspect(ci, lock);
            }
            A::SnapToGrid => {
                self.snap_chart_to_grid(ci);
            }
            A::ChangeKind(k) => {
                self.mutate_chart_at(ci, "更改图表类型", |ch| {
                    if ch.kind == k {
                        return false;
                    }
                    set_chart_kind(ch, k);
                    if k == ChartKind::Doughnut {
                        ch.analytics.show_center_kpi = true;
                    }
                    if matches!(
                        k,
                        ChartKind::Waterfall
                            | ChartKind::Funnel
                            | ChartKind::Treemap
                            | ChartKind::Pie
                            | ChartKind::Doughnut
                    ) && !chart_has_visible_data_labels(ch)
                    {
                        enable_default_data_labels(ch);
                    }
                    true
                });
            }
            A::ToggleTitle => {
                let default_title = pick("图表标题", "Chart Title").to_owned();
                self.mutate_chart_at(ci, "切换图表标题", |ch| {
                    if ch.title.is_empty() {
                        ch.title = default_title;
                    } else {
                        ch.title.clear();
                    }
                    true
                });
            }
            A::EditTitleModal => {
                if let Some(reason) = self.chart_content_readonly_reason(ci) {
                    self.set_status_warn(reason);
                    return;
                }
                if let Some((title, subtitle)) = self
                    .wb
                    .sheet(self.sheet_idx)
                    .charts
                    .get(ci)
                    .map(|ch| (ch.title.clone(), ch.subtitle.clone()))
                {
                    self.chart_studio.inline_title_modal = Some(crate::canvas_objects::ObjectDraft::new(ci, (title, subtitle)));
                }
            }
            A::ToggleLabels => self.toggle_selected_chart_labels(),
            A::ToggleLegend => {
                self.mutate_chart_at(ci, "切换图表图例", |ch| {
                    ch.legend = !ch.legend;
                    if ch.legend && ch.legend_pos.is_empty() {
                        ch.legend_pos = "r".into();
                    }
                    true
                });
            }
            A::SetLegendPos(code) => {
                self.mutate_chart_at(ci, "调整图例位置", |ch| {
                    if ch.legend && ch.legend_pos == code {
                        return false;
                    }
                    ch.legend = true;
                    ch.legend_pos = code.to_owned();
                    true
                });
            }
            A::ToggleMajorGrid => {
                self.mutate_chart_at(ci, "切换主要网格线", |ch| {
                    if !ch.kind.is_cartesian() {
                        return false;
                    }
                    ch.y_axis.show_major_grid = !ch.y_axis.show_major_grid;
                    true
                });
            }
            A::ToggleTrendline => self.toggle_selected_chart_trendline(),
            A::ToggleExtrema => {
                self.mutate_chart_at(ci, "切换高低极值标注", |ch| {
                    if !chart_control_capabilities(ch.kind).extrema {
                        return false;
                    }
                    ch.analytics.highlight_extrema = !ch.analytics.highlight_extrema;
                    true
                });
            }
            A::ToggleGrowthBadge => {
                self.mutate_chart_at(ci, "切换增长率徽章", |ch| {
                    ch.analytics.show_growth_badge = !ch.analytics.show_growth_badge;
                    true
                });
            }
            A::SetFontScalePct(pct) => {
                let norm = if pct == 100 { 0 } else { pct.clamp(75, 150) };
                self.mutate_chart_at(ci, "调整图表字号", |ch| {
                    if ch.style.font_scale_pct == norm {
                        return false;
                    }
                    ch.style.font_scale_pct = norm;
                    true
                });
            }
            A::SelectData => {
                self.chart_studio.active_tab = ChartStudioTab::Data;
                self.open_chart_studio_for_selected();
            }
            A::SwitchRowCol => self.switch_selected_chart_row_col(),
            A::OpenFilterPopover => {
                let anchor = self
                    .chart_studio
                    .last_side_bar_rect
                    .or(self.chart_studio.last_selected_chart_rect)
                    .unwrap_or_else(|| Rect::from_min_size(Pos2::new(260.0, 180.0), Vec2::splat(28.0)));
                self.open_or_toggle_chart_popover(
                    ci,
                    chart_view::ChartSidePopoverKind::Filter,
                    Some(anchor),
                );
            }
            A::RefreshData => {
                self.refresh_chart_data_at(ci);
            }
            A::CopyAsPicture => self.copy_chart_as_picture(ci),
            A::ExportPng(dpi) => self.export_chart_png_dialog(ci, dpi),
            A::ExportSvg => self.export_chart_svg_dialog(ci),
            A::OpenSaveTemplateModal => {
                if let Some(ch) = self.wb.sheet(self.sheet_idx).charts.get(ci) {
                    let default_name = if !ch.title.trim().is_empty() {
                        ch.title.trim().chars().take(24).collect()
                    } else {
                        format!("{} 模板", chart_theme_label(ch.style.theme))
                    };
                    self.chart_studio.template_save_modal = Some(Box::new(
                        crate::chart_ctx_menu::ChartTemplateSaveModal {
                            chart_idx: ci,
                            chart_uid: ch.uid.raw(),
                            name: default_name,
                            include_size: ch.placement.is_free(),
                            error: None,
                        },
                    ));
                }
            }
            A::ApplyTemplate(name) => {
                self.apply_chart_template_by_name(ci, &name);
            }
            A::DeleteTemplate(name) => match crate::chart_ctx_menu::delete_chart_template(&name) {
                Ok(list) => {
                    self.chart_studio.templates_cache = Some(list);
                    self.status = if is_en() {
                        format!("Deleted chart template \"{name}\"")
                    } else {
                        format!("已删除图表模板「{name}」")
                    };
                }
                Err(err) => self.set_status_warn(err),
            },
            A::MoveToSheet(target_sheet) => {
                self.move_chart_to_sheet(ci, target_sheet);
            }
            A::MoveToNewSheet => {
                self.move_chart_to_new_sheet(ci);
            }
            A::BringToFront => self.reorder_chart(ci, true),
            A::SendToBack => self.reorder_chart(ci, false),
            A::Rotate90Cw => {
                self.mutate_chart_layout_at(ci, "旋转图表", |ch| {
                    ch.rotation =
                        (ch.rotation.rem_euclid(360 * 60_000) + 90 * 60_000) % (360 * 60_000);
                    true
                });
            }
            A::ResetRotation => {
                self.mutate_chart_layout_at(ci, "复位图表旋转", |ch| {
                    if ch.rotation.rem_euclid(360 * 60_000) == 0 {
                        return false;
                    }
                    ch.rotation = 0;
                    true
                });
            }
            A::OpenFormatStudio => {
                self.chart_studio.active_tab = ChartStudioTab::Style;
                self.open_chart_studio_for_selected();
            }
        }
    }

    /// 渲染「另存为图表模板」弹窗。
    pub(crate) fn draw_chart_template_save_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.chart_studio.template_save_modal.take() else {
            return;
        };
        let valid_chart = self
            .wb
            .sheet(self.sheet_idx)
            .charts
            .get(modal.chart_idx)
            .is_some_and(|ch| ch.uid.raw() == modal.chart_uid);
        if !valid_chart {
            return;
        }
        match crate::chart_ctx_menu::draw_save_template_modal(ctx, &mut modal) {
            crate::chart_ctx_menu::SaveTemplateModalOutcome::KeepOpen => {
                self.chart_studio.template_save_modal = Some(modal);
            }
            crate::chart_ctx_menu::SaveTemplateModalOutcome::Cancel => {}
            crate::chart_ctx_menu::SaveTemplateModalOutcome::Confirm { name, include_size } => {
                let tpl = {
                    let ch = &self.wb.sheet(self.sheet_idx).charts[modal.chart_idx];
                    crate::chart_ctx_menu::ChartTemplate::from_chart(name.clone(), ch, include_size)
                };
                match crate::chart_ctx_menu::save_chart_template(tpl) {
                    Ok(list) => {
                        self.chart_studio.templates_cache = Some(list);
                        self.set_status_info(if is_en() {
                            format!("Saved chart template \"{name}\"")
                        } else {
                            format!("已保存图表样式模板「{name}」")
                        });
                    }
                    Err(err) => {
                        modal.error = Some(err);
                        self.chart_studio.template_save_modal = Some(modal);
                    }
                }
            }
        }
    }

    /// 一键行列互换（Switch Row / Column）
    pub(crate) fn switch_selected_chart_row_col(&mut self) {
        let Some(ci) = self.interaction.selected_chart() else {
            return;
        };
        if let Some(reason) = self.chart_content_readonly_reason(ci) {
            self.set_status_warn(reason);
            return;
        }
        let Some(mut draft) = self.wb.sheet(self.sheet_idx).charts.get(ci).cloned() else {
            return;
        };
        if !draft.pivot_source.is_empty() {
            self.set_status_warn(pick(
                "数据透视图的行列结构由关联的数据透视表决定，请在透视表字段面板中调整行/列字段",
                "PivotChart row/column layout is controlled by its linked PivotTable. Adjust Row/Column fields in the PivotTable panel.",
            ));
            return;
        }
        let ok = switch_row_column(
            &mut draft,
            &self.wb.sheets,
            self.sheet_idx,
            Some(&self.wb.styles),
            self.wb.date_system,
        );
        if !ok {
            self.status = pick(
                "无法识别该图表的连续源数据区域，请在「数据」页手动指定数据区域",
                "Could not detect a contiguous source range. Specify the data range on the Data tab.",
            )
            .into();
            return;
        }
        let sw = draft.style.switch_row_col;
        let n_ser = draft.series.len();
        if !self.mutate_chart_at(ci, "图表行列互换", |ch| {
            *ch = draft;
            true
        }) {
            return;
        }
        if self.net.is_some() && !self.doc.collab.room_lost {
            self.status = pick(
                "已请求图表行列互换，等待确认",
                "Requested chart switch; waiting for confirmation",
            )
            .into();
            return;
        }
        self.status = if is_en() {
            format!(
                "Switched to {} ({} series)",
                if sw { "series in rows" } else { "series in columns" },
                n_ser
            )
        } else {
            format!(
                "已切换为{}（{} 个系列）",
                if sw { "按行作系列" } else { "按列作系列" },
                n_ser
            )
        };
    }

    /// 快捷开关数据标签
    pub(crate) fn toggle_selected_chart_labels(&mut self) {
        let mut now_on = false;
        let ok = self.mutate_selected_chart("切换数据标签", |ch| {
            let caps = chart_label_capabilities(ch);
            if !caps.supports_value
                && !caps.supports_category
                && !caps.supports_series
                && !caps.supports_percent
            {
                return false;
            }
            if chart_has_visible_data_labels(ch) {
                clear_all_data_labels(ch);
                now_on = false;
            } else {
                enable_default_data_labels(ch);
                now_on = true;
            }
            true
        });
        if ok {
            self.status = if now_on {
                pick("已显示图表数据标签", "Chart data labels shown").into()
            } else {
                pick("已隐藏图表数据标签", "Chart data labels hidden").into()
            };
        }
    }

    /// 快捷开关首条线性趋势线（含回归公式与 R²）
    pub(crate) fn toggle_selected_chart_trendline(&mut self) {
        let mut added = false;
        let ok = self.mutate_selected_chart("切换趋势线", |ch| {
            if !crate::chart_ctx_menu::trendline_capable_kind(ch.kind) {
                return false;
            }
            let Some(s) = ch.series.first_mut() else {
                return false;
            };
            if s.trendlines.is_empty() {
                s.trendlines.push(Trendline {
                    kind: TrendlineKind::Linear,
                    show_equation: true,
                    show_r2: true,
                    ..Default::default()
                });
                added = true;
            } else {
                s.trendlines.clear();
                added = false;
            }
            true
        });
        if ok {
            self.status = if added {
                pick(
                    "已添加线性回归趋势线（显示公式与 R²）",
                    "Added linear trendline (with equation and R²)",
                )
                .into()
            } else {
                pick("已移除趋势线", "Trendline removed").into()
            };
        }
    }

    /// 导出出版级无损矢量 SVG 文件
    pub(crate) fn export_chart_svg_dialog(&mut self, idx: usize) {
        let (ch, svg_w, svg_h) = {
            let sh = self.wb.sheet(self.sheet_idx);
            let Some(ch) = sh.charts.get(idx) else {
                return;
            };
            let (w_px, h_px) = ch.size_px_on_sheet(sh);
            let (svg_w, svg_h) = if w_px > 0. && h_px > 0. {
                Self::scale_chart_export(w_px as f32, h_px as f32, (160., 120.), (4000., 3000.))
            } else {
                (960., 560.)
            };
            (ch.clone(), svg_w, svg_h)
        };
        let default_name = if ch.title.trim().is_empty() {
            format!("chart_{}.svg", idx + 1)
        } else {
            let clean: String = ch
                .title
                .chars()
                .map(|c| match c {
                    '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                    _ => c,
                })
                .collect();
            format!("{clean}.svg")
        };
        let Some(path) = crate::native_dialog::FileDialog::new()
            .add_filter(pick("矢量图 SVG", "SVG Vector Image"), &["svg"])
            .set_file_name(&default_name)
            .save_file()
        else {
            return;
        };
        let Some(target) = self.selected_export_target(&path) else { return };
        let total_pts: usize = ch.series.iter().map(|s| s.vals.len()).sum();
        if total_pts > 16_000 {
            if self.chart_studio.bg_svg_export_rx.is_some() {
                self.status = pick(
                    "正在后台导出 SVG，请稍候…",
                    "An SVG export is already running in background…",
                )
                .into();
                return;
            }
            let ds = self.wb.date_system;
            let out_path = path.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.chart_studio.bg_svg_export_rx = Some(rx);
            self.status = if is_en() {
                format!("Exporting vector SVG in background: {}", path.display())
            } else {
                format!("正在后台导出高清矢量图：{}", path.display())
            };
            let _ = crate::recalc_sched::bg_calc_worker_pool().submit(move || {
                let svg = sheetcore::chart_svg::render_chart_svg(&ch, svg_w, svg_h, ds);
                let res = target
                    .write_export(|stage| Ok(std::fs::write(stage, svg)?))
                    .map(|()| out_path)
                    .map_err(|e| format!("{e}"));
                let _ = tx.send(res);
            });
            return;
        }
        let svg = sheetcore::chart_svg::render_chart_svg(&ch, svg_w, svg_h, self.wb.date_system);
        match target.write_export(|stage| Ok(std::fs::write(stage, svg)?)) {
            Ok(()) => {
                self.status = if is_en() {
                    format!("Exported vector SVG: {}", path.display())
                } else {
                    format!("已导出高清矢量图：{}", path.display())
                };
            }
            Err(e) => {
                self.status = if is_en() {
                    format!("Failed to export SVG: {e}")
                } else {
                    format!("导出 SVG 失败：{e}")
                };
            }
        }
    }

    pub(crate) fn poll_bg_svg_export(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.chart_studio.bg_svg_export_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                self.chart_studio.bg_svg_export_rx = None;
                self.status = if is_en() {
                    format!("Exported vector SVG: {}", path.display())
                } else {
                    format!("已导出高清矢量图：{}", path.display())
                };
            }
            Ok(Err(e)) => {
                self.chart_studio.bg_svg_export_rx = None;
                crate::doc_io::save::keep_window_open_after_failure(self);
                self.status = if is_en() {
                    format!("Failed to export SVG: {e}")
                } else {
                    format!("导出 SVG 失败：{e}")
                };
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.chart_studio.bg_svg_export_rx = None;
                self.status = crate::i18n::pick("导出 SVG 失败：后台任务意外中止", "Failed to export SVG: the worker stopped").into();
                crate::doc_io::save::keep_window_open_after_failure(self);
            }
        }
    }

    /// 分发图表实时交互层（图例点击/双击隔离、快捷浮条按钮、双击标题重命名）
    pub(crate) fn apply_chart_interaction(
        &mut self,
        ci: usize,
        out: chart_view::ChartInteractionOut,
    ) {
        if let Some(si) = out.isolated_legend_series {
            self.mutate_chart_at(ci, "聚焦图例系列", |ch| {
                if si >= ch.series.len() {
                    return false;
                }
                let others_hidden = ch
                    .series
                    .iter()
                    .enumerate()
                    .all(|(i, s)| i == si || s.hidden);
                if others_hidden && !ch.series[si].hidden {
                    for s in &mut ch.series {
                        s.hidden = false;
                    }
                } else {
                    for (i, s) in ch.series.iter_mut().enumerate() {
                        s.hidden = i != si;
                    }
                }
                true
            });
            return;
        }
        if let Some(si) = out.toggled_legend_series {
            self.mutate_chart_at(ci, "切换系列显隐", |ch| {
                let visible_cnt = ch.series.iter().filter(|x| !x.hidden).count();
                if let Some(s) = ch.series.get_mut(si) {
                    if !s.hidden && visible_cnt <= 1 {
                        // 不允许把最后一个可见系列也隐藏导致全空
                        return false;
                    }
                    s.hidden = !s.hidden;
                    true
                } else {
                    false
                }
            });
            return;
        }
        if out.title_double_clicked {
            if let Some(reason) = self.chart_content_readonly_reason(ci) {
                self.set_status_warn(reason);
                return;
            }
            if let Some((title, subtitle)) = self
                .wb
                .sheet(self.sheet_idx)
                .charts
                .get(ci)
                .map(|ch| (ch.title.clone(), ch.subtitle.clone()))
            {
                self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
                self.chart_studio.inline_title_modal = Some(crate::canvas_objects::ObjectDraft::new(ci, (title, subtitle)));
            }
            return;
        }
        if let Some(act) = out.quick_action {
            self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
            match act {
                chart_view::ChartQuickAction::ToggleLabels => self.toggle_selected_chart_labels(),
                chart_view::ChartQuickAction::OpenStudio => self.open_chart_studio_for_selected(),
                chart_view::ChartQuickAction::OpenElements => {
                    self.open_or_toggle_chart_popover(
                        ci,
                        chart_view::ChartSidePopoverKind::Elements,
                        out.quick_action_anchor,
                    );
                }
                chart_view::ChartQuickAction::OpenStyles => {
                    self.open_or_toggle_chart_popover(
                        ci,
                        chart_view::ChartSidePopoverKind::Styles,
                        out.quick_action_anchor,
                    );
                }
                chart_view::ChartQuickAction::OpenFilter => {
                    self.open_or_toggle_chart_popover(
                        ci,
                        chart_view::ChartSidePopoverKind::Filter,
                        out.quick_action_anchor,
                    );
                }
                chart_view::ChartQuickAction::ToggleStudio => {
                    use crate::app_state::{CloseReason, RightSidebarSlot};
                    self.chart_studio.active_popover = None;
                    if self.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio) {
                        self.close_non_ai_sidebar(
                            RightSidebarSlot::ChartStudio,
                            CloseReason::UserDismiss,
                        );
                    } else {
                        self.open_chart_studio_for_selected();
                    }
                }
                chart_view::ChartQuickAction::CopyPicture => self.copy_chart_as_picture(ci),
                chart_view::ChartQuickAction::Duplicate => self.duplicate_chart_at(ci),
                chart_view::ChartQuickAction::Delete => self.delete_chart_at(ci),
            }
        }
    }

    /// 计算当前选中图表在工作表网格上需要绘制的源区域高亮框。
    ///
    /// 设计约束：
    /// - 源区域高亮严格使用固定语义色，**绝不读取图表的配色主题或系列颜色（`series_rgb`）**，
    ///   因此切换图表套色/主题或修改系列颜色时，工作表上的原数据区与透视表绝不会跟着变色。
    /// - 联动数据透视图（`!ch.pivot_source.is_empty()`）对齐 Excel：不在透视表单元格上叠加高亮框。
    /// - 普通图表若引用了（原生或外部）透视表内的局部单元格，仅绘制固定语义色的细外框（`fill_alpha = 0`），
    ///   不叠加半透明底色遮罩，避免染变原透视表配色。
    pub(crate) fn collect_selected_chart_source_highlights(&self) -> Vec<ChartSourceHighlightBox> {
        let Some(ch) = self.chart_at_sel() else {
            return Vec::new();
        };
        if matches!(ch.kind, ChartKind::Unknown) || !ch.pivot_source.is_empty() {
            return Vec::new();
        }
        let cur_sheet = &self.wb.sheet(self.sheet_idx).name;
        let pivot_rects = self.excluded_pivot_rects_on_sheet(self.sheet_idx);
        let fill_alpha_for = |rect: (u32, u32, u32, u32), base_alpha: u8| -> u8 {
            if pivot_rects
                .iter()
                .any(|&pr| crate::pivot_ui::rect_overlaps(rect, pr))
            {
                0
            } else {
                base_alpha
            }
        };

        let mut out = Vec::new();
        let mut drawn_cats = std::collections::HashSet::new();
        let mut drawn_names = std::collections::HashSet::new();
        let mut drawn_vals = std::collections::HashSet::new();
        let mut drawn_sizes = std::collections::HashSet::new();
        for s in &ch.series {
            if s.hidden {
                continue;
            }
            if let Some((sh_opt, rect)) = sheetcore::charts::parse_ref_rect(&s.cat_ref)
                && sh_opt.as_deref().is_none_or(|n| n.eq_ignore_ascii_case(cur_sheet))
                && drawn_cats.insert(rect)
            {
                out.push(ChartSourceHighlightBox {
                    rect,
                    color: CHART_SOURCE_CAT_COLOR,
                    fill_alpha: fill_alpha_for(rect, 18),
                });
            }
            if let Some((sh_opt, rect)) = sheetcore::charts::parse_ref_rect(&s.name_ref)
                && sh_opt.as_deref().is_none_or(|n| n.eq_ignore_ascii_case(cur_sheet))
                && drawn_names.insert(rect)
            {
                out.push(ChartSourceHighlightBox {
                    rect,
                    color: CHART_SOURCE_NAME_COLOR,
                    fill_alpha: fill_alpha_for(rect, 22),
                });
            }
            if let Some((sh_opt, rect)) = sheetcore::charts::parse_ref_rect(&s.val_ref)
                && sh_opt.as_deref().is_none_or(|n| n.eq_ignore_ascii_case(cur_sheet))
                && drawn_vals.insert(rect)
            {
                out.push(ChartSourceHighlightBox {
                    rect,
                    color: CHART_SOURCE_VAL_COLOR,
                    fill_alpha: fill_alpha_for(rect, 20),
                });
            }
            if let Some((sh_opt, rect)) = sheetcore::charts::parse_ref_rect(&s.size_ref)
                && sh_opt.as_deref().is_none_or(|n| n.eq_ignore_ascii_case(cur_sheet))
                && drawn_sizes.insert(rect)
            {
                out.push(ChartSourceHighlightBox {
                    rect,
                    color: CHART_SOURCE_SIZE_COLOR,
                    fill_alpha: fill_alpha_for(rect, 20),
                });
            }
        }
        out
    }

    /// 选中图表时，在工作表网格上用固定语义色框出其源区域（与图表自身外观配色完全解耦）。
    /// 每个源区域按冻结/拆分窗格象限切分并独立裁剪：正文区高亮严格裁在冻结线外侧，
    /// 冻结末行/末列尾边不跳进滚动区，跨冻结线区域不绘制多余接缝内边。
    pub(crate) fn paint_selected_chart_source_highlight(
        &self,
        painter: &egui::Painter,
        quads_for: &dyn Fn((u32, u32, u32, u32)) -> Vec<(Rect, Rect, [bool; 4])>,
    ) {
        let boxes = self.collect_selected_chart_source_highlights();
        if boxes.is_empty() {
            return;
        }
        let grid_pal = self.effective_grid_palette();
        let dark_canvas = grid_pal.is_dark_canvas();
        let is_hc = grid_pal.theme == crate::theme::AppTheme::HighContrast;
        let stroke_w = if is_hc { 2.0_f32 } else { 1.75_f32 };
        for item in boxes {
            let paint_col = if is_hc || dark_canvas {
                if item.color == CHART_SOURCE_VAL_COLOR {
                    Color32::from_rgb(96, 165, 250)
                } else if item.color == CHART_SOURCE_CAT_COLOR {
                    Color32::from_rgb(167, 139, 250)
                } else if item.color == CHART_SOURCE_NAME_COLOR {
                    Color32::from_rgb(52, 211, 153)
                } else {
                    Color32::from_rgb(251, 191, 36)
                }
            } else {
                item.color
            };
            let fill = (item.fill_alpha > 0).then(|| {
                Color32::from_rgba_unmultiplied(
                    paint_col.r(),
                    paint_col.g(),
                    paint_col.b(),
                    if is_hc { item.fill_alpha.max(40) } else { item.fill_alpha },
                )
            });
            for (qraw, qclip, edges) in quads_for(item.rect) {
                let vis = qraw.intersect(qclip);
                if vis.width() <= 0.0 || vis.height() <= 0.0 {
                    continue;
                }
                let qp = painter.with_clip_rect(qclip);
                if let Some(fill_col) = fill {
                    qp.rect_filled(vis, 0.0, fill_col);
                }
                let fully_inside = edges == [true, true, true, true]
                    && qraw.left() >= qclip.left()
                    && qraw.right() <= qclip.right()
                    && qraw.top() >= qclip.top()
                    && qraw.bottom() <= qclip.bottom();
                if fully_inside {
                    qp.rect_stroke(
                        qraw,
                        0.0,
                        Stroke::new(stroke_w, paint_col),
                        egui::StrokeKind::Inside,
                    );
                } else {
                    paint_chart_source_quad_outer_edges(
                        &qp, qraw, qclip, vis, edges, stroke_w, paint_col,
                    );
                }
            }
        }
    }

    // =========================================================================
    // 1. 智能新建图表向导（数据画像 + Top-N 推荐 + 22 种全图库 + 实时 GPU 预览）
    // =========================================================================
    pub(crate) fn draw_chart_create_wizard(&mut self, ctx: &egui::Context) {
        self.poll_bg_svg_export(ctx);
        let Some(mut w) = self.chart_studio.wizard.take() else {
            return;
        };
        let mut open = true;
        let mut commit = false;
        let mut cancel = false;
        let mut needs_rebuild = false;
        let mut reanalyze_range = false;
        let en = is_en();
        // Logical points. Leave room for both rows of themes and the sizing
        // presets, including the longer English checkboxes and chips.
        let wiz_w = if en { 1040.0_f32 } else { 960.0_f32 };
        let wiz_h = if en { 672.0_f32 } else { 640.0_f32 };

        ui_kit::window(ctx, pick("新建智能图表", "Smart Chart Studio"), wiz_w)
            .collapsible(false)
            .resizable(true)
            .default_size([wiz_w, wiz_h])
            .open(&mut open)
            .show(ctx, |ui| {
                let pal = crate::theme::palette();
                ui.spacing_mut().item_spacing.y = 8.0;
                // 顶部数据区域 + 智能数据画像条
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(pick("数据区域", "Data Range"))
                                    .font(ui_kit::medium_in(ui.ctx(), 12.0))
                                    .color(pal.text),
                            );
                            let resp = ui_kit::pick_input(
                                ui,
                                &mut w.source_text,
                                178.0,
                                pick("例如 A1:D12", "e.g. A1:D12"),
                                PickField::ChartWizard,
                            );
                            // Picking the original range keeps a PivotChart linked.
                            reanalyze_range = ui_kit::picked_sheet(ui.ctx(), PickField::ChartWizard).is_some()
                                && sheetcore::table::parse_a1(&w.source_text) != Some(w.source_rect);
                            if ui_kit::secondary_button(ui, pick("重新分析", "Analyze")).clicked()
                                || ui_kit::text_edit_enter_submitted(ui, &resp)
                            {
                                reanalyze_range = true;
                            }
                            ui.separator();
                            let badge = |ui: &mut egui::Ui,
                                         txt: &str,
                                         bg: Color32,
                                         border: Color32,
                                         fg: Color32| {
                                let galley = ui.painter().layout_no_wrap(
                                    txt.to_owned(),
                                    FontId::proportional(11.0),
                                    fg,
                                );
                                let size = galley.size() + Vec2::new(12.0, 4.0);
                                let (r, _) = ui.allocate_exact_size(size, Sense::hover());
                                let p = ui.painter();
                                p.rect_filled(r, 4.0, bg);
                                p.rect_stroke(
                                    r,
                                    4.0,
                                    Stroke::new(1.0_f32, border),
                                    egui::StrokeKind::Inside,
                                );
                                p.galley(r.min + Vec2::new(6.0, 2.0), galley, fg);
                            };
                            badge(
                                ui,
                                &if en {
                                    format!("{} rows × {} cols", w.profile.rows, w.profile.cols)
                                } else {
                                    format!("{} 行 × {} 列", w.profile.rows, w.profile.cols)
                                },
                                pal.info_bg,
                                pal.info_border(),
                                pal.info_fg,
                            );
                            if w.profile.cat_looks_temporal {
                                badge(
                                    ui,
                                    pick("时间序列", "Time Series"),
                                    pal.accent_tint,
                                    pal.accent_border(),
                                    pal.accent,
                                );
                            }
                            if w.profile.scale_ratio >= 5.0 {
                                badge(
                                    ui,
                                    &if en {
                                        format!("{:.0}× scale gap · Dual Axis", w.profile.scale_ratio)
                                    } else {
                                        format!("量级差 {:.0}× · 宜双轴", w.profile.scale_ratio)
                                    },
                                    pal.warn_bg,
                                    pal.warn_border(),
                                    pal.warn_fg,
                                );
                            }
                            if w.profile.has_negative {
                                badge(
                                    ui,
                                    pick("含正负变动", "Pos/Neg Variance"),
                                    pal.err_bg,
                                    pal.err_border(),
                                    pal.err_fg,
                                );
                            }
                            if w.profile.monotonic_decreasing {
                                badge(
                                    ui,
                                    pick("逐级递减 · 宜漏斗", "Decreasing · Funnel"),
                                    pal.accent_tint,
                                    pal.accent_border(),
                                    pal.brand_ink(),
                                );
                            }
                        });
                    });

                let body_h = (ui_kit::body_height_above_footer(ui) - 2.0).max(80.0);
                let min_columns_w = if en { 700.0_f32 } else { 660.0_f32 };

                ui.scope(|ui| {
                    let body_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    let _body = egui::ScrollArea::both()
                        .id_salt("chart_wiz_body")
                        .max_height(body_h)
                        .min_scrolled_height(0.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = body_widgets;
                            // Use the viewport *after* the scrollbar gutter is deducted.
                            // A genuinely narrow viewport still scrolls across both columns.
                            ui.set_width((ui.available_width() - 1.0).max(min_columns_w));
                            ui.columns(2, |cols| {
                                // 左侧：智能推荐 + 22 种分类图型库
                                cols[0].vertical(|ui| {
                                    ui_kit::dialog_section_title(
                                        ui,
                                        pick("智能推荐", "Recommended Charts"),
                                    );
                                    ui.add_space(4.0);
                                    ui.scope(|ui| {
                                        let base_widgets = ui.visuals().widgets.clone();
                                        ui_kit::style_list_scrollbar(ui);
                                        let left_scroll_h = (ui.available_height() - 2.0).max(80.0);
                                        egui::ScrollArea::vertical()
                                            .id_salt("chart_wiz_left")
                                            .max_height(left_scroll_h)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                ui.visuals_mut().widgets = base_widgets;
                                                for rec in &w.recs {
                                                    let sel = w.selected_kind == rec.kind;
                                                    let fill = if sel {
                                                        pal.accent_tint
                                                    } else {
                                                        pal.surface_subtle()
                                                    };
                                                    let stroke = if sel {
                                                        Stroke::new(1.5_f32, pal.accent)
                                                    } else {
                                                        Stroke::new(1.0_f32, pal.card_border)
                                                    };
                                                    let resp = egui::Frame::NONE
                                                        .fill(fill)
                                                        .stroke(stroke)
                                                        .corner_radius(6.0)
                                                        .inner_margin(egui::Margin::symmetric(8, 6))
                                                        .show(ui, |ui| {
                                                            ui.set_width(ui.available_width());
                                                            ui.horizontal(|ui| {
                                                                ui.label(
                                                                    egui::RichText::new(chart_kind_label(rec.kind))
                                                                        .font(ui_kit::medium_in(ui.ctx(), 12.0)),
                                                                );
                                                                egui::Frame::NONE
                                                                    .fill(pal.info_bg)
                                                                    .corner_radius(4.0)
                                                                    .inner_margin(egui::Margin::symmetric(5, 1))
                                                                    .show(ui, |ui| {
                                                                        ui.label(
                                                                            egui::RichText::new(rec_badge_label(rec.badge))
                                                                                .font(ui_kit::medium_in(ui.ctx(), 11.0))
                                                                                .color(pal.info_fg),
                                                                        );
                                                                    });
                                                            });
                                                            ui.label(
                                                                egui::RichText::new(rec_reason_text(rec, &w.profile))
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                            );
                                                        })
                                                        .response
                                                        .interact(Sense::click());
                                                    if resp.clicked() {
                                                        w.selected_kind = rec.kind;
                                                        w.gallery_cat = find_category_index(rec.kind);
                                                        needs_rebuild = true;
                                                    }
                                                    ui.add_space(4.0);
                                                }

                                                ui.add_space(6.0);
                                                ui.separator();
                                                ui.add_space(6.0);
                                                ui_kit::dialog_section_title(
                                                    ui,
                                                    pick("全部图表类型", "All Chart Types"),
                                                );
                                                ui.add_space(4.0);
                                                ui.horizontal_wrapped(|ui| {
                                                    for (ci, (cat_name, _)) in CHART_CATEGORIES.iter().enumerate() {
                                                        if ui_kit::selectable_item(ui, w.gallery_cat == ci, chart_category_label(cat_name)).clicked() {
                                                            w.gallery_cat = ci;
                                                        }
                                                    }
                                                });
                                                ui.add_space(4.0);
                                                let kinds = CHART_CATEGORIES[w.gallery_cat].1;
                                                ui.horizontal_wrapped(|ui| {
                                                    for &k in kinds {
                                                        let active = w.selected_kind == k;
                                                        if ui_kit::dialog_chip(
                                                            ui,
                                                            active,
                                                            chart_kind_label(k),
                                                            false,
                                                            26.0,
                                                            "",
                                                        )
                                                        .clicked()
                                                        {
                                                            w.selected_kind = k;
                                                            needs_rebuild = true;
                                                        }
                                                    }
                                                });
                                            });
                                    });
                                });

                                // 右侧：大尺寸实时交互预览 + 4×2 主题色板 + 标题/增强选项
                                cols[1].vertical(|ui| {
                                    let compact = ui.available_height() < 460.0;
                                    let section_gap = if compact { 0.0 } else { 4.0 };
                                    ui.spacing_mut().item_spacing.y = if compact { 3.0 } else { 6.0 };
                                    let avail_w = ui.available_width().max(180.0);
                                    // Keep axis labels legible on short screens. Prefer
                                    // tighter gaps, then scroll if the controls must wrap.
                                    let controls_h = if compact { 222.0 } else { 254.0 };
                                    let wrap_h = if en && avail_w < 480.0 { 48.0 } else { 0.0 };
                                    let preview_h = (ui.available_height() - controls_h - wrap_h).clamp(184.0, 280.0);
                                    let (prev_outer, prev_resp) = ui.allocate_exact_size(
                                        Vec2::new(avail_w, preview_h),
                                        Sense::hover(),
                                    );
                                    let prev_rect = prev_outer.shrink(4.0);
                                    let painter = ui
                                        .painter()
                                        .with_clip_rect(prev_outer.expand(8.0).intersect(ui.clip_rect()));
                                    let shapes = chart_view::build_chart_shapes_in(
                                        &painter,
                                        prev_rect,
                                        &w.preview_chart,
                                        self.wb.date_system,
                                    );
                                    painter.extend(shapes);
                                    let ptr = prev_resp.hover_pos();
                                    let prev_out = chart_view::paint_chart_interactive_overlay(
                                        &painter,
                                        prev_rect,
                                        &w.preview_chart,
                                        ptr,
                                        None,
                                        None,
                                        false,
                                        self.wb.date_system,
                                    );
                                    if prev_out.hovered {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }

                                    ui.add_space(section_gap);
                                    ui_kit::dialog_section_title(ui, pick("出版配色主题", "Chart Themes"));
                                    let swatch_gap = if compact { 4.0_f32 } else { 6.0 };
                                    let swatch_cols: usize = if avail_w >= if en { 420.0 } else { 360.0 } {
                                        4
                                    } else if avail_w >= 260.0 {
                                        3
                                    } else {
                                        2
                                    };
                                    let swatch_w = ((avail_w - (swatch_cols as f32 - 1.0) * swatch_gap)
                                        / swatch_cols as f32)
                                        .floor()
                                        .max(76.0);
                                    ui.scope(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(swatch_gap, swatch_gap);
                                        for row_themes in ChartThemeId::all().chunks(swatch_cols) {
                                            ui.horizontal(|ui| {
                                                for &tid in row_themes {
                                                    let spec = chart_view::effective_chart_theme_for_id(tid, false);
                                                    let sel = w.theme == tid;
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        Vec2::new(swatch_w, 24.0),
                                                        Sense::click(),
                                                    );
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
                                                    for k in 0..3 {
                                                        p.circle_filled(
                                                            Pos2::new(r.min.x + 7.5 + k as f32 * 7.0, r.center().y),
                                                            2.8,
                                                            rgb(spec.palette[k]),
                                                        );
                                                    }
                                                    let txt_x = r.min.x + 28.0;
                                                    let txt_clip = Rect::from_min_max(
                                                        Pos2::new(txt_x - 1.0, r.min.y),
                                                        Pos2::new((r.max.x - 4.0).max(txt_x), r.max.y),
                                                    )
                                                    .intersect(p.clip_rect());
                                                    p.with_clip_rect(txt_clip).text(
                                                        Pos2::new(txt_x, r.center().y),
                                                        egui::Align2::LEFT_CENTER,
                                                        chart_theme_label(tid),
                                                        if sel {
                                                            ui_kit::medium_in(ui.ctx(), 11.0)
                                                        } else {
                                                            FontId::proportional(11.0)
                                                        },
                                                        rgb(spec.title_fg),
                                                    );
                                                    if resp.clicked() {
                                                        w.theme = tid;
                                                        needs_rebuild = true;
                                                    }
                                                }
                                            });
                                        }
                                    });

                                    ui.add_space(section_gap);
                                    ui_kit::dialog_card_frame(pal)
                                        .inner_margin(egui::Margin::symmetric(10, if compact { 4 } else { 7 }))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            let input_w = (ui.available_width()
                                                - if en { 88.0 } else { 72.0 })
                                            .clamp(120.0, 320.0);
                                            egui::Grid::new("chart_wiz_opts")
                                                .num_columns(2)
                                                .spacing([8.0, 5.0])
                                                .show(ui, |ui| {
                                                    ui.label(pick("图表标题", "Chart Title"));
                                                    if ui_kit::singleline_edit(ui, &mut w.title, |te| {
                                                        te.desired_width(input_w)
                                                    })
                                                    .changed()
                                                    {
                                                        needs_rebuild = true;
                                                    }
                                                    ui.end_row();
                                                    ui.label(pick("副标题", "Subtitle"));
                                                    if ui_kit::singleline_input(
                                                        ui,
                                                        &mut w.subtitle,
                                                        input_w,
                                                        pick(
                                                            "可选：单位、时间口径或结论摘要",
                                                            "Optional: units, time period, or key takeaway",
                                                        ),
                                                    )
                                                    .changed()
                                                    {
                                                        needs_rebuild = true;
                                                    }
                                                    ui.end_row();
                                                });
                                            ui.add_space(section_gap);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(10.0, 5.0);
                                                if ui_kit::checkbox(
                                                    ui,
                                                    &mut w.switch_row_col,
                                                    pick("行列互换", "Switch Row/Col"),
                                                )
                                                .changed()
                                                {
                                                    needs_rebuild = true;
                                                }
                                                if chart_control_capabilities(w.selected_kind).extrema && ui_kit::checkbox(
                                                    ui,
                                                    &mut w.highlight_extrema,
                                                    pick("高亮极值", "Highlight Extrema"),
                                                )
                                                .changed()
                                                {
                                                    needs_rebuild = true;
                                                }
                                                if ui_kit::checkbox(
                                                    ui,
                                                    &mut w.show_growth_badge,
                                                    pick("增幅徽章", "Growth Badge"),
                                                )
                                                .changed()
                                                {
                                                    needs_rebuild = true;
                                                }
                                                if ui_kit::checkbox(
                                                    ui,
                                                    &mut w.show_summary_bar,
                                                    pick("底部统计条", "Summary Bar"),
                                                )
                                                .changed()
                                                {
                                                    needs_rebuild = true;
                                                }
                                            });
                                            ui.add_space(section_gap);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    egui::RichText::new(pick("尺寸模式：", "Sizing:"))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                                let presets = [
                                                    (0u8, pick("自由 16:9", "Free 16:9")),
                                                    (1u8, pick("自由 4:3", "Free 4:3")),
                                                    (2u8, pick("自由 1:1", "Free 1:1")),
                                                    (3u8, pick("贴合单元格", "Fit to Cells")),
                                                ];
                                                for (pid, plabel) in presets {
                                                    let active = w.placement_preset == pid;
                                                    if ui_kit::dialog_chip(
                                                        ui,
                                                        active,
                                                        plabel,
                                                        false,
                                                        22.0,
                                                        "",
                                                    )
                                                    .clicked()
                                                        && !active
                                                    {
                                                        w.placement_preset = pid;
                                                        needs_rebuild = true;
                                                    }
                                                }
                                            });
                                        });
                                });
                            });
                            ui_kit::scroll_to_focused_control(ui);
                        });
                    #[cfg(test)]
                    ctx.data_mut(|d| d.insert_temp(
                        egui::Id::new("chart_wizard_extents"),
                        (_body.content_size, _body.inner_rect.size()),
                    ));
                });

                let summary_text = if en {
                    format!(
                        "Preview: {} · {} series (fine-tune anytime in Chart Studio)",
                        chart_kind_label(w.preview_chart.kind),
                        w.preview_chart.series.len()
                    )
                } else {
                    format!(
                        "当前预览：{} · {} 个系列（插入后可在右侧「图表设计」实时精调）",
                        w.preview_chart.kind.label(),
                        w.preview_chart.series.len()
                    )
                };
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked() {
                        cancel = true;
                    }
                    if ui_kit::primary_button(ui, pick("插入图表", "Insert Chart")).clicked() {
                        commit = true;
                    }
                    let rem_w = ui.available_size_before_wrap().x;
                    if rem_w > 48.0 {
                        ui.allocate_ui_with_layout(
                            Vec2::new(rem_w, 32.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_max_width(rem_w);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(summary_text)
                                            .size(11.0)
                                            .color(pal.text_weak),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                    }
                });
            });

        // 未按回车也必须按输入框中的区域插入。原区域未变时保留透视图绑定。
        if reanalyze_range || (commit && w.source_text != sheetcore::table::a1(w.source_rect)) {
            if let Some(rect) = sheetcore::table::parse_a1(&w.source_text) {
                w.source_rect = rect;
                w.pivot_id = None;
                w.pivot_source.clear();
                if let Some(sh) = self.wb.sheets.get(w.source_sheet_idx) {
                    let (prof, recs) =
                        analyze_selection(sh, rect, Some(&self.wb.styles), self.wb.date_system);
                    w.profile = prof;
                    w.recs = recs;
                }
                needs_rebuild = true;
            } else {
                commit = false;
                self.status = pick(
                    "数据区域格式无效（示例：A1:D12）",
                    "Invalid range format. Enter a range such as A1:D12.",
                )
                .into();
            }
        }
        if (commit || needs_rebuild) && let Some(pid) = w.pivot_id {
            let Some(p) = self.wb.pivots.iter().find(|p| p.id == pid) else {
                self.set_status_warn(pick(
                    "源透视表已变更，请重新打开图表向导",
                    "Source PivotTable changed. Reopen the chart wizard.",
                ));
                return;
            };
            if let Err(reason) = crate::pivot_ui::pivot_chart_capacity(p) {
                self.set_status_warn(reason);
                return;
            }
        }
        if needs_rebuild {
            self.rebuild_wizard_preview(&mut w);
        }
        if commit && w.pivot_id.is_none()
            && !sheetcore::chart_engine::chart_selection_supported(w.source_rect, w.switch_row_col)
        {
            self.set_status_warn(pick(
                "图表源区域过大，请选择不超过 2,097,152 个单元格且不超过 4,096 个系列的区域",
                "Chart range too large. Select up to 2,097,152 cells and 4,096 series.",
            ));
            commit = false;
        }
        if commit {
            if w.source_sheet_idx == self.sheet_idx
                && self.wb.sheets.get(self.sheet_idx).is_some_and(|sh| {
                    sh.identity == w.source_sheet_id && sh.name == w.source_sheet_name
                })
            {
                self.insert_chart_in_memory(w.preview_chart);
            } else {
                self.set_status_warn(pick(
                    "源工作表已变更，请重新打开图表向导",
                    "Source sheet changed; please reopen the chart wizard.",
                ));
            }
        } else if !cancel && open {
            self.chart_studio.wizard = Some(w);
        }
    }

    // =========================================================================
    // 2. 右侧可停靠「Chart Studio 设计器」—— 实时所见即所得，全操作可撤销
    // =========================================================================
    pub(crate) fn draw_chart_studio_sidebar(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::ChartStudio) {
            self.flush_chart_pending_undo();
            return;
        }
        let Some(ci) = self.interaction.selected_chart() else {
            self.close_non_ai_sidebar(RightSidebarSlot::ChartStudio, CloseReason::Preempted);
            return;
        };
        if ci >= self.wb.sheet(self.sheet_idx).charts.len() {
            self.clear_canvas_focus();
            self.close_non_ai_sidebar(RightSidebarSlot::ChartStudio, CloseReason::Preempted);
            return;
        }
        // 当鼠标松开且没有输入焦点时，收口连续控件的待提交撤销快照
        let any_kb_focus = ctx.memory(|m| m.focused().is_some());
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        if !any_kb_focus && !pointer_down {
            self.flush_chart_pending_undo();
        }

        let mut close_panel = false;
        let mut trigger_switch_rc = false;
        let mut trigger_export_svg = false;
        let mut trigger_duplicate = false;
        let mut trigger_delete = false;
        let mut trigger_apply_source = false;
        let mut trigger_refresh_refs = false;

        let chart_snapshot = self.wb.sheet(self.sheet_idx).charts[ci].clone_without_series_data();
        if self.chart_studio.selected_series >= chart_snapshot.series.len() {
            self.chart_studio.selected_series = chart_snapshot.series.len().saturating_sub(1);
        }
        let sheet_id = self.wb.sheet(self.sheet_idx).identity;
        let chart_uid = chart_snapshot.uid.raw();
        let binding = self.chart_studio.source_edit_key.as_ref();
        let changed = binding.is_none_or(|key| {
            key.doc_uid != self.doc_uid || key.sheet_id != sheet_id || key.chart_uid != chart_uid
        });
        // 没有显式范围时只在对象或文档版本变化时解析系列引用，不在每帧扫描所有系列。
        let refresh = if chart_snapshot.source_range.is_empty() {
            self.chart_studio.source_edit_revision != self.doc_gen
        } else {
            binding.is_some_and(|key| key.range != chart_snapshot.source_range)
        };
        if changed || refresh {
            let range = if chart_snapshot.source_range.is_empty() {
                inferred_editor_range(&chart_snapshot, &self.wb.sheets, self.sheet_idx).unwrap_or_default()
            } else {
                chart_snapshot.source_range.clone()
            };
            self.chart_studio.source_edit_revision = self.doc_gen;
            if changed || self.chart_studio.source_edit_key.as_ref().is_none_or(|key| key.range != range) {
                self.chart_studio.source_edit_buf.clone_from(&range);
                self.chart_studio.picked_source = None;
                self.chart_studio.source_edit_key = Some(ChartSourceKey {
                    doc_uid: self.doc_uid,
                    sheet_id,
                    chart_uid,
                    range,
                });
                self.chart_studio.source_edit_dirty = false;
                self.chart_studio.axis_bounds_warn = false;
            }
        }

        let pal = crate::theme::palette();
        let en = is_en();
        let series_pill = if en {
            format!("{} · {} series", chart_kind_label(chart_snapshot.kind), chart_snapshot.series.len())
        } else {
            format!("{} · {} 系列", chart_snapshot.kind.label(), chart_snapshot.series.len())
        };
        let panel_w = if en { 356.0_f32 } else { 332.0_f32 };
        ui_kit::side_panel_card("chart_studio_panel", panel_w, 286.0..=440.0)
            .with_header()
            .show(ctx, |ui, _inner_w| {
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                let hdr_rect = ui_kit::side_panel_header(
                    ui,
                    crate::ui_icons::Icon::Chart,
                    pal.info_bg,
                    pal.info_border(),
                    pal.brand_ink(),
                    pick("图表设计", "Chart Studio"),
                    Some((&series_pill, pal.surface_subtle(), pal.chrome_separator(), pal.text_weak)),
                    |ui| {
                        if ui_kit::close_icon_button(ui, pick("关闭设计器", "Close Chart Studio")).clicked() {
                            close_panel = true;
                        }
                    },
                );

                let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
                    return;
                };

                if matches!(chart_snapshot.kind, ChartKind::Unknown) || chart_snapshot.is_chartex {
                    let ro_avail = body_ui.available_rect_before_wrap();
                    body_ui.scope(|ui| {
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("chart_studio_readonly_scroll")
                            .max_height(ro_avail.height().max(40.0))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = base_widgets;
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.set_width((ui.available_width() - 2.0).max(80.0));
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                                        studio_section_card(ui, |ui| {
                                            let msg = if chart_snapshot.is_chartex {
                                                pick(
                                                    "该图表为 Excel 2016 扩展图表（瀑布/漏斗/树状/箱线/直方图等），当前以只读方式保留原始图表数据，避免保存时丢失。如需编辑，请先复制为可编辑副本。",
                                                    "This is an Excel 2016 extended chart (Waterfall, Funnel, Treemap, Box & Whisker, Histogram, etc.), preserved read-only to prevent data loss. Duplicate it to create an editable copy.",
                                                )
                                            } else {
                                                pick(
                                                    "该图表为外部高级/3D 部件，已按只读方式保留原图表样式，不可在此覆盖结构。",
                                                    "This is an external advanced/3D chart part, preserved read-only.",
                                                )
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(msg)
                                                        .size(12.0)
                                                        .color(pal.text_weak),
                                                )
                                                .wrap(),
                                            );
                                        });
                                        studio_section_card(ui, |ui| {
                                            self.draw_chart_size_position_section(ui, ci, &chart_snapshot);
                                        });
                                        studio_section_card(ui, |ui| {
                                            let avail = ui.available_width();
                                            if chart_snapshot.is_chartex
                                                && ui_kit::primary_action_sized(
                                                    ui,
                                                    pick("复制为可编辑图表", "Duplicate as Editable Chart"),
                                                    Vec2::new(avail, 30.0),
                                                )
                                                .clicked()
                                            {
                                                trigger_duplicate = true;
                                            }
                                            if ui_kit::danger_button_sized(
                                                ui,
                                                pick("删除图表", "Delete Chart"),
                                                false,
                                                Vec2::new(avail, 28.0),
                                            )
                                            .clicked()
                                            {
                                                trigger_delete = true;
                                            }
                                        });
                                    });
                            });
                    });
                    return;
                }

                // 五大功能页签（分段胶囊卡片条）
                egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 8,
                        bottom: 4,
                    })
                    .show(&mut body_ui, |ui| {
                        let tab_w = ui.available_width().max(120.0);
                        let (bar_r, _) =
                            ui.allocate_exact_size(Vec2::new(tab_w, 28.0), Sense::hover());
                        ui.painter().rect(
                            bar_r,
                            8.0,
                            pal.card_bg,
                            Stroke::new(1.0_f32, pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        let tabs = [
                            (ChartStudioTab::Style, pick("外观", "Style")),
                            (ChartStudioTab::Data, pick("数据", "Data")),
                            (ChartStudioTab::Axes, pick("坐标轴", "Axes")),
                            (ChartStudioTab::Labels, pick("标签", "Labels")),
                            (ChartStudioTab::Analytics, pick("分析", "Analytics")),
                        ];
                        let pad = 3.0_f32;
                        let seg_w = ((bar_r.width() - pad * 2.0) / tabs.len() as f32).max(24.0);
                        for (ti, (tab, name)) in tabs.into_iter().enumerate() {
                            let seg_r = Rect::from_min_max(
                                egui::pos2(bar_r.left() + pad + ti as f32 * seg_w, bar_r.top() + pad),
                                egui::pos2(
                                    if ti == 4 {
                                        bar_r.right() - pad
                                    } else {
                                        bar_r.left() + pad + (ti + 1) as f32 * seg_w
                                    },
                                    bar_r.bottom() - pad,
                                ),
                            );
                            let resp = ui.interact(
                                seg_r,
                                egui::Id::new(("chart_studio_tab_seg", ti)),
                                Sense::click(),
                            );
                            let sel = self.chart_studio.active_tab == tab;
                            let (bg, border, fg) = if sel {
                                (pal.accent_tint, Some(pal.accent_border()), pal.accent)
                            } else if resp.hovered() {
                                (pal.hover, None, pal.text)
                            } else {
                                (Color32::TRANSPARENT, None, pal.text_weak)
                            };
                            if bg != Color32::TRANSPARENT || border.is_some() {
                                ui.painter().rect(
                                    seg_r,
                                    4.0,
                                    bg,
                                    border.map_or(Stroke::NONE, |c| Stroke::new(1.0_f32, c)),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let mut tab_job = egui::text::LayoutJob::simple_singleline(
                                name.to_owned(),
                                if sel {
                                    ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL)
                                } else {
                                    FontId::proportional(ui_kit::T_SMALL)
                                },
                                fg,
                            );
                            tab_job.wrap = egui::text::TextWrapping::truncate_at_width(
                                (seg_r.width() - 6.0).max(16.0),
                            );
                            let tab_g = ui.painter().layout_job(tab_job);
                            let elided = tab_g.elided;
                            let tpos = egui::Align2::CENTER_CENTER
                                .anchor_size(seg_r.center(), tab_g.size())
                                .min;
                            ui.painter().galley(tpos, tab_g, fg);
                            ui_kit::focus_ring(ui, &resp, seg_r, 4.0);
                            ui_kit::a11y_name(&resp, name, true, Some(sel));
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let resp = if elided { resp.on_hover_text(name) } else { resp };
                            if resp.clicked() {
                                self.chart_studio.active_tab = tab;
                            }
                        }
                    });

                let scroll_avail = body_ui.available_rect_before_wrap();
                body_ui.scope(|ui| {
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("chart_studio_scroll")
                        .max_height(scroll_avail.height().max(40.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 10,
                                    right: 10,
                                    top: 4,
                                    bottom: 10,
                                })
                                .show(ui, |ui| {
                                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 8.0);
                                    match self.chart_studio.active_tab {
                                        ChartStudioTab::Style => {
                                            self.draw_studio_tab_style(
                                                ui,
                                                ci,
                                                &chart_snapshot,
                                                &mut trigger_switch_rc,
                                            );
                                        }
                                        ChartStudioTab::Data => {
                                            self.draw_studio_tab_data(
                                                ui,
                                                ci,
                                                &chart_snapshot,
                                                &mut trigger_switch_rc,
                                                &mut trigger_apply_source,
                                                &mut trigger_refresh_refs,
                                            );
                                        }
                                        ChartStudioTab::Axes => {
                                            self.draw_studio_tab_axes(ui, ci, &chart_snapshot);
                                        }
                                        ChartStudioTab::Labels => {
                                            self.draw_studio_tab_labels(ui, ci, &chart_snapshot);
                                        }
                                        ChartStudioTab::Analytics => {
                                            self.draw_studio_tab_analytics(
                                                ui,
                                                ci,
                                                &chart_snapshot,
                                                &mut trigger_export_svg,
                                                &mut trigger_duplicate,
                                                &mut trigger_delete,
                                            );
                                        }
                                    }
                                });
                        });
                });
            });

        if trigger_switch_rc {
            self.switch_selected_chart_row_col();
        }
        if trigger_apply_source && self.chart_studio.picked_source.as_ref().is_some_and(|source| {
            !self.picked_range_valid(source, &self.chart_studio.source_edit_buf)
        }) {
            self.set_status_warn(pick(
                "所选图表数据区域已失效，请重新拾取",
                "The selected chart source changed. Pick the range again.",
            ));
            return;
        }
        // Imported charts often have only per-series references. Their inferred
        // bounding box cannot reconstruct a custom series order or omitted ranges.
        if trigger_apply_source && self.chart_studio.source_edit_key.as_ref().is_some_and(|key| {
            same_chart_source(
                &key.range, self.chart_studio.source_edit_buf.trim(), &self.wb.sheets, self.sheet_idx,
            )
        }) {
            trigger_apply_source = false;
            trigger_refresh_refs = true;
        }
        if trigger_apply_source {
            let txt = self.chart_studio.source_edit_buf.trim().to_string();
            let parsed = sheetcore::charts::parse_ref_rect(&txt)
                .or_else(|| sheetcore::table::parse_a1(&txt).map(|r| (None, r)));
            if let Some((sh_opt, rect)) = parsed {
                let target_idx = match sh_opt {
                    None => self.sheet_idx,
                    Some(name) => {
                        let Some(idx) = self.wb.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(&name)) else {
                            self.set_status_warn(pick("找不到图表数据源工作表", "Chart source sheet not found"));
                            return;
                        };
                        idx
                    }
                };
                let sh_name = self.wb.sheets[target_idx].name.clone();
                let rebuilt = build_smart_chart(
                    &self.wb.sheets[target_idx],
                    &sh_name,
                    rect,
                    &chart_snapshot.title,
                    chart_snapshot.kind,
                    chart_snapshot.style.switch_row_col,
                    Some(&self.wb.styles),
                    self.wb.date_system,
                );
                if chart_snapshot.source_range == rebuilt.source_range {
                    trigger_refresh_refs = true;
                } else if !rebuilt.series.is_empty() {
                    if self.mutate_chart_at(ci, "更改图表数据区域", |ch| rebind_chart_data(ch, rebuilt)) {
                        self.status = if en {
                            format!("Rebound data range to {txt}")
                        } else {
                            format!("已重新绑定数据区域 {txt}")
                        };
                    }
                } else {
                    self.status = pick(
                        "该区域未解析出有效数值系列",
                        "No valid numeric series found in this range",
                    )
                    .into();
                }
            } else {
                self.status = pick(
                    "区域格式无效，请输入如 A1:D10 或 Sheet1!A1:D10",
                    "Invalid range format. Enter e.g. A1:D10 or Sheet1!A1:D10.",
                )
                .into();
            }
        }
        if trigger_refresh_refs {
            let sys = self.wb.date_system;
            let styles = self.wb.styles.clone();
            let mut ch_copy = self.wb.sheets[self.sheet_idx].charts[ci].clone();
            sheetcore::charts::refresh_chart_from_sheets(
                &mut ch_copy,
                &self.wb.sheets,
                self.sheet_idx,
                Some(&styles),
                sys,
            );
            if ch_copy != self.wb.sheets[self.sheet_idx].charts[ci] {
                if self.mutate_chart_at(ci, "刷新图表系列引用", |ch| {
                    *ch = ch_copy;
                    true
                }) {
                    self.status = pick(
                        "已按引用刷新所有系列数据",
                        "Refreshed all series from cell references",
                    )
                    .into();
                }
            } else {
                self.status = pick("系列数据已是最新", "Series data is already up to date").into();
            }
        }
        if trigger_export_svg {
            self.export_chart_svg_dialog(ci);
        }
        if trigger_duplicate {
            self.duplicate_chart_at(ci);
        }
        if trigger_delete {
            self.delete_chart_at(ci);
        }
        if close_panel {
            self.close_non_ai_sidebar(RightSidebarSlot::ChartStudio, CloseReason::UserDismiss);
        }
    }

    fn live_edit_chart(&mut self, ci: usize, label: &str, f: impl FnOnce(&mut Chart)) {
        if !self.chart_edit_allowed(ci, label) { return; }
        if let Some(reason) = self.chart_content_readonly_reason(ci) {
            self.set_status_warn(reason);
            return;
        }
        self.capture_chart_pending_undo(label);
        if self.net.is_some() && !self.doc.collab.room_lost {
            let mut next = self.wb.sheets[self.sheet_idx].charts.to_vec();
            if let Some(ch) = next.get_mut(ci) {
                let titles = ch.titles();
                f(ch);
                ch.unlink_edited_titles(&titles);
                ch.content_dirty = true;
                ch.sync_axis_compat();
                crate::chart_view::invalidate_overlay_content_hash(ch.uid.raw());
                self.wb
                    .preview_sheet_charts(self.sheet_idx, SharedList::from(next));
            }
            return;
        }
        let sh = self.wb.sheet_mut(self.sheet_idx);
        if let Some(ch) = sh.charts.get_mut(ci) {
            let titles = ch.titles();
            f(ch);
            ch.unlink_edited_titles(&titles);
            ch.content_dirty = true;
            ch.sync_axis_compat();
            crate::chart_view::invalidate_overlay_content_hash(ch.uid.raw());
            sh.charts_dirty = true;
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
        }
    }

    fn draw_chart_size_position_section(&mut self, ui: &mut egui::Ui, ci: usize, snap: &Chart) {
        let pal = crate::theme::palette();
        let en = is_en();
        let unit = self.chart_studio.size_unit;
        let is_free = snap.placement.is_free();
        let (w_emu, h_emu) = snap.size_emu_on_sheet(self.wb.sheet(self.sheet_idx));

        // 标题行 + 右侧 cm / px 单位切换
        ui.horizontal(|ui| {
            ui_kit::dialog_section_title(ui, pick("尺寸与位置", "Size & Position"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui_kit::dialog_chip(ui, unit == ChartSizeUnit::Px, "px", false, 20.0, "")
                    .on_hover_text(pick("以逻辑像素（96 DPI）显示与输入尺寸", "Display and edit size in logical pixels (96 DPI)"))
                    .clicked()
                {
                    self.chart_studio.size_unit = ChartSizeUnit::Px;
                }
                if ui_kit::dialog_chip(ui, unit == ChartSizeUnit::Cm, "cm", false, 20.0, "")
                    .on_hover_text(pick("以厘米（cm）显示与输入尺寸", "Display and edit size in centimeters (cm)"))
                    .clicked()
                {
                    self.chart_studio.size_unit = ChartSizeUnit::Cm;
                }
            });
        });
        ui.add_space(4.0);

        // 定位模式切换：自由尺寸 / 贴合单元格（自由模式下提供一键对齐网格）
        ui.horizontal_wrapped(|ui| {
            if ui_kit::dialog_chip(
                ui,
                is_free,
                pick("自由尺寸", "Free Size"),
                false,
                22.0,
                "",
            )
            .on_hover_text(pick(
                "固定宽高与纵横比，拖动自由定位，调列宽/行高不变形（按 Alt 拖动可吸附网格）",
                "Fixed dimensions and aspect ratio; does not stretch when resizing columns/rows (hold Alt while dragging to snap)",
            ))
            .clicked()
                && !is_free
            {
                self.set_chart_placement_mode(ci, true);
            }
            if ui_kit::dialog_chip(
                ui,
                !is_free,
                pick("贴合单元格", "Fit to Cells"),
                false,
                22.0,
                "",
            )
            .on_hover_text(pick(
                "四边严格贴合单元格网格线，随列宽/行高变化同步拉伸",
                "Snap all four edges strictly to cell gridlines and resize with cells",
            ))
            .clicked()
                && is_free
            {
                self.set_chart_placement_mode(ci, false);
            }
            if is_free
                && ui_kit::small_action(ui, pick("对齐网格", "Snap Grid"))
                    .on_hover_text(pick(
                        "将当前四边一次性对齐到最近单元格网格线，同时保持自由尺寸不变形",
                        "Snap edges to nearest cell gridlines once while staying in Free Size mode",
                    ))
                    .clicked()
            {
                self.snap_chart_to_grid(ci);
            }
        });
        ui.add_space(6.0);

        // 精确宽 / 高数值输入（cm 或 px；若当前为贴合单元格，改数值会自动切换为自由尺寸）
        let (mut w_val, mut h_val, min_w, max_w, min_h, max_h, step, unit_lbl) = match unit {
            ChartSizeUnit::Cm => (
                ((w_emu as f64 / EMU_PER_CM as f64) * 100.0).round() / 100.0,
                ((h_emu as f64 / EMU_PER_CM as f64) * 100.0).round() / 100.0,
                1.27_f64,
                105.83_f64,
                0.95_f64,
                105.83_f64,
                0.5_f64,
                "cm",
            ),
            ChartSizeUnit::Px => (
                (w_emu as f64 / EMU_PER_PX as f64).round(),
                (h_emu as f64 / EMU_PER_PX as f64).round(),
                48.0_f64,
                4000.0_f64,
                36.0_f64,
                3000.0_f64,
                10.0_f64,
                "px",
            ),
        };
        let mut pending_size: Option<(i64, i64)> = None;
        let spin_w = ((ui.available_width() - 90.0) * 0.5).clamp(56.0, 96.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                egui::RichText::new(pick("宽", "W"))
                    .size(12.0)
                    .color(pal.text_weak),
            );
            let w_changed = ui_kit::spin(ui, &mut w_val, min_w, max_w, step, spin_w);
            ui.label(
                egui::RichText::new(unit_lbl)
                    .size(11.0)
                    .color(pal.text_weak),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(pick("高", "H"))
                    .size(12.0)
                    .color(pal.text_weak),
            );
            let h_changed = ui_kit::spin(ui, &mut h_val, min_h, max_h, step, spin_w);
            ui.label(
                egui::RichText::new(unit_lbl)
                    .size(11.0)
                    .color(pal.text_weak),
            );
            if w_changed {
                let nw = match unit {
                    ChartSizeUnit::Cm => ChartPlacement::cm_to_emu(w_val),
                    ChartSizeUnit::Px => ChartPlacement::px_to_emu(w_val),
                }
                .clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU);
                let nh = if snap.lock_aspect && w_emu > 0 {
                    (nw as f64 * h_emu as f64 / w_emu as f64).round() as i64
                } else {
                    h_emu
                }
                .clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU);
                pending_size = Some((nw, nh));
            } else if h_changed {
                let nh = match unit {
                    ChartSizeUnit::Cm => ChartPlacement::cm_to_emu(h_val),
                    ChartSizeUnit::Px => ChartPlacement::px_to_emu(h_val),
                }
                .clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU);
                let nw = if snap.lock_aspect && h_emu > 0 {
                    (nh as f64 * w_emu as f64 / h_emu as f64).round() as i64
                } else {
                    w_emu
                }
                .clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU);
                pending_size = Some((nw, nh));
            }
        });
        if let Some((nw, nh)) = pending_size {
            self.set_chart_size_emu(ci, nw, nh);
        }

        // 锁定纵横比
        let mut lock_aspect = snap.lock_aspect;
        if ui_kit::checkbox(
            ui,
            &mut lock_aspect,
            pick("锁定纵横比", "Lock aspect ratio"),
        )
        .on_hover_text(pick(
            "修改宽/高或拖拽画布缩放手柄时保持当前宽高比（自由拖动四角时按住 Shift 也可临时等比）",
            "Keep width/height ratio when editing dimensions or dragging resize handles (hold Shift on corners to preserve ratio temporarily)",
        ))
        .changed()
        {
            self.set_chart_lock_aspect(ci, lock_aspect);
        }

        // 常用比例快捷预设（16:9 / 4:3 / 3:2 / 1:1 / 2:1）
        let cur_ratio = (w_emu.max(1) as f64) / (h_emu.max(1) as f64);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(pick("比例", "Ratio"))
                    .size(11.0)
                    .color(pal.text_weak),
            );
            for &(num, den, label) in CHART_ASPECT_PRESETS {
                let target = num as f64 / den as f64;
                let active = is_free && ((cur_ratio - target) / target).abs() <= 0.015;
                if ui_kit::dialog_chip(ui, active, label, false, 20.0, "").clicked() {
                    self.apply_chart_aspect_ratio(ci, num, den);
                }
            }
        });
        ui.add_space(4.0);

        // 双单位实时换算摘要
        let ratio_str = format_chart_ratio_label(w_emu, h_emu);
        let summary = if is_free {
            format!(
                "{:.2} × {:.2} cm · {:.0} × {:.0} px · {ratio_str}",
                ChartPlacement::emu_to_cm(w_emu),
                ChartPlacement::emu_to_cm(h_emu),
                ChartPlacement::emu_to_px(w_emu),
                ChartPlacement::emu_to_px(h_emu),
            )
        } else if en {
            format!(
                "Fit {}:{} · {:.2} × {:.2} cm ({:.0} × {:.0} px)",
                cell_name(snap.anchor.0, snap.anchor.1),
                cell_name(snap.anchor.2, snap.anchor.3),
                ChartPlacement::emu_to_cm(w_emu),
                ChartPlacement::emu_to_cm(h_emu),
                ChartPlacement::emu_to_px(w_emu),
                ChartPlacement::emu_to_px(h_emu),
            )
        } else {
            format!(
                "贴合 {}:{} · {:.2} × {:.2} cm ({:.0} × {:.0} px)",
                cell_name(snap.anchor.0, snap.anchor.1),
                cell_name(snap.anchor.2, snap.anchor.3),
                ChartPlacement::emu_to_cm(w_emu),
                ChartPlacement::emu_to_cm(h_emu),
                ChartPlacement::emu_to_px(w_emu),
                ChartPlacement::emu_to_px(h_emu),
            )
        };
        ui.label(
            egui::RichText::new(summary)
                .size(11.0)
                .color(pal.text_weak),
        );
    }

    fn draw_studio_tab_style(
        &mut self,
        ui: &mut egui::Ui,
        ci: usize,
        snap: &Chart,
        trigger_switch_rc: &mut bool,
    ) {
        let en = is_en();
        let pal = crate::theme::palette();

        // 1. 标题与副标题
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("标题与副标题", "Title & Subtitle"));
            let mut title = snap.title.clone();
            let r_title = ui_kit::singleline_input(
                ui,
                &mut title,
                ui.available_width(),
                pick("主标题", "Chart Title"),
            );
            if r_title.changed() {
                self.live_edit_chart(ci, "修改图表标题", |ch| ch.title = title);
            }
            if r_title.lost_focus() {
                self.flush_chart_pending_undo();
            }
            let mut subtitle = snap.subtitle.clone();
            let r_sub = ui_kit::singleline_input(
                ui,
                &mut subtitle,
                ui.available_width(),
                pick(
                    "副标题（单位 / 口径 / 结论摘要）",
                    "Subtitle (units, scope, or takeaway)",
                ),
            );
            if r_sub.changed() {
                self.live_edit_chart(ci, "修改图表副标题", |ch| ch.subtitle = subtitle);
            }
            if r_sub.lost_focus() {
                self.flush_chart_pending_undo();
            }
        });

        // 2. 尺寸与位置（置顶便于首屏直接切换「自由尺寸 / 贴合单元格」与精确宽高）
        studio_section_card(ui, |ui| {
            self.draw_chart_size_position_section(ui, ci, snap);
        });

        // 3. 图表类型
        studio_section_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui_kit::dialog_section_title(ui, pick("图表类型", "Chart Type"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if swap_row_col_button(ui, true).clicked() {
                        *trigger_switch_rc = true;
                    }
                });
            });
            for (cat_name, kinds) in CHART_CATEGORIES {
                ui.label(
                    egui::RichText::new(chart_category_label(cat_name))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                    for &k in *kinds {
                        let active = snap.kind == k;
                        if ui_kit::dialog_chip(ui, active, chart_kind_label(k), false, 22.0, "")
                            .clicked()
                            && !active
                        {
                            self.mutate_chart_at(ci, "切换图表类型", |ch| {
                                set_chart_kind(ch, k);
                                if k == ChartKind::Doughnut {
                                    ch.analytics.show_center_kpi = true;
                                }
                                if matches!(
                                    k,
                                    ChartKind::Waterfall
                                        | ChartKind::Funnel
                                        | ChartKind::Treemap
                                        | ChartKind::Pie
                                        | ChartKind::Doughnut
                                ) && !chart_has_visible_data_labels(ch)
                                {
                                    enable_default_data_labels(ch);
                                }
                                true
                            });
                        }
                    }
                });
            }
        });

        // 4. 出版配色主题
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("出版配色主题", "Chart Themes"));
            let swatch_w = ((ui.available_width() - 6.0) * 0.5).clamp(96.0, 160.0);
            ui.horizontal_wrapped(|ui| {
                for &tid in ChartThemeId::all() {
                    let spec = chart_view::effective_chart_theme_for_id(tid, false);
                    let sel = snap.style.theme == tid;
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
                            Pos2::new(r.min.x + 10.0 + k as f32 * 9.0, r.center().y),
                            3.5,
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
                    tjob.wrap = egui::text::TextWrapping::truncate_at_width((r.width() - 52.0).max(20.0));
                    let tg = p.layout_job(tjob);
                    let elided = tg.elided;
                    p.galley(
                        Pos2::new(r.min.x + 48.0, r.center().y - tg.size().y * 0.5),
                        tg,
                        rgb(spec.title_fg),
                    );
                    ui_kit::focus_ring(ui, &resp, r, 4.0);
                    ui_kit::a11y_name(&resp, lbl, true, Some(sel));
                    let resp = if elided { resp.on_hover_text(lbl) } else { resp };
                    if resp.clicked() && !sel {
                        self.mutate_chart_at(ci, "切换图表主题", |ch| {
                            ch.style.theme = tid;
                            true
                        });
                    }
                }
            });
        });

        // 5. 卡片填充与外框轮廓
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("卡片填充与外框轮廓", "Card Fill & Outline"));
            let fill_is_auto = !snap.style.transparent_bg && snap.style.bg_color.is_none();
            ui.horizontal_wrapped(|ui| {
                if ui_kit::dialog_chip(ui, fill_is_auto, pick("填充跟随主题", "Auto Fill"), false, 21.0, "")
                    .clicked()
                    && !fill_is_auto
                {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBgThemeDefault);
                }
                if ui_kit::dialog_chip(
                    ui,
                    snap.style.transparent_bg,
                    pick("无填充（透明）", "No Fill"),
                    false,
                    21.0,
                    "",
                )
                .clicked()
                    && !snap.style.transparent_bg
                {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBgTransparent);
                }
            });
            crate::chart_ctx_menu::draw_color_swatch_grid(
                ui,
                pal,
                crate::chart_ctx_menu::CHART_FILL_SWATCHES,
                if snap.style.transparent_bg { None } else { snap.style.bg_color },
                |c| {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBgColor(c));
                },
            );
            let border_is_auto =
                !snap.style.no_border && snap.style.border_color.is_none() && snap.style.border_width_pt <= 0.0;
            ui.horizontal_wrapped(|ui| {
                if ui_kit::dialog_chip(
                    ui,
                    border_is_auto,
                    pick("轮廓跟随主题", "Auto Outline"),
                    false,
                    21.0,
                    "",
                )
                .clicked()
                    && !border_is_auto
                {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBorderThemeDefault);
                }
                if ui_kit::dialog_chip(
                    ui,
                    snap.style.no_border,
                    pick("无轮廓", "No Outline"),
                    false,
                    21.0,
                    "",
                )
                .clicked()
                    && !snap.style.no_border
                {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetNoBorder);
                }
            });
            crate::chart_ctx_menu::draw_color_swatch_grid(
                ui,
                pal,
                crate::chart_ctx_menu::CHART_BORDER_SWATCHES,
                if snap.style.no_border { None } else { snap.style.border_color },
                |c| {
                    self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBorderColor(c));
                },
            );
            let cur_bw_pt = if snap.style.no_border {
                0.0
            } else {
                snap.style.effective_border_width_pt()
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(pick("线宽", "Weight")).size(11.0).color(pal.text_weak));
                for &(pt, zh, en_lbl) in crate::chart_ctx_menu::CHART_BORDER_WIDTHS_PT {
                    let sel = !snap.style.no_border && (cur_bw_pt - pt).abs() <= 0.05;
                    if ui_kit::dialog_chip(ui, sel, pick(zh, en_lbl), false, 20.0, "").clicked() {
                        self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetBorderWidthPt(pt));
                    }
                }
            });
            let cur_fs = snap.style.effective_font_scale_pct();
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(pick("字号", "Font")).size(11.0).color(pal.text_weak));
                for &(pct, _, _) in crate::chart_ctx_menu::CHART_FONT_SCALE_PRESETS {
                    let lbl = format!("{pct}%");
                    if ui_kit::dialog_chip(ui, cur_fs == pct, &lbl, false, 20.0, "").clicked()
                        && cur_fs != pct
                    {
                        self.apply_chart_ctx_action(ci, crate::chart_ctx_menu::ChartCtxAction::SetFontScalePct(pct));
                    }
                }
            });
        });

        // 6. 版面与几何精调
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("版面与几何精调", "Layout & Geometry"));
            let mut rounded = snap.style.rounded_bars;
            if ui_kit::checkbox(ui, &mut rounded, pick("柱体微圆角", "Rounded bar corners")).changed() {
                self.mutate_chart_at(ci, "切换柱体圆角", |ch| {
                    ch.style.rounded_bars = rounded;
                    true
                });
            }
            let mut shadow = snap.style.show_card_shadow;
            if ui_kit::checkbox(ui, &mut shadow, pick("卡片柔和投影", "Soft card shadow")).changed() {
                self.mutate_chart_at(ci, "切换卡片投影", |ch| {
                    ch.style.show_card_shadow = shadow;
                    true
                });
            }
            let mut trans = snap.style.transparent_bg;
            if ui_kit::checkbox(ui, &mut trans, pick("透明卡片背景", "Transparent background")).changed() {
                self.mutate_chart_at(ci, "切换透明背景", |ch| {
                    ch.style.transparent_bg = trans;
                    true
                });
            }
            let mut vis_only = snap.style.plot_vis_only;
            if ui_kit::checkbox(
                ui,
                &mut vis_only,
                pick("仅绘制可见单元格（跟随筛选隐藏）", "Plot visible cells only"),
            )
            .changed()
            {
                self.mutate_chart_at(ci, "切换可见单元格策略", |ch| {
                    ch.style.plot_vis_only = vis_only;
                    true
                });
                self.chart_studio.last_refresh_sig =
                    (u64::MAX, u64::MAX, u64::MAX, usize::MAX, u64::MAX);
            }

            let avail = ui.available_width();
            let lbl_w = if en { 76.0_f32 } else { 54.0_f32 };
            ui.horizontal(|ui| {
                studio_field_label(ui, pick("空值处理", "Empty Cells"), lbl_w);
                let mut bp = snap.style.blank_policy;
                if ui_kit::combo_box(
                    ui,
                    "chart_blank_policy",
                    &mut bp,
                    &[
                        (BlankPolicy::Gap, pick("空距断开", "Gaps")),
                        (BlankPolicy::Zero, pick("按 0 绘制", "Zero")),
                        (BlankPolicy::Span, pick("直线连接", "Connect with line")),
                    ],
                    (avail - lbl_w - 6.0).max(110.0),
                ) {
                    self.mutate_chart_at(ci, "修改空值处理", |ch| {
                        ch.style.blank_policy = bp;
                        true
                    });
                }
            });

            if matches!(
                snap.kind,
                ChartKind::Column
                    | ChartKind::ColumnStacked
                    | ChartKind::ColumnStacked100
                    | ChartKind::Bar
                    | ChartKind::BarStacked
                    | ChartKind::BarStacked100
                    | ChartKind::Combo
                    | ChartKind::Waterfall
            ) {
                let mut gap = snap.style.gap_width as f32;
                let resp = ui.add(
                    ui_kit::VectorSlider::new(&mut gap, 20.0..=300.0)
                        .text(pick("分类间距 %", "Gap Width %"))
                        .integer(),
                );
                if resp.changed() {
                    self.live_edit_chart(ci, "调整分类间距", |ch| {
                        ch.style.gap_width = gap.round() as u16;
                    });
                }
                if ui_kit::slider_edit_finished(&resp) {
                    self.flush_chart_pending_undo();
                }
            }

            if matches!(snap.kind, ChartKind::Pie | ChartKind::Doughnut) {
                let mut ang = snap.style.first_slice_ang as f32;
                let r1 = ui.add(
                    ui_kit::VectorSlider::new(&mut ang, 0.0..=360.0)
                        .text(pick("起始角°", "First Slice °"))
                        .integer(),
                );
                if r1.changed() {
                    self.live_edit_chart(ci, "调整饼图起始角", |ch| {
                        ch.style.first_slice_ang = ang.round() as u16;
                    });
                }
                if ui_kit::slider_edit_finished(&r1) {
                    self.flush_chart_pending_undo();
                }
                let mut exp = snap.style.pie_explosion as f32;
                let r2 = ui.add(
                    ui_kit::VectorSlider::new(&mut exp, 0.0..=35.0)
                        .text(pick("扇区分离 %", "Explosion %"))
                        .integer(),
                );
                if r2.changed() {
                    self.live_edit_chart(ci, "调整扇区分离", |ch| {
                        ch.style.pie_explosion = exp.round() as u8;
                    });
                }
                if ui_kit::slider_edit_finished(&r2) {
                    self.flush_chart_pending_undo();
                }
            }

            if snap.kind == ChartKind::Doughnut {
                let mut hole = snap.style.hole_size as f32;
                let rh = ui.add(
                    ui_kit::VectorSlider::new(&mut hole, 20.0..=80.0)
                        .text(pick("圆环内径 %", "Hole Size %"))
                        .integer(),
                );
                if rh.changed() {
                    self.live_edit_chart(ci, "调整圆环内径", |ch| {
                        ch.style.hole_size = hole.round() as u8;
                    });
                }
                if ui_kit::slider_edit_finished(&rh) {
                    self.flush_chart_pending_undo();
                }
                let mut kpi = snap.analytics.show_center_kpi;
                if ui_kit::checkbox(ui, &mut kpi, pick("显示中心总计 KPI", "Show center total KPI")).changed() {
                    self.mutate_chart_at(ci, "切换中心 KPI", |ch| {
                        ch.analytics.show_center_kpi = kpi;
                        true
                    });
                }
                if kpi {
                    let mut ktitle = snap.analytics.center_kpi_title.clone();
                    let rk = ui_kit::singleline_input(
                        ui,
                        &mut ktitle,
                        ui.available_width(),
                        pick("中心 KPI 标签（默认：总计）", "Center KPI label (default: Total)"),
                    );
                    if rk.changed() {
                        self.live_edit_chart(ci, "修改中心 KPI 标题", |ch| {
                            ch.analytics.center_kpi_title = ktitle;
                        });
                    }
                    if rk.lost_focus() {
                        self.flush_chart_pending_undo();
                    }
                }
            }

            if snap.kind == ChartKind::Radar {
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("雷达样式", "Radar Style"), lbl_w);
                    let mut rs = match snap.radar_style.as_str() {
                        "standard" => "standard",
                        "filled" => "filled",
                        _ => "marker",
                    };
                    if ui_kit::combo_box(
                        ui,
                        "studio_radar_style",
                        &mut rs,
                        &[
                            ("standard", pick("标准折线", "Standard")),
                            ("marker", pick("带数据标记", "With Markers")),
                            ("filled", pick("半透明填充", "Filled")),
                        ],
                        (avail - lbl_w - 6.0).max(110.0),
                    ) {
                        self.mutate_chart_at(ci, "修改雷达样式", |ch| {
                            ch.radar_style = rs.to_string();
                            true
                        });
                    }
                });
            }
        });
    }

    pub(crate) fn pause_chart_pick(&mut self) -> Option<ChartPickState> {
        self.flush_chart_pending_undo();
        let chart = self.interaction.selected_chart()?;
        let sheet = self.wb.sheet(self.sheet_idx);
        let current = sheet.charts.get(chart)?;
        let key = self.chart_studio.source_edit_key.as_ref()?;
        if key.doc_uid != self.doc_uid
            || key.sheet_id != sheet.identity
            || key.chart_uid != current.uid.raw()
        {
            return None;
        }
        let transposed = current.style.switch_row_col;
        let state = ChartPickState {
            key: self.chart_studio.source_edit_key.take()?,
            revision: self.doc_gen,
            chart,
            series: self.chart_studio.selected_series,
            chart_tab: self.chrome.ribbon_tab == 101,
            transposed,
            draft: std::mem::take(&mut self.chart_studio.source_edit_buf),
            dirty: self.chart_studio.source_edit_dirty,
            picked: self.chart_studio.picked_source.take(),
        };
        self.clear_canvas_focus();
        Some(state)
    }

    pub(crate) fn resume_chart_pick(&mut self, state: ChartPickState) -> bool {
        // Individual series have no stable ID. Reject an intervening edit
        // rather than applying the result to another series at the same index.
        let sheet = self.wb.sheet(self.sheet_idx);
        if self.doc_uid != state.key.doc_uid
            || self.doc_gen != state.revision
            || sheet.identity != state.key.sheet_id
            || sheet.charts.get(state.chart).is_none_or(|c| c.uid.raw() != state.key.chart_uid)
        {
            self.set_status_warn(pick(
                "图表或数据已变更，请重新拾取",
                "Chart or data changed. Pick the range again.",
            ));
            return false;
        }
        self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(state.chart));
        self.open_chart_studio_for_selected();
        if state.chart_tab {
            self.chrome.ribbon_tab = 101;
        }
        let studio = &mut self.chart_studio;
        studio.active_tab = ChartStudioTab::Data;
        studio.selected_series = state.series;
        studio.source_edit_key = Some(state.key);
        studio.source_edit_revision = state.revision;
        studio.source_edit_buf = state.draft;
        studio.source_edit_dirty = state.dirty;
        studio.picked_source = state.picked;
        true
    }

    pub(crate) fn chart_pick_valid(
        &self,
        field: PickField,
        rect: (u32, u32, u32, u32),
        chart: Option<&ChartPickState>,
    ) -> Result<(), &'static str> {
        let transposed = match field {
            PickField::ChartWizard => {
                if rect.0 == rect.2 && rect.1 == rect.3 {
                    return Err(pick("请选择至少两个单元格", "Select at least two cells"));
                }
                self.chart_studio.wizard.as_ref().map(|w| w.switch_row_col)
            }
            PickField::ChartSource => chart.map(|state| state.transposed),
            _ => None,
        }.ok_or_else(|| pick("图表已关闭", "Chart closed"))?;
        if !sheetcore::chart_engine::chart_selection_supported(rect, transposed) {
            return Err(pick(
                "图表源区域过大，请选择不超过 2,097,152 个单元格且不超过 4,096 个系列的区域",
                "Chart range too large. Select up to 2,097,152 cells and 4,096 series.",
            ));
        }
        Ok(())
    }

    fn draw_chart_reference_fields(
        &mut self,
        ui: &mut egui::Ui,
        ci: usize,
        si: usize,
        snap: &Chart,
    ) {
        let label_w = if is_en() { 78.0 } else { 54.0 };
        let mut row = |field: PickField, label: &str, original: &str, assign: fn(&mut Series, String)| {
            let action = if field == PickField::ChartBubble { "修改气泡引用" } else { "修改系列引用" };
            ui.horizontal(|ui| {
                studio_field_label(ui, label, label_w);
                let mut value = original.to_owned();
                let edit = ui.push_id((snap.uid.raw(), si, field), |ui| {
                    ui_kit::pick_input(ui, &mut value, ui.available_width(), "", field)
                }).inner;
                if edit.changed() {
                    if ui_kit::picked_sheet(ui.ctx(), field).is_some() {
                        self.mutate_chart_at(ci, action, |chart| {
                            let Some(series) = chart.series.get_mut(si) else { return false };
                            assign(series, value);
                            true
                        });
                    } else {
                        self.live_edit_chart(ci, action, |chart| {
                            if let Some(series) = chart.series.get_mut(si) {
                                assign(series, value);
                            }
                        });
                    }
                }
                if edit.lost_focus() {
                    self.flush_chart_pending_undo();
                }
            });
        };
        let s = &snap.series[si];
        row(PickField::ChartName, pick("名称引用", "Name Ref"), &s.name_ref, |s, v| s.name_ref = v);
        row(PickField::ChartCategory, pick("分类引用", "Category Ref"), &s.cat_ref, |s, v| s.cat_ref = v);
        row(PickField::ChartValues, pick("数值引用", "Values Ref"), &s.val_ref, |s, v| s.val_ref = v);
        if snap.kind == ChartKind::Bubble {
            row(PickField::ChartBubble, pick("气泡大小", "Bubble Size"), &s.size_ref, |s, v| s.size_ref = v);
        }
    }

    fn draw_studio_tab_data(
        &mut self,
        ui: &mut egui::Ui,
        ci: usize,
        snap: &Chart,
        trigger_switch_rc: &mut bool,
        trigger_apply_source: &mut bool,
        trigger_refresh_refs: &mut bool,
    ) {
        let en = is_en();
        let pal = crate::theme::palette();

        // 1. 源数据区域
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("源数据区域", "Source Data Range"));
            let avail = ui.available_width();
            let apply_w = if en { 52.0_f32 } else { 46.0_f32 };
            let refresh_w = if en { 60.0_f32 } else { 46.0_f32 };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let src_w = avail - apply_w - refresh_w - 2.0 * ui.spacing().item_spacing.x;
                // egui 的光标、输入法与文本撤销状态也要跟随数据源切换。
                let editor_id = ui.make_persistent_id(("chart_source", &self.chart_studio.source_edit_key));
                let r_src = ui.push_id(editor_id, |ui| {
                    ui_kit::pick_input(
                        ui,
                        &mut self.chart_studio.source_edit_buf,
                        src_w,
                        pick("例如 A1:D12", "e.g. A1:D12"),
                        PickField::ChartSource,
                    )
                }).inner;
                if let Some(source) = ui_kit::picked_sheet(ui.ctx(), PickField::ChartSource) {
                    // The picker fills a draft. Only Apply or a subsequent edit
                    // should replace the existing chart's data and series.
                    self.chart_studio.picked_source = Some(source);
                    self.chart_studio.source_edit_dirty = false;
                } else if r_src.changed() {
                    self.chart_studio.picked_source = None;
                    self.chart_studio.source_edit_dirty = true;
                }
                let submitted = ui_kit::text_edit_enter_submitted(ui, &r_src);
                if (r_src.lost_focus() || submitted)
                    && !ui_kit::pick_requested(ui.ctx(), PickField::ChartSource)
                {
                    self.flush_chart_pending_undo();
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.chart_studio.clear_source_editor();
                    } else if !ui_kit::text_edit_ime_busy(ui.ctx(), r_src.id)
                        && !ui_kit::text_edit_context_menu_open(ui.ctx(), r_src.id)
                        && (submitted || self.chart_studio.source_edit_dirty)
                    {
                        *trigger_apply_source = true;
                        self.chart_studio.source_edit_dirty = false;
                    }
                }
                if ui_kit::compact_button_sized(ui, pick("应用", "Apply"), Vec2::new(apply_w, 24.0)).clicked() {
                    *trigger_apply_source = true;
                    self.chart_studio.source_edit_dirty = false;
                }
                if ui_kit::compact_button_sized(ui, pick("刷新", "Refresh"), Vec2::new(refresh_w, 24.0)).clicked() {
                    *trigger_refresh_refs = true;
                    self.chart_studio.source_edit_dirty = false;
                }
            });
            ui.horizontal_wrapped(|ui| {
                if swap_row_col_button(ui, false).clicked() {
                    *trigger_switch_rc = true;
                }
                if ui_kit::compact_button_sized(ui, pick("+ 新增系列", "+ Add Series"), Vec2::new(96.0, 26.0))
                    .clicked()
                {
                    let n = snap.series.len() + 1;
                    let default_series_name = if en {
                        format!("Series {n}")
                    } else {
                        format!("系列 {n}")
                    };
                    self.mutate_chart_at(ci, "新增图表系列", |ch| {
                        let base_cats = ch
                            .series
                            .first()
                            .map(|s| s.cats.clone())
                            .unwrap_or_default();
                        let base_cat_ref = ch
                            .series
                            .first()
                            .map(|s| s.cat_ref.clone())
                            .unwrap_or_default();
                        let base_len = ch.series.first().map(|s| s.vals.len()).unwrap_or(3);
                        ch.series.push(Series {
                            name: default_series_name,
                            cats: base_cats,
                            vals: vec![0.0; base_len],
                            cat_ref: base_cat_ref,
                            ..Default::default()
                        });
                        true
                    });
                    self.chart_studio.selected_series = snap.series.len();
                }
            });

            if snap.has_any_filter() {
                let hidden_s = snap.series.iter().filter(|s| s.hidden).count();
                let hidden_c = self.wb.sheet(self.sheet_idx).charts.get(ci)
                    .map(studio_hidden_categories).unwrap_or_default();
                let name_override = !snap.series_name_mode.is_auto() || !snap.cat_name_mode.is_auto();
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let summary = if en {
                            if name_override {
                                format!(
                                    "Chart filter active ({hidden_s} hidden series, {hidden_c} hidden categories, custom name mode)"
                                )
                            } else {
                                format!(
                                    "Chart filter active ({hidden_s} hidden series, {hidden_c} hidden categories)"
                                )
                            }
                        } else if name_override {
                            format!("已启用图表筛选（隐藏 {hidden_s} 个系列、{hidden_c} 个类别，已调名称模式）")
                        } else {
                            format!("已启用图表筛选（隐藏 {hidden_s} 个系列、{hidden_c} 个类别）")
                        };
                        ui.add(
                            egui::Label::new(egui::RichText::new(summary).size(11.0).color(pal.accent)).wrap(),
                        );
                        ui.horizontal(|ui| {
                            if ui_kit::compact_button(ui, pick("编辑筛选…", "Edit Filter…")).clicked() {
                                self.chart_studio.last_ui_pass = ui.ctx().cumulative_pass_nr();
                                self.open_or_toggle_chart_popover(
                                    ci,
                                    chart_view::ChartSidePopoverKind::Filter,
                                    None,
                                );
                            }
                            if ui_kit::compact_button(ui, pick("清除筛选", "Clear Filter")).clicked() {
                                self.clear_chart_filter_at(ci);
                            }
                        });
                    });
            }
        });

        // 2. 数据系列列表
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(
                ui,
                &if en {
                    format!("Data Series ({})", snap.series.len())
                } else {
                    format!("数据系列 ({})", snap.series.len())
                },
            );
            if snap.series.is_empty() {
                ui.label(egui::RichText::new(pick("暂无系列", "No series")).color(pal.text_weak));
                return;
            }
            if self.chart_studio.selected_series >= snap.series.len() {
                self.chart_studio.selected_series = 0;
            }

            for (si, s) in snap.series.iter().enumerate() {
                let sel = self.chart_studio.selected_series == si;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let mut vis = !s.hidden;
                    if ui_kit::checkbox(ui, &mut vis, "")
                        .on_hover_text(pick("显示/隐藏该系列", "Show/hide series"))
                        .changed()
                    {
                        self.mutate_chart_at(ci, "切换系列显隐", |ch| {
                            if let Some(t) = ch.series.get_mut(si) {
                                t.hidden = !vis;
                                return true;
                            }
                            false
                        });
                    }
                    let mut rgb_arr = s.color.unwrap_or_else(|| series_rgb(snap, si));
                    if ui_kit::color_swatch_picker(
                        ui,
                        ("chart_series_col", ci, si),
                        &mut rgb_arr,
                        pick("系列颜色", "Series Color"),
                    ) {
                        self.live_edit_chart(ci, "修改系列颜色", |ch| {
                            if let Some(t) = ch.series.get_mut(si) {
                                t.color = Some(rgb_arr);
                            }
                        });
                    }
                    let label = if s.name.is_empty() {
                        if en {
                            format!("Series {}", si + 1)
                        } else {
                            format!("系列 {}", si + 1)
                        }
                    } else {
                        s.name.clone()
                    };
                    let mut rt = egui::RichText::new(label).color(if s.hidden {
                        pal.text_muted
                    } else {
                        pal.text
                    });
                    if s.hidden {
                        rt = rt.strikethrough();
                    }
                    if ui_kit::selectable_item(ui, sel, rt).clicked() {
                        self.chart_studio.selected_series = si;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if snap.series.len() > 1
                            && ui_kit::compact_danger_button(ui, pick("删除", "Delete"))
                                .on_hover_text(pick("删除系列", "Delete series"))
                                .clicked()
                        {
                            self.mutate_chart_at(ci, "删除图表系列", |ch| {
                                if si < ch.series.len() {
                                    ch.series.remove(si);
                                    return true;
                                }
                                false
                            });
                        }
                        if si + 1 < snap.series.len() && ui_kit::compact_button(ui, "↓").clicked() {
                            self.mutate_chart_at(ci, "下移系列顺序", |ch| {
                                ch.series.swap(si, si + 1);
                                true
                            });
                        }
                        if si > 0 && ui_kit::compact_button(ui, "↑").clicked() {
                            self.mutate_chart_at(ci, "上移系列顺序", |ch| {
                                ch.series.swap(si - 1, si);
                                true
                            });
                        }
                    });
                });
            }
        });

        if snap.series.is_empty() {
            return;
        }

        // 3. 选中系列的详细设置卡片
        let si = self.chart_studio.selected_series.min(snap.series.len() - 1);
        let s = &snap.series[si];
        studio_section_card(ui, |ui| {
            let avail = ui.available_width();
            let lbl_w = if en { 64.0_f32 } else { 54.0_f32 };
            let ctrl_w = (avail - lbl_w - 6.0).max(100.0);
            ui_kit::dialog_section_title(
                ui,
                &if en {
                    format!("Series #{} Settings", si + 1)
                } else {
                    format!("系列 #{} 精调", si + 1)
                },
            );
            let mut sname = s.name.clone();
            ui.horizontal(|ui| {
                studio_field_label(ui, pick("名称", "Name"), lbl_w);
                let r = ui_kit::singleline_edit(ui, &mut sname, |te| te.desired_width(ctrl_w));
                if r.changed() {
                    self.live_edit_chart(ci, "修改系列名称", |ch| {
                        if let Some(t) = ch.series.get_mut(si) {
                            if t.name != sname {
                                t.name_ref.clear();
                                t.name = sname;
                            }
                        }
                    });
                }
                if r.lost_focus() {
                    self.flush_chart_pending_undo();
                }
            });

            ui.horizontal(|ui| {
                studio_field_label(ui, pick("图型", "Type"), lbl_w);
                let mut sk = s.kind;
                if ui_kit::combo_box(
                    ui,
                    "studio_ser_kind",
                    &mut sk,
                    &[
                        (None, pick("跟随图表", "Chart Default")),
                        (Some(ChartKind::Column), chart_kind_label(ChartKind::Column)),
                        (Some(ChartKind::Line), chart_kind_label(ChartKind::Line)),
                        (Some(ChartKind::Area), chart_kind_label(ChartKind::Area)),
                        (Some(ChartKind::Scatter), chart_kind_label(ChartKind::Scatter)),
                    ],
                    ctrl_w,
                ) {
                    self.mutate_chart_at(ci, "修改系列图型", |ch| {
                        if let Some(t) = ch.series.get_mut(si) {
                            t.kind = sk;
                            if sk.is_some() {
                                ch.kind = ChartKind::Combo;
                            }
                            return true;
                        }
                        false
                    });
                }
            });

            let ser_eff_kind = s.effective_kind(snap.kind);
            let allow_secondary = chart_control_capabilities(snap.kind).secondary_axis;
            let allow_smooth = crate::chart_ctx_menu::smooth_capable_kind(ser_eff_kind);
            let allow_stepped = chart_control_capabilities(ser_eff_kind).line_style;
            if allow_secondary || allow_smooth || allow_stepped {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 5.0);
                    if allow_secondary {
                        let mut sec = s.secondary;
                        if ui_kit::checkbox(ui, &mut sec, pick("次纵轴", "Secondary Axis")).changed() {
                            self.mutate_chart_at(ci, "切换次坐标轴", |ch| {
                                if let Some(t) = ch.series.get_mut(si) {
                                    t.secondary = sec;
                                    return true;
                                }
                                false
                            });
                        }
                    }
                    if allow_smooth {
                        let mut smooth = s.smooth;
                        if ui_kit::checkbox(ui, &mut smooth, pick("平滑曲线", "Smooth line")).changed() {
                            self.mutate_chart_at(ci, "切换平滑曲线", |ch| {
                                if let Some(t) = ch.series.get_mut(si) {
                                    t.smooth = smooth;
                                    if smooth {
                                        t.stepped = false;
                                    }
                                    return true;
                                }
                                false
                            });
                        }
                    }
                    if allow_stepped {
                        let mut stepped = s.stepped;
                        if ui_kit::checkbox(ui, &mut stepped, pick("阶梯线", "Stepped line")).changed() {
                            self.mutate_chart_at(ci, "切换阶梯折线", |ch| {
                                if let Some(t) = ch.series.get_mut(si) {
                                    t.stepped = stepped;
                                    if stepped {
                                        t.smooth = false;
                                    }
                                    return true;
                                }
                                false
                            });
                        }
                    }
                });
            }

            if chart_control_capabilities(ser_eff_kind).markers {
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("数据标记", "Marker"), lbl_w);
                    let mut mk = s.marker;
                    if ui_kit::combo_box(
                        ui,
                        "studio_ser_marker",
                        &mut mk,
                        &[
                            (MarkerStyle::Auto, pick("自动", "Auto")),
                            (MarkerStyle::None, pick("无", "None")),
                            (MarkerStyle::Circle, pick("圆形", "Circle")),
                            (MarkerStyle::Square, pick("方形", "Square")),
                            (MarkerStyle::Diamond, pick("菱形", "Diamond")),
                            (MarkerStyle::Triangle, pick("三角", "Triangle")),
                        ],
                        ctrl_w,
                    ) {
                        self.mutate_chart_at(ci, "修改数据标记", |ch| {
                            if let Some(t) = ch.series.get_mut(si) {
                                t.marker = mk;
                                return true;
                            }
                            false
                        });
                    }
                });
            }
            if chart_control_capabilities(ser_eff_kind).line_style {
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("线条样式", "Dash"), lbl_w);
                    let mut ds = s.dash;
                    if ui_kit::combo_box(
                        ui,
                        "studio_ser_dash",
                        &mut ds,
                        &[
                            (LineDash::Solid, pick("实线", "Solid")),
                            (LineDash::Dash, pick("虚线", "Dash")),
                            (LineDash::Dot, pick("点线", "Dot")),
                            (LineDash::DashDot, pick("点划线", "Dash-Dot")),
                        ],
                        ctrl_w,
                    ) {
                        self.mutate_chart_at(ci, "修改线型", |ch| {
                            if let Some(t) = ch.series.get_mut(si) {
                                t.dash = ds;
                                return true;
                            }
                            false
                        });
                    }
                });

                let mut lw = if s.line_width > 0.0 { s.line_width } else { 2.2 };
                let rlw = ui.add(ui_kit::VectorSlider::new(&mut lw, 1.0..=5.0).text(pick("线宽 pt", "Width pt")));
                if rlw.changed() {
                    self.live_edit_chart(ci, "调整系列线宽", |ch| {
                        if let Some(t) = ch.series.get_mut(si) {
                            t.line_width = lw;
                        }
                    });
                }
                if ui_kit::slider_edit_finished(&rlw) {
                    self.flush_chart_pending_undo();
                }
            }

            ui.separator();
            self.draw_chart_reference_fields(ui, ci, si, snap);
            if ui_kit::compact_button_sized(
                ui,
                pick("按引用立即重读数据", "Reload Data from References"),
                Vec2::new(avail, 26.0),
            )
            .clicked()
            {
                *trigger_refresh_refs = true;
            }
        });
    }

    fn draw_studio_tab_axes(&mut self, ui: &mut egui::Ui, ci: usize, snap: &Chart) {
        let pal = crate::theme::palette();
        if !snap.kind.is_cartesian() {
            ui.label(pick("此图表类型没有可设置的坐标轴。", "This chart type has no adjustable axes."));
            return;
        }
        let controls = chart_control_capabilities(snap.kind);
        let secondary = controls.secondary_axis && snap.has_secondary_axis();
        if self.chart_studio.axis_tab == ChartAxisTab::YSecondary && !secondary {
            self.chart_studio.axis_tab = ChartAxisTab::YPrimary;
            self.chart_studio.axis_bounds_warn = false;
        }
        let tab = self.chart_studio.axis_tab;
        let category = tab == ChartAxisTab::X && !controls.numeric_x;
        let ax: AxisConfig = match tab {
            ChartAxisTab::YPrimary => snap.effective_y_axis(),
            ChartAxisTab::YSecondary => snap.y2_axis.clone(),
            ChartAxisTab::X => snap.effective_x_axis(),
        };
        let apply_axis = |ch: &mut Chart, new_ax: AxisConfig| match tab {
            ChartAxisTab::YPrimary => {
                ch.y_axis = new_ax;
                ch.sync_axis_compat();
            }
            ChartAxisTab::YSecondary => {
                ch.y2_axis = new_ax;
            }
            ChartAxisTab::X => {
                ch.x_axis = new_ax;
                ch.sync_axis_compat();
            }
        };

        // 1. 坐标轴选择、标题与网格
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("坐标轴与网格", "Axis & Gridlines"));
            ui.horizontal_wrapped(|ui| {
                for (t, lbl) in [
                    (ChartAxisTab::YPrimary, pick("主 Y 轴", "Primary Y")),
                    (ChartAxisTab::YSecondary, pick("次 Y 轴", "Secondary Y")),
                    (ChartAxisTab::X, pick("X 分类/值轴", "X Axis")),
                ] {
                    if t == ChartAxisTab::YSecondary && !secondary {
                        continue;
                    }
                    if ui_kit::dialog_chip(ui, self.chart_studio.axis_tab == t, lbl, false, 22.0, "")
                        .clicked()
                    {
                        self.chart_studio.axis_tab = t;
                        self.chart_studio.axis_bounds_warn = false;
                    }
                }
            });

            let mut title = ax.title.clone();
            ui.label(egui::RichText::new(pick("坐标轴标题", "Axis Title")).size(11.0).color(pal.text_weak));
            let rt = ui_kit::singleline_input(
                ui,
                &mut title,
                ui.available_width(),
                pick("可选轴标题", "Optional axis title"),
            );
            if rt.changed() {
                let mut next = ax.clone();
                next.title = title;
                self.live_edit_chart(ci, "修改坐标轴标题", |ch| apply_axis(ch, next));
            }
            if rt.lost_focus() {
                self.flush_chart_pending_undo();
            }

            let mut hidden = ax.hidden;
            if ui_kit::checkbox(ui, &mut hidden, pick("隐藏该坐标轴", "Hide axis")).changed() {
                let mut next = ax.clone();
                next.hidden = hidden;
                self.mutate_chart_at(ci, "切换坐标轴显示", |ch| {
                    apply_axis(ch, next);
                    true
                });
            }
            if category {
                return;
            }
            if tab != ChartAxisTab::YSecondary {
                let mut maj = ax.show_major_grid;
                if ui_kit::checkbox(ui, &mut maj, pick("显示主网格线", "Show major gridlines")).changed() {
                    let mut next = ax.clone();
                    next.show_major_grid = maj;
                    self.mutate_chart_at(ci, "切换主网格线", |ch| {
                        apply_axis(ch, next);
                        true
                    });
                }
                let mut min_g = ax.show_minor_grid;
                if ui_kit::checkbox(ui, &mut min_g, pick("显示次网格线", "Show minor gridlines")).changed() {
                    let mut next = ax.clone();
                    next.show_minor_grid = min_g;
                    self.mutate_chart_at(ci, "切换次网格线", |ch| {
                        apply_axis(ch, next);
                        true
                    });
                }
            }
            let mut rev = ax.reverse;
            if ui_kit::checkbox(ui, &mut rev, pick("逆序刻度（反转方向）", "Values in reverse order")).changed() {
                let mut next = ax.clone();
                next.reverse = rev;
                self.mutate_chart_at(ci, "切换坐标轴逆序", |ch| {
                    apply_axis(ch, next);
                    true
                });
            }
            let mut is_log = ax.log_base.is_some();
            if ui_kit::checkbox(ui, &mut is_log, pick("对数刻度（Base 10）", "Logarithmic scale (Base 10)")).changed() {
                let mut next = ax.clone();
                next.log_base = is_log.then_some(10.0);
                self.mutate_chart_at(ci, "切换对数刻度", |ch| {
                    apply_axis(ch, next);
                    true
                });
            }
        });

        if category {
            return;
        }

        // 2. 刻度范围与步长
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("刻度范围与步长", "Bounds & Units"));
            let mut auto_bounds = ax.min.is_none() && ax.max.is_none();
            if ui_kit::checkbox(ui, &mut auto_bounds, pick("自动计算最小/最大值", "Auto min / max bounds")).changed() {
                self.chart_studio.axis_bounds_warn = false;
                let mut next = ax.clone();
                if auto_bounds {
                    next.min = None;
                    next.max = None;
                } else {
                    next.min = Some(0.0);
                    next.max = Some(100.0);
                }
                self.mutate_chart_at(ci, "切换坐标轴范围模式", |ch| {
                    apply_axis(ch, next);
                    true
                });
            }
            if !auto_bounds {
                let mut lo = ax.min.unwrap_or(0.0);
                let mut hi = ax.max.unwrap_or(100.0);
                let step_min = ax.major_unit.filter(|u| *u > 0.0).unwrap_or(1.0).min(1.0);
                let spin_w = ((ui.available_width() - 80.0) * 0.5).clamp(58.0, 92.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(egui::RichText::new(pick("下限", "Min")).size(12.0).color(pal.text_weak));
                    let c1 = ui_kit::spin(ui, &mut lo, -1e12, 1e12, 1.0, spin_w);
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(pick("上限", "Max")).size(12.0).color(pal.text_weak));
                    let c2 = ui_kit::spin(ui, &mut hi, -1e12, 1e12, 1.0, spin_w);
                    if c1 || c2 {
                        if lo >= hi {
                            if c1 {
                                hi = lo + step_min;
                            } else {
                                lo = hi - step_min;
                            }
                            self.chart_studio.axis_bounds_warn = true;
                        } else {
                            self.chart_studio.axis_bounds_warn = false;
                        }
                        let mut next = ax.clone();
                        next.min = Some(lo);
                        next.max = Some(hi);
                        self.live_edit_chart(ci, "修改坐标轴边界", |ch| apply_axis(ch, next));
                    }
                });
                if lo >= hi || self.chart_studio.axis_bounds_warn {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(pick(
                                "下限须小于上限，已自动保持有效范围",
                                "Min must be less than Max; valid range restored",
                            ))
                            .size(11.0)
                            .color(pal.err_fg),
                        )
                        .wrap(),
                    );
                }
            }
            let mut auto_step = ax.major_unit.is_none();
            ui.horizontal(|ui| {
                if ui_kit::checkbox(ui, &mut auto_step, pick("自动步长", "Auto major unit")).changed() {
                    let mut next = ax.clone();
                    next.major_unit = if auto_step { None } else { Some(20.0) };
                    self.mutate_chart_at(ci, "切换坐标轴步长", |ch| {
                        apply_axis(ch, next);
                        true
                    });
                }
                if !auto_step {
                    let mut step = ax.major_unit.unwrap_or(20.0).max(1e-6);
                    if ui_kit::spin(ui, &mut step, 1e-6, 1e12, 1.0, 82.0) {
                        let mut next = ax.clone();
                        next.major_unit = Some(step);
                        self.live_edit_chart(ci, "修改坐标轴步长", |ch| apply_axis(ch, next));
                    }
                }
            });
        });

        // 3. 数字格式
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("数字格式", "Number Format"));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                for &(lbl, code) in AXIS_NUM_FMT_PRESETS {
                    if ui_kit::dialog_chip(ui, ax.num_fmt == code, axis_num_fmt_label(lbl), false, 21.0, "")
                        .clicked()
                    {
                        let mut next = ax.clone();
                        next.num_fmt = code.to_string();
                        self.mutate_chart_at(ci, "修改坐标轴格式", |ch| {
                            apply_axis(ch, next);
                            true
                        });
                    }
                }
            });
            let mut fmt = ax.num_fmt.clone();
            let rf = ui_kit::singleline_input(
                ui,
                &mut fmt,
                ui.available_width(),
                pick("自定义数字格式，如 ¥#,##0.0", "Custom format code, e.g. $#,##0.0"),
            );
            if rf.changed() {
                let mut next = ax.clone();
                next.num_fmt = fmt;
                self.live_edit_chart(ci, "修改坐标轴格式", |ch| apply_axis(ch, next));
            }
            if rf.lost_focus() {
                self.flush_chart_pending_undo();
            }
        });
    }

    fn draw_studio_tab_labels(&mut self, ui: &mut egui::Ui, ci: usize, snap: &Chart) {
        let pal = crate::theme::palette();
        let en = is_en();
        // Query label capabilities directly on the live chart (zero clone!) so data-presence
        // checks reflect the actual point arrays even though `snap` omits series data.
        let (caps, any_label, use_callout) = self
            .wb
            .sheet(self.sheet_idx)
            .charts
            .get(ci)
            .map(|real| {
                (
                    chart_label_capabilities(real),
                    chart_has_visible_data_labels(real),
                    pie_labels_use_callout(real),
                )
            })
            .unwrap_or_else(|| {
                (
                    chart_label_capabilities(snap),
                    chart_has_visible_data_labels(snap),
                    pie_labels_use_callout(snap),
                )
            });

        // 1. 图例设置
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("图例设置", "Legend"));
            let legend_tip = if caps.legend_is_series_interactive {
                pick(
                    "提示：画布上单击图例项可显隐该系列，双击可单独聚焦",
                    "Tip: Click a legend item to toggle visibility, or double-click to isolate.",
                )
            } else if caps.supports_legend {
                pick(
                    "提示：图例展示各分类或语义项对应的配色说明",
                    "Tip: Legend displays color keys for categories or chart items.",
                )
            } else {
                pick(
                    "当前图表暂无可显示的图例数据",
                    "No legend items available for the current chart data.",
                )
            };
            ui.add(
                egui::Label::new(
                    egui::RichText::new(legend_tip)
                        .size(11.0)
                        .color(pal.text_weak),
                )
                .wrap(),
            );
            let mut show_leg = caps.supports_legend && snap.legend;
            if ui_kit::checkbox_enabled(
                ui,
                caps.supports_legend,
                &mut show_leg,
                pick("显示图例", "Show Legend"),
            )
            .on_disabled_hover_text(pick(
                "当前图表无可用图例项",
                "No legend items available for this chart.",
            ))
            .changed()
            {
                self.mutate_chart_at(ci, "切换图例显示", |ch| {
                    ch.legend = show_leg;
                    if show_leg && ch.legend_pos.is_empty() {
                        ch.legend_pos = "r".into();
                    }
                    true
                });
            }
            if caps.supports_legend && show_leg {
                let cur_leg_pos = if snap.legend_pos.is_empty() {
                    "b"
                } else {
                    snap.legend_pos.as_str()
                };
                ui.horizontal_wrapped(|ui| {
                    for (code, lbl) in [
                        ("t", pick("顶部", "Top")),
                        ("b", pick("底部", "Bottom")),
                        ("l", pick("左侧", "Left")),
                        ("r", pick("右侧", "Right")),
                    ] {
                        if ui_kit::dialog_chip(ui, cur_leg_pos == code, lbl, false, 22.0, "").clicked() {
                            self.mutate_chart_at(ci, "修改图例位置", |ch| {
                                ch.legend_pos = code.to_string();
                                ch.legend = true;
                                true
                            });
                        }
                    }
                });
            }
        });

        // 2. 数据标签
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("数据标签", "Data Labels"));

            let mut show_val = caps.supports_value && snap.show_labels;
            if ui_kit::checkbox_enabled(
                ui,
                caps.supports_value,
                &mut show_val,
                pick("显示数值标签", "Value"),
            )
            .on_disabled_hover_text(pick(
                "当前图表无可用数值数据",
                "No numeric values available for this chart.",
            ))
            .changed()
            {
                self.mutate_chart_at(ci, "切换数值标签", |ch| {
                    ch.show_labels = show_val;
                    true
                });
            }

            let mut show_cat = caps.supports_category && snap.label_opts.show_cat;
            let cat_lbl = if matches!(snap.kind, ChartKind::Scatter | ChartKind::Bubble) {
                pick("显示类别 / X 值", "Category / X Value")
            } else {
                pick("显示类别名称", "Category Name")
            };
            let cat_disabled_tip = if snap.kind == ChartKind::BoxWhisker {
                pick(
                    "当前箱线图按系列分箱，请勾选「显示系列名称」",
                    "This Box & Whisker chart groups by series; use Series Name instead.",
                )
            } else {
                pick(
                    "当前图表无可用类别标签",
                    "Category labels are unavailable for this chart.",
                )
            };
            if ui_kit::checkbox_enabled(ui, caps.supports_category, &mut show_cat, cat_lbl)
                .on_disabled_hover_text(cat_disabled_tip)
                .changed()
            {
                self.mutate_chart_at(ci, "切换类别标签", |ch| {
                    ch.label_opts.show_cat = show_cat;
                    true
                });
            }

            let mut show_ser = caps.supports_series && snap.label_opts.show_ser;
            if ui_kit::checkbox_enabled(
                ui,
                caps.supports_series,
                &mut show_ser,
                pick("显示系列名称", "Series Name"),
            )
            .on_disabled_hover_text(pick(
                "当前图表无可用系列标签",
                "Series labels are unavailable for this chart.",
            ))
            .changed()
            {
                self.mutate_chart_at(ci, "切换系列标签", |ch| {
                    ch.label_opts.show_ser = show_ser;
                    true
                });
            }

            let mut show_pct = caps.supports_percent && snap.label_opts.show_pct;
            if ui_kit::checkbox_enabled(
                ui,
                caps.supports_percent,
                &mut show_pct,
                pick("显示占比百分比", "Percentage"),
            )
            .on_disabled_hover_text(pick(
                "占比百分比仅适用于饼图、圆环图、堆积图、漏斗图、矩形树图与直方图",
                "Percentage labels apply to Pie, Doughnut, Stacked, Funnel, Treemap, and Histogram charts.",
            ))
            .changed()
            {
                self.mutate_chart_at(ci, "切换百分比标签", |ch| {
                    ch.label_opts.show_pct = show_pct;
                    true
                });
            }

            let leader_enabled = caps.supports_leader_lines && use_callout;
            let mut leader = leader_enabled && snap.label_opts.leader_lines;
            let leader_disabled_tip = if !caps.supports_leader_lines {
                pick(
                    "防撞引导线仅适用于饼图与圆环图的外侧标签",
                    "Leader lines apply only to outside labels on Pie and Doughnut charts.",
                )
            } else if !any_label {
                pick(
                    "请先勾选至少一项数据标签后再启用引导线",
                    "Enable at least one data label before showing leader lines.",
                )
            } else {
                pick(
                    "当前标签位于扇区内部，切换位置为「外侧牵引」后可显示引导线",
                    "Labels are inside slices; switch position to Outside End to show leader lines.",
                )
            };
            if ui_kit::checkbox_enabled(
                ui,
                leader_enabled,
                &mut leader,
                pick("显示防撞引导线", "Show leader lines"),
            )
            .on_disabled_hover_text(leader_disabled_tip)
            .changed()
            {
                self.mutate_chart_at(ci, "切换标签引导线", |ch| {
                    ch.label_opts.leader_lines = leader;
                    true
                });
            }

            let pos_enabled = !caps.allowed_positions.is_empty() && any_label;
            let pos_disabled_tip = if caps.allowed_positions.is_empty() {
                pick(
                    "当前图表不支持调整标签位置",
                    "Label position cannot be adjusted for this chart.",
                )
            } else {
                pick(
                    "请先勾选至少一项数据标签后再调整位置",
                    "Enable at least one data label before changing position.",
                )
            };
            let avail = ui.available_width();
            let lbl_w = if en { 84.0_f32 } else { 54.0_f32 };
            ui.horizontal(|ui| {
                studio_field_label(ui, pick("标签位置", "Label Position"), lbl_w);
                let mut lp = effective_label_position(snap.kind, &snap.label_opts.position);
                let options: Vec<(&str, &str)> = if caps.allowed_positions.is_empty() {
                    vec![("", pick("自动", "Auto"))]
                } else {
                    caps.allowed_positions
                        .iter()
                        .map(|&code| (code, label_position_display(snap.kind, code)))
                        .collect()
                };
                let resp = ui
                    .add_enabled_ui(pos_enabled, |ui| {
                        if ui_kit::combo_box(
                            ui,
                            "studio_lbl_pos",
                            &mut lp,
                            &options,
                            (avail - lbl_w - 6.0).max(110.0),
                        ) {
                            self.mutate_chart_at(ci, "修改标签位置", |ch| {
                                ch.label_opts.position = lp.to_string();
                                true
                            });
                        }
                    })
                    .response;
                if !pos_enabled {
                    resp.on_disabled_hover_text(pos_disabled_tip);
                }
            });
            if !any_label && !caps.allowed_positions.is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(pick(
                            "提示：请先勾选上方至少一项数据标签内容，再调整引导线或位置",
                            "Tip: Enable at least one data label option above to adjust leader lines or position.",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }
        });
    }

    fn draw_studio_tab_analytics(
        &mut self,
        ui: &mut egui::Ui,
        ci: usize,
        snap: &Chart,
        trigger_export_svg: &mut bool,
        trigger_duplicate: &mut bool,
        trigger_delete: &mut bool,
    ) {
        let en = is_en();
        let pal = crate::theme::palette();
        if en && self.chart_studio.new_ref_label == "目标线" {
            self.chart_studio.new_ref_label = "Target".into();
        } else if !en && self.chart_studio.new_ref_label == "Target" {
            self.chart_studio.new_ref_label = "目标线".into();
        }

        // 1. 智能商业洞察开关（超越 Excel）
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("智能洞察标注", "Smart Insights"));
            let mut hi_ext = snap.analytics.highlight_extrema;
            if chart_control_capabilities(snap.kind).extrema && ui_kit::checkbox(
                ui,
                &mut hi_ext,
                pick("自动高亮极值点 (Max / Min)", "Highlight extrema (Max / Min)"),
            )
            .changed()
            {
                self.mutate_chart_at(ci, "切换极值高亮", |ch| {
                    ch.analytics.highlight_extrema = hi_ext;
                    true
                });
            }
            let mut growth = snap.analytics.show_growth_badge;
            if ui_kit::checkbox(
                ui,
                &mut growth,
                pick("右上角首末增幅徽章 (▲/▼%)", "Growth badge (▲/▼%)"),
            )
            .changed()
            {
                self.mutate_chart_at(ci, "切换增幅徽章", |ch| {
                    ch.analytics.show_growth_badge = growth;
                    true
                });
            }
            let mut sum_bar = snap.analytics.show_summary_bar;
            if ui_kit::checkbox(
                ui,
                &mut sum_bar,
                pick("底部实时统计摘要条", "Live summary bar"),
            )
            .changed()
            {
                self.mutate_chart_at(ci, "切换统计摘要条", |ch| {
                    ch.analytics.show_summary_bar = sum_bar;
                    true
                });
            }

            // 直方图专属设置
            if snap.kind == ChartKind::Histogram {
                let mut pareto = snap.analytics.show_pareto_line;
                if ui_kit::checkbox(
                    ui,
                    &mut pareto,
                    pick("叠加帕累托累积百分比折线", "Overlay Pareto cumulative line"),
                )
                .changed()
                {
                    self.mutate_chart_at(ci, "切换帕累托线", |ch| {
                        ch.analytics.show_pareto_line = pareto;
                        true
                    });
                }
                ui.horizontal(|ui| {
                    let mut auto_bins = snap.analytics.hist_bins.is_none();
                    if ui_kit::checkbox(ui, &mut auto_bins, pick("自动分箱", "Auto bins")).changed() {
                        self.mutate_chart_at(ci, "切换直方图分箱", |ch| {
                            ch.analytics.hist_bins = if auto_bins { None } else { Some(8) };
                            true
                        });
                    }
                    if !auto_bins {
                        let mut bins = snap.analytics.hist_bins.unwrap_or(8) as f64;
                        if ui_kit::spin(ui, &mut bins, 2.0, 50.0, 1.0, 64.0) {
                            self.live_edit_chart(ci, "调整直方图分箱数", |ch| {
                                ch.analytics.hist_bins = Some(bins.round() as u32);
                            });
                        }
                    }
                });
            }

            // 瀑布图小计柱标记（仅取前 20 项分类标签，避免深拷贝整张图表数据数组）
            if snap.kind == ChartKind::Waterfall {
                let waterfall_labels: Vec<_> = self
                    .wb
                    .sheet(self.sheet_idx)
                    .charts
                    .get(ci)
                    .and_then(|ch| ch.series.first())
                    .map(|s0| {
                        (0..s0.vals.len().min(20))
                            .map(|i| {
                                let source = s0.source_index(i);
                                let label = s0.cats.get(i).filter(|c| !c.is_empty()).cloned()
                                    .unwrap_or_else(|| format!("#{}", source + 1));
                                let total = !snap.analytics.waterfall_deltas.contains(&source)
                                    && (snap.analytics.waterfall_totals.contains(&source)
                                        || sheetcore::chart_engine::waterfall_auto_total(&label, i, s0.vals.len()));
                                (source, label, total)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !waterfall_labels.is_empty() {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(pick(
                            "瀑布图小计/总计柱（点击切换）",
                            "Waterfall Subtotal / Total Bars (click to toggle)",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                        for &(i, ref lbl, is_tot) in &waterfall_labels {
                            if ui_kit::dialog_chip(ui, is_tot, lbl.as_str(), false, 22.0, "").clicked() {
                                self.mutate_chart_at(ci, "切换瀑布图小计柱", |ch| {
                                    toggle_waterfall_total(ch, i, is_tot)
                                });
                            }
                        }
                    });
                }
            }
        });

        // 2. 回归趋势线（6 种数学拟合 + 预测 + 公式 + R²）与 3. 误差线
        let supports_trendlines = crate::chart_ctx_menu::trendline_capable_kind(snap.kind);
        let supports_error_bars = crate::chart_ctx_menu::error_bars_capable_kind(snap.kind)
            && snap.series.get(self.chart_studio.selected_series)
                .is_some_and(|s| crate::chart_ctx_menu::error_bars_capable_kind(s.effective_kind(snap.kind)));
        if !snap.series.is_empty() && (supports_trendlines || supports_error_bars) {
            let si = self.chart_studio.selected_series.min(snap.series.len() - 1);
            let lbl_w = if en { 64.0_f32 } else { 54.0_f32 };

            if supports_trendlines {
            studio_section_card(ui, |ui| {
                ui_kit::dialog_section_title(ui, pick("趋势线与数学回归", "Trendlines & Regression"));
                let avail = ui.available_width();
                let ser_combo_w = (avail - lbl_w - 6.0).max(110.0);
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("目标系列", "Series"), lbl_w);
                    let cur_ser_lbl = if snap.series[si].name.is_empty() {
                        if en {
                            format!("Series {}", si + 1)
                        } else {
                            format!("系列 {}", si + 1)
                        }
                    } else {
                        snap.series[si].name.clone()
                    };
                    let mut picked_ser = None;
                    ui_kit::combo_box_custom(ui, "studio_tl_ser", &cur_ser_lbl, ser_combo_w, |ui, close| {
                        let opt_w = (ser_combo_w - 12.0).max(100.0);
                        for (i, s) in snap.series.iter().enumerate() {
                            let lbl = if s.name.is_empty() {
                                if en {
                                    format!("Series {}", i + 1)
                                } else {
                                    format!("系列 {}", i + 1)
                                }
                            } else {
                                s.name.clone()
                            };
                            if ui_kit::combo_option_row(ui, &lbl, si == i, opt_w).clicked() {
                                picked_ser = Some(i);
                                *close = true;
                            }
                        }
                    });
                    if let Some(i) = picked_ser {
                        self.chart_studio.selected_series = i;
                    }
                });

                let add_btn_w = if en { 60.0_f32 } else { 58.0_f32 };
                let kind_w = (avail - lbl_w - add_btn_w - 12.0).max(96.0);
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("拟合模型", "Model"), lbl_w);
                    let mut tl_k = self.chart_studio.new_tl_kind.min(5);
                    if ui_kit::combo_box(
                        ui,
                        "studio_tl_kind",
                        &mut tl_k,
                        &[
                            (0usize, pick("线性 OLS", "Linear")),
                            (1, pick("多项式回归", "Polynomial")),
                            (2, pick("指数拟合", "Exponential")),
                            (3, pick("对数拟合", "Logarithmic")),
                            (4, pick("幂函数", "Power")),
                            (5, pick("移动平均", "Moving Average")),
                        ],
                        kind_w,
                    ) {
                        self.chart_studio.new_tl_kind = tl_k;
                    }
                    if ui_kit::compact_button_sized(ui, pick("+ 添加", "+ Add"), Vec2::new(add_btn_w, 24.0))
                        .clicked()
                    {
                        let kind = match self.chart_studio.new_tl_kind {
                            1 => TrendlineKind::Polynomial(self.chart_studio.new_tl_poly_order),
                            2 => TrendlineKind::Exponential,
                            3 => TrendlineKind::Logarithmic,
                            4 => TrendlineKind::Power,
                            5 => TrendlineKind::MovingAverage(self.chart_studio.new_tl_ma_period),
                            _ => TrendlineKind::Linear,
                        };
                        // Keep the previous empty / unparseable-text fallback, but
                        // never turn an infinite forecast into a valid capped one.
                        let forecast = |text: &str| {
                            let value = text.trim().parse::<f64>().unwrap_or(0.0);
                            value.is_finite().then(|| value.clamp(0.0, 100.0))
                        };
                        let (Some(fwd), Some(bwd)) = (
                            forecast(&self.chart_studio.new_tl_forward),
                            forecast(&self.chart_studio.new_tl_backward),
                        ) else {
                            return;
                        };
                        self.mutate_chart_at(ci, "添加趋势线", |ch| {
                            if let Some(s) = ch.series.get_mut(si) {
                                s.trendlines.push(Trendline {
                                    kind,
                                    forward: fwd,
                                    backward: bwd,
                                    show_equation: true,
                                    show_r2: true,
                                    ..Default::default()
                                });
                                return true;
                            }
                            false
                        });
                    }
                });

                if self.chart_studio.new_tl_kind == 1 {
                    ui.horizontal(|ui| {
                        studio_field_label(ui, pick("多项式阶", "Order"), lbl_w);
                        let mut ord = self.chart_studio.new_tl_poly_order as f64;
                        if ui_kit::spin(ui, &mut ord, 2.0, 4.0, 1.0, 72.0) {
                            self.chart_studio.new_tl_poly_order = ord.round() as u8;
                        }
                        ui.label(
                            egui::RichText::new(pick("阶 (2–4)", "deg (2–4)"))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                    });
                } else if self.chart_studio.new_tl_kind == 5 {
                    ui.horizontal(|ui| {
                        studio_field_label(ui, pick("移动周期", "Period"), lbl_w);
                        let mut per = self.chart_studio.new_tl_ma_period as f64;
                        if ui_kit::spin(ui, &mut per, 2.0, 12.0, 1.0, 72.0) {
                            self.chart_studio.new_tl_ma_period = per.round() as u8;
                        }
                        ui.label(
                            egui::RichText::new(pick("期 (2–12)", "pts (2–12)"))
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                    });
                }

                let fc_in_w = ((avail - lbl_w - 78.0) * 0.5).clamp(38.0, 74.0);
                ui.horizontal(|ui| {
                    studio_field_label(ui, pick("预测期数", "Forecast"), lbl_w);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(egui::RichText::new(pick("前推", "Fwd")).size(11.0).color(pal.text_weak));
                    let _ = ui_kit::singleline_edit(ui, &mut self.chart_studio.new_tl_forward, |te| {
                        te.desired_width(fc_in_w)
                    });
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(pick("后推", "Bwd")).size(11.0).color(pal.text_weak));
                    let _ = ui_kit::singleline_edit(ui, &mut self.chart_studio.new_tl_backward, |te| {
                        te.desired_width(fc_in_w)
                    });
                });

                // 已添加趋势线列表
                if !snap.series[si].trendlines.is_empty() {
                    ui.separator();
                    for (ti, tl) in snap.series[si].trendlines.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(trendline_kind_label(tl.kind)).size(11.0));
                            let mut eq = tl.show_equation;
                            if ui_kit::checkbox(ui, &mut eq, pick("公式", "Eq")).changed() {
                                self.mutate_chart_at(ci, "切换趋势线公式", |ch| {
                                    if let Some(t) = ch.series.get_mut(si).and_then(|s| s.trendlines.get_mut(ti))
                                    {
                                        t.show_equation = eq;
                                        return true;
                                    }
                                    false
                                });
                            }
                            let mut r2 = tl.show_r2;
                            if ui_kit::checkbox(ui, &mut r2, "R²").changed() {
                                self.mutate_chart_at(ci, "切换 R² 显示", |ch| {
                                    if let Some(t) = ch.series.get_mut(si).and_then(|s| s.trendlines.get_mut(ti))
                                    {
                                        t.show_r2 = r2;
                                        return true;
                                    }
                                    false
                                });
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui_kit::compact_danger_button(ui, pick("删除", "Delete")).clicked() {
                                    self.mutate_chart_at(ci, "删除趋势线", |ch| {
                                        if let Some(s) = ch.series.get_mut(si)
                                            && ti < s.trendlines.len()
                                        {
                                            s.trendlines.remove(ti);
                                            return true;
                                        }
                                        false
                                    });
                                }
                            });
                        });
                    }
                }
            });
            }

            // 3. 误差线
            if supports_error_bars {
            studio_section_card(ui, |ui| {
                ui_kit::dialog_section_title(ui, pick("误差线（当前系列）", "Error Bars (Current Series)"));
                // Lightweight snapshots deliberately omit raw OOXML. Keep
                // imported custom ranges read-only until a range editor exists.
                if self.wb.sheet(self.sheet_idx).charts.get(ci)
                    .is_some_and(|ch| studio_custom_error_bars(ch, si)) {
                    ui.label(pick("已启用自定义误差线（保留原始范围，只读）",
                        "Custom error bars enabled (original ranges preserved, read-only)"));
                    return;
                }
                let mut eb_on = snap.series[si].error_bars.is_some();
                if ui_kit::checkbox(ui, &mut eb_on, pick("启用误差线", "Enable Error Bars")).changed() {
                    self.mutate_chart_at(ci, "切换误差线", |ch| {
                        if studio_custom_error_bars(ch, si) { return false; }
                        if let Some(s) = ch.series.get_mut(si) {
                            s.error_bars = if eb_on {
                                Some(ErrorBar {
                                    kind: ErrorBarKind::Percent(10.0),
                                    dir: ErrorBarDir::Both,
                                    color: None,
                                })
                            } else {
                                None
                            };
                            return true;
                        }
                        false
                    });
                }
                if let Some(eb) = &snap.series[si].error_bars {
                    let avail = ui.available_width();
                    let ctrl_w = (avail - lbl_w - 6.0).max(110.0);
                    let mut eb_tag: u8 = match eb.kind {
                        ErrorBarKind::Percent(_) => 0,
                        ErrorBarKind::Fixed(_) => 1,
                        ErrorBarKind::StdDev(_) => 2,
                        ErrorBarKind::StdErr => 3,
                    };
                    ui.horizontal(|ui| {
                        studio_field_label(ui, pick("计算方式", "Type"), lbl_w);
                        if ui_kit::combo_box(
                            ui,
                            "studio_eb_kind",
                            &mut eb_tag,
                            &[
                                (0u8, pick("百分比", "Percentage")),
                                (1, pick("固定值", "Fixed Value")),
                                (2, pick("标准差", "Std Dev")),
                                (3, pick("标准误", "Std Error")),
                            ],
                            ctrl_w,
                        ) {
                            let new_kind = match eb_tag {
                                0 => ErrorBarKind::Percent(10.0),
                                1 => ErrorBarKind::Fixed(5.0),
                                2 => ErrorBarKind::StdDev(1.0),
                                _ => ErrorBarKind::StdErr,
                            };
                            self.mutate_chart_at(ci, "修改误差线类型", |ch| {
                                if let Some(e) =
                                    ch.series.get_mut(si).and_then(|s| s.error_bars.as_mut())
                                {
                                    e.kind = new_kind;
                                    return true;
                                }
                                false
                            });
                        }
                    });
                    ui.horizontal(|ui| {
                        studio_field_label(ui, pick("显示方向", "Direction"), lbl_w);
                        for (d, dlbl) in [
                            (ErrorBarDir::Both, pick("双向", "Both")),
                            (ErrorBarDir::Plus, pick("正向", "Plus")),
                            (ErrorBarDir::Minus, pick("负向", "Minus")),
                        ] {
                            if ui_kit::dialog_chip(ui, eb.dir == d, dlbl, false, 22.0, "").clicked() {
                                self.mutate_chart_at(ci, "修改误差线方向", |ch| {
                                    if let Some(e) =
                                        ch.series.get_mut(si).and_then(|s| s.error_bars.as_mut())
                                    {
                                        e.dir = d;
                                        return true;
                                    }
                                    false
                                });
                            }
                        }
                    });
                    match eb.kind {
                        ErrorBarKind::Percent(mut pct) => {
                            ui.horizontal(|ui| {
                                studio_field_label(ui, pick("百分比", "Percent"), lbl_w);
                                if ui_kit::spin(ui, &mut pct, 0.5, 200.0, 1.0, 88.0) {
                                    self.live_edit_chart(ci, "调整误差线数值", |ch| {
                                        if let Some(e) =
                                            ch.series.get_mut(si).and_then(|s| s.error_bars.as_mut())
                                        {
                                            e.kind = ErrorBarKind::Percent(pct);
                                        }
                                    });
                                }
                                ui.label(egui::RichText::new("%").color(pal.text_weak));
                            });
                        }
                        ErrorBarKind::Fixed(mut val) => {
                            ui.horizontal(|ui| {
                                studio_field_label(ui, pick("固定值", "Value"), lbl_w);
                                if ui_kit::spin(ui, &mut val, 0.0, 1e12, 1.0, 96.0) {
                                    self.live_edit_chart(ci, "调整误差线数值", |ch| {
                                        if let Some(e) =
                                            ch.series.get_mut(si).and_then(|s| s.error_bars.as_mut())
                                        {
                                            e.kind = ErrorBarKind::Fixed(val);
                                        }
                                    });
                                }
                            });
                        }
                        ErrorBarKind::StdDev(mut mult) => {
                            ui.horizontal(|ui| {
                                studio_field_label(ui, pick("倍数", "Multiple"), lbl_w);
                                if ui_kit::spin(ui, &mut mult, 0.1, 10.0, 0.5, 88.0) {
                                    self.live_edit_chart(ci, "调整误差线数值", |ch| {
                                        if let Some(e) =
                                            ch.series.get_mut(si).and_then(|s| s.error_bars.as_mut())
                                        {
                                            e.kind = ErrorBarKind::StdDev(mult);
                                        }
                                    });
                                }
                                ui.label(egui::RichText::new("× σ").color(pal.text_weak));
                            });
                        }
                        ErrorBarKind::StdErr => {}
                    }
                }
            });
            }
        }

        // 4. 财务参考线与目标警示带
        if chart_control_capabilities(snap.kind).reference_lines {
            self.draw_reference_line_controls(ui, ci, snap);
        }

        // 5. 矢量导出与管理
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("导出与管理", "Export & Manage"));
            let avail = ui.available_width();
            if ui_kit::primary_action_sized(
                ui,
                pick("导出高清 SVG…", "Export SVG…"),
                Vec2::new(avail, 30.0),
            )
            .clicked()
            {
                *trigger_export_svg = true;
            }
            let half_w = ((avail - 6.0) * 0.5).max(80.0);
            ui.horizontal(|ui| {
                if ui_kit::secondary_button_sized(
                    ui,
                    pick("复制图表", "Duplicate Chart"),
                    Vec2::new(half_w, 28.0),
                )
                .clicked()
                {
                    *trigger_duplicate = true;
                }
                if ui_kit::danger_button_sized(
                    ui,
                    pick("删除图表", "Delete Chart"),
                    false,
                    Vec2::new(half_w, 28.0),
                )
                .clicked()
                {
                    *trigger_delete = true;
                }
            });
        });
    }

    fn draw_reference_line_controls(&mut self, ui: &mut egui::Ui, ci: usize, snap: &Chart) {
        let en = is_en();
        let pal = crate::theme::palette();
        studio_section_card(ui, |ui| {
            ui_kit::dialog_section_title(ui, pick("参考线与目标警示带", "Reference Lines & Target Bands"));
            let avail = ui.available_width();
            let preset_w = ((avail - 6.0) * 0.5).max(88.0);
            let presets = [
                (pick("+ 均值线", "+ Mean"), RefLineMode::Mean, [220, 76, 62]),
                (pick("+ 中位数", "+ Median"), RefLineMode::Median, [14, 165, 233]),
                (pick("+ ±1σ 波动带", "+ ±1σ Band"), RefLineMode::StdDevBand, [59, 130, 246]),
                (pick("+ 最大值线", "+ Max"), RefLineMode::Max, [16, 185, 129]),
            ];
            for pair in presets.chunks(2) {
                ui.horizontal(|ui| {
                    for (lbl, mode, col) in pair {
                        if ui_kit::compact_button_sized(ui, lbl, Vec2::new(preset_w, 26.0)).clicked() {
                            let clean_lbl = lbl.trim_start_matches("+ ").to_string();
                            let mode = mode.clone();
                            let col = *col;
                            self.mutate_chart_at(ci, "添加参考线", |ch| {
                                ch.ref_lines.push(ReferenceLine {
                                    label: clean_lbl,
                                    axis: RefLineAxis::YPrimary,
                                    mode,
                                    color: col,
                                    dash: LineDash::Dash,
                                });
                                true
                            });
                        }
                    }
                });
            }

            ui.separator();
            let ref_lbl_w = if en { 42.0_f32 } else { 32.0_f32 };
            let act_w = if en { 82.0_f32 } else { 72.0_f32 };

            ui.horizontal(|ui| {
                studio_field_label(ui, pick("名称", "Name"), ref_lbl_w);
                let name_w = (avail - ref_lbl_w - 28.0 - 12.0).max(80.0);
                let _ = ui_kit::singleline_input(
                    ui,
                    &mut self.chart_studio.new_ref_label,
                    name_w,
                    pick("名称", "Label"),
                );
                ui_kit::color_swatch_picker(
                    ui,
                    ("chart_new_ref_color", ci),
                    &mut self.chart_studio.new_ref_color,
                    pick("目标线颜色", "Reference Line Color"),
                );
            });

            ui.horizontal(|ui| {
                studio_field_label(ui, pick("数值", "Value"), ref_lbl_w);
                let val_w = (avail - ref_lbl_w - act_w - 12.0).max(60.0);
                let _ = ui_kit::singleline_input(
                    ui,
                    &mut self.chart_studio.new_ref_val,
                    val_w,
                    pick("目标值", "Value"),
                );
                if ui_kit::compact_button_sized(ui, pick("+ 常量线", "+ Constant"), Vec2::new(act_w, 24.0))
                    .clicked()
                    && let Ok(v) = self.chart_studio.new_ref_val.trim().parse::<f64>()
                    && v.is_finite()
                {
                    let lbl = self.chart_studio.new_ref_label.clone();
                    let col = self.chart_studio.new_ref_color;
                    self.mutate_chart_at(ci, "添加目标线", |ch| {
                        ch.ref_lines.push(ReferenceLine {
                            label: lbl,
                            axis: RefLineAxis::YPrimary,
                            mode: RefLineMode::Fixed(v),
                            color: col,
                            dash: LineDash::Dash,
                        });
                        true
                    });
                }
            });

            ui.horizontal(|ui| {
                studio_field_label(ui, pick("区间", "Range"), ref_lbl_w);
                let bound_w = ((avail - ref_lbl_w - act_w - 34.0) * 0.5).max(36.0);
                let _ = ui_kit::singleline_edit(ui, &mut self.chart_studio.new_ref_low, |te| {
                    te.desired_width(bound_w)
                });
                ui.label(egui::RichText::new("~").color(pal.text_weak));
                let _ = ui_kit::singleline_edit(ui, &mut self.chart_studio.new_ref_high, |te| {
                    te.desired_width(bound_w)
                });
                if ui_kit::compact_button_sized(ui, pick("+ 警示带", "+ Band"), Vec2::new(act_w, 24.0))
                    .clicked()
                    && let (Ok(lo), Ok(hi)) = (
                        self.chart_studio.new_ref_low.trim().parse::<f64>(),
                        self.chart_studio.new_ref_high.trim().parse::<f64>(),
                    )
                    && lo.is_finite()
                    && hi.is_finite()
                {
                    let lbl = if self.chart_studio.new_ref_label.is_empty() {
                        pick("目标带", "Target Band").into()
                    } else {
                        self.chart_studio.new_ref_label.clone()
                    };
                    let col = self.chart_studio.new_ref_color;
                    self.mutate_chart_at(ci, "添加目标警示带", |ch| {
                        ch.ref_lines.push(ReferenceLine {
                            label: lbl,
                            axis: RefLineAxis::YPrimary,
                            mode: RefLineMode::Band {
                                low: lo.min(hi),
                                high: lo.max(hi),
                            },
                            color: col,
                            dash: LineDash::Solid,
                        });
                        true
                    });
                }
            });

            if !snap.ref_lines.is_empty() {
                ui.separator();
                for (ri, rl) in snap.ref_lines.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 4.0, rgb(rl.color));
                        ui.label(
                            egui::RichText::new(format!("{} ({})", rl.label, ref_line_mode_label(&rl.mode)))
                                .size(11.0),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::compact_danger_button(ui, pick("删除", "Delete")).clicked() {
                                self.mutate_chart_at(ci, "删除参考线", |ch| {
                                    if ri < ch.ref_lines.len() {
                                        ch.ref_lines.remove(ri);
                                        return true;
                                    }
                                    false
                                });
                            }
                        });
                    });
                }
            }
        });
    }

    // =========================================================================
    // 3. 双击标题快速重命名弹窗
    // =========================================================================
    pub(crate) fn draw_chart_inline_title_modal(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.chart_studio.inline_title_modal.take() else {
            return;
        };
        let ci = draft.index;
        let (title, subtitle) = &mut draft.value;
        if ci >= self.wb.sheet(self.sheet_idx).charts.len() {
            return;
        }
        let en = is_en();
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let pal = crate::theme::palette();
        ui_kit::window(
            ctx,
            pick("编辑图表标题", "Edit Chart Title"),
            if en { 380.0_f32 } else { 360.0_f32 },
        )
            .collapsible(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::Grid::new("chart_inline_title_grid")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(pick("主标题", "Chart Title"));
                            let r1 = ui_kit::singleline_edit(ui, title, |te| {
                                te.desired_width(240.0)
                            });
                            ui_kit::autofocus(ui, &r1);
                            if ui_kit::text_edit_enter_submitted(ui, &r1) {
                                save = true;
                            }
                            ui.end_row();
                            ui.label(pick("副标题", "Subtitle"));
                            let r2 = ui_kit::singleline_edit(ui, subtitle, |te| {
                                te.desired_width(240.0)
                            });
                            if ui_kit::text_edit_enter_submitted(ui, &r2) {
                                save = true;
                            }
                            ui.end_row();
                        });
                });
                let (ok_clicked, cancel_clicked) =
                    ui_kit::footer_ok_cancel(ui, pick("确定", "OK"), true, pick("取消", "Cancel"));
                if ok_clicked {
                    save = true;
                }
                if cancel_clicked {
                    cancel = true;
                }
            });
        if save {
            use crate::confirmation::merge_draft_field;
            let live = &self.wb.sheet(self.sheet_idx).charts[ci];
            let mut next = (live.title.clone(), live.subtitle.clone());
            if !merge_draft_field(&draft.baseline.0, title, &mut next.0)
                || !merge_draft_field(&draft.baseline.1, subtitle, &mut next.1)
            {
                self.set_status_warn(pick(
                    "标题已变更，已保留草稿。请取消后重开并核对。",
                    "The title changed. Your draft was kept. Cancel and reopen to review.",
                ));
                self.chart_studio.inline_title_modal = Some(draft);
            } else if next.0 != live.title || next.1 != live.subtitle {
                self.mutate_chart_at(ci, "修改图表标题", |ch| {
                    (ch.title, ch.subtitle) = next;
                    true
                });
            }
        } else if !cancel && open {
            self.chart_studio.inline_title_modal = Some(draft);
        }
    }

    // =========================================================================
    // 3b. 图表右侧悬浮快捷面板（图表元素 / 图表样式 / 图表筛选器）
    // =========================================================================

    pub(crate) fn open_or_toggle_chart_popover(
        &mut self,
        ci: usize,
        kind: chart_view::ChartSidePopoverKind,
        anchor_rect: Option<Rect>,
    ) -> bool {
        if let Some(cur) = self.chart_studio.active_popover.as_ref()
            && cur.chart_idx == ci
            && cur.kind() == kind
        {
            self.chart_studio.active_popover = None;
            return false;
        }
        let Some(ch) = self.wb.sheet(self.sheet_idx).charts.get(ci).cloned() else {
            return false;
        };
        if let Some(reason) = self.chart_content_readonly_reason(ci) {
            self.set_status_warn(reason);
            return false;
        }
        let action_label = match kind {
            chart_view::ChartSidePopoverKind::Elements => "设置图表元素",
            chart_view::ChartSidePopoverKind::Styles => "设置图表样式",
            chart_view::ChartSidePopoverKind::Filter => "筛选图表数据",
        };
        if !self.chart_edit_allowed(ci, action_label) {
            return false;
        }
        self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        let body = match kind {
            chart_view::ChartSidePopoverKind::Elements => ChartPopoverBody::Elements,
            chart_view::ChartSidePopoverKind::Styles => ChartPopoverBody::Styles,
            chart_view::ChartSidePopoverKind::Filter => {
                ChartPopoverBody::Filter(ChartFilterDraft::from_chart(&ch))
            }
        };
        let resolved_anchor = anchor_rect
            .or(self.chart_studio.last_side_bar_rect)
            .or(self.chart_studio.last_selected_chart_rect)
            .unwrap_or_else(|| Rect::from_min_size(Pos2::new(140.0, 120.0), Vec2::new(28.0, 124.0)));
        self.chart_studio.active_popover = Some(Box::new(ChartPopoverState {
            chart_idx: ci,
            chart_uid: ch.uid.raw(),
            anchor_rect: resolved_anchor,
            opened_pass: self.chart_studio.last_ui_pass,
            body,
        }));
        true
    }

    pub(crate) fn open_chart_filter_for_selected(&mut self, ctx: &egui::Context) {
        self.chart_studio.last_ui_pass = ctx.cumulative_pass_nr();
        if let Some(ci) = self.interaction.selected_chart() {
            self.open_or_toggle_chart_popover(ci, chart_view::ChartSidePopoverKind::Filter, None);
        }
    }

    /// 按草稿提交图表筛选（系列显隐、隐藏类别下标、名称模式），无变化时严格空操作。
    pub(crate) fn apply_chart_filter_draft(&mut self, ci: usize, draft: &ChartFilterDraft) -> bool {
        let collab_async = self.net.is_some() && !self.doc.collab.room_lost;
        let gen_before = self.doc_gen;
        let ok = self.mutate_chart_at(ci, "筛选图表数据", |ch| {
            if !draft.differs_from(ch) {
                return false;
            }
            for (i, s) in ch.series.iter_mut().enumerate() {
                if let Some(&checked) = draft.series_checked.get(i) {
                    s.hidden = !checked;
                }
            }
            let cat_count = ch.category_count();
            ch.hidden_categories = draft
                .hidden_categories
                .iter()
                .copied()
                .filter(|&i| i < cat_count)
                .collect();
            ch.normalize_filters();
            ch.series_name_mode = draft.series_name_mode;
            ch.cat_name_mode = draft.cat_name_mode;
            true
        });
        if ok {
            if !collab_async && self.doc_gen != gen_before {
                self.status = pick("已应用图表筛选（Ctrl+Z 可撤销）", "Chart filter applied (Ctrl+Z to undo)").into();
            } else {
                self.status = pick("正在同步图表筛选…", "Syncing chart filter...").into();
            }
        }
        ok
    }

    /// 一键清除指定图表的全部筛选（恢复所有系列、类别与自动名称模式），无筛选时严格空操作。
    pub(crate) fn clear_chart_filter_at(&mut self, ci: usize) -> bool {
        let collab_async = self.net.is_some() && !self.doc.collab.room_lost;
        let gen_before = self.doc_gen;
        let ok = self.mutate_chart_at(ci, "清除图表筛选", |ch| {
            if !ch.has_any_filter() {
                return false;
            }
            for s in &mut ch.series {
                s.hidden = false;
            }
            ch.hidden_categories.clear();
            ch.series_name_mode = ChartNameSource::Auto;
            ch.cat_name_mode = ChartNameSource::Auto;
            true
        });
        if ok {
            if !collab_async && self.doc_gen != gen_before {
                if let Some(pop) = self.chart_studio.active_popover.as_mut()
                    && pop.chart_idx == ci
                    && let ChartPopoverBody::Filter(draft) = &mut pop.body
                    && let Some(ch) = self.wb.sheet(self.sheet_idx).charts.get(ci)
                {
                    let tab = draft.tab;
                    *draft = ChartFilterDraft::from_chart(ch);
                    draft.tab = tab;
                }
                self.status = pick("已清除图表筛选", "Chart filter cleared").into();
            } else {
                // Keep popover draft untouched until Host confirms the CanvasObjects transaction
                // (reconcile_canvas_ui_after_remote_mutation rebuilds draft from confirmed chart).
                self.status = pick("正在同步清除图表筛选…", "Syncing chart filter clear...").into();
            }
        }
        ok
    }

    pub(crate) fn draw_chart_popover(&mut self, ctx: &egui::Context) {
        let Some(mut st) = self.chart_studio.active_popover.take() else {
            return;
        };
        let sh_charts = &self.wb.sheet(self.sheet_idx).charts;
        let Some(ch_live) = sh_charts.get(st.chart_idx) else {
            return;
        };
        if ch_live.uid.raw() != st.chart_uid || self.interaction.selected_chart() != Some(st.chart_idx) {
            return;
        }
        let ch_snap = ch_live.clone();
        let ci = st.chart_idx;
        let en = is_en();
        let pal = crate::theme::palette();
        let date_sys = self.wb.date_system;

        // 实时跟踪右侧竖排浮钮条位置，滚动表格后浮窗仍紧贴浮钮
        if let Some(sr) = self.chart_studio.last_side_bar_rect {
            st.anchor_rect = sr;
        }

        let bounds = ctx.screen_rect().shrink(6.0);
        let pop_w = match st.body {
            ChartPopoverBody::Filter(_) => if en { 286.0_f32 } else { 268.0_f32 },
            ChartPopoverBody::Styles => if en { 296.0_f32 } else { 280.0_f32 },
            ChartPopoverBody::Elements => if en { 236.0_f32 } else { 216.0_f32 },
        }
        .min((bounds.width() - 8.0).max(180.0));
        let list_h = (bounds.height() - 160.0).clamp(180.0, 304.0);
        let est_h = match st.body {
            ChartPopoverBody::Filter(_) => (list_h + 116.0).min(bounds.height()),
            ChartPopoverBody::Styles => 296.0_f32,
            ChartPopoverBody::Elements => 264.0_f32,
        }
        .min((bounds.height() - 8.0).max(160.0));

        let right_x = st.anchor_rect.right() + 6.0;
        let pop_x = if right_x + pop_w <= bounds.right() {
            right_x
        } else {
            let left_anchor = self
                .chart_studio
                .last_selected_chart_rect
                .map_or(st.anchor_rect.left(), |cr| cr.left().min(st.anchor_rect.left()));
            let left_x = left_anchor - 6.0 - pop_w;
            if left_x >= bounds.left() {
                left_x
            } else {
                (bounds.right() - pop_w).max(bounds.left())
            }
        };
        let pop_y = st
            .anchor_rect
            .top()
            .clamp(bounds.top(), (bounds.bottom() - est_h).max(bounds.top()));

        let search_id = egui::Id::new(("chart_filter_search", st.chart_uid));
        let mut close_popover = false;
        let mut apply_filter = false;
        let mut open_studio_tab: Option<ChartStudioTab> = None;
        let mut open_title_editor = false;
        let mut elem_toggle: Option<u8> = None;
        let mut elem_legend_pos: Option<&'static str> = None;
        let mut style_theme: Option<ChartThemeId> = None;
        let mut style_toggle: Option<u8> = None;

        let area_resp = egui::Area::new(egui::Id::new("chart_side_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(pop_x, pop_y))
            .constrain_to(bounds)
            .interactable(true)
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_width(pop_w);
                        match &mut st.body {
                            ChartPopoverBody::Filter(draft) => {
                                draft.normalize_for_chart(&ch_snap);
                                draw_chart_filter_popover_body(
                                    ui,
                                    &ch_snap,
                                    st.chart_uid,
                                    search_id,
                                    date_sys,
                                    list_h,
                                    draft,
                                    &mut apply_filter,
                                    &mut open_studio_tab,
                                );
                            }
                            ChartPopoverBody::Elements => {
                                draw_chart_elements_popover_body(
                                    ui,
                                    &ch_snap,
                                    pal,
                                    &mut elem_toggle,
                                    &mut elem_legend_pos,
                                    &mut open_title_editor,
                                    &mut open_studio_tab,
                                );
                            }
                            ChartPopoverBody::Styles => {
                                draw_chart_styles_popover_body(
                                    ui,
                                    &ch_snap,
                                    pal,
                                    &mut style_theme,
                                    &mut style_toggle,
                                    &mut open_studio_tab,
                                );
                            }
                        }
                    });
            });

        let popup_rect = area_resp.response.rect;
        let search_busy = ui_kit::text_edit_ime_busy(ctx, search_id)
            || ui_kit::text_edit_context_menu_open(ctx, search_id);
        if !search_busy
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            close_popover = true;
        }
        let same_pass = ctx.cumulative_pass_nr() == st.opened_pass;
        if !same_pass
            && !search_busy
            && ctx.input(|i| {
                i.pointer.primary_pressed()
                    && i.pointer.interact_pos().is_some_and(|p| {
                        !popup_rect.contains(p)
                            && !self
                                .chart_studio
                                .last_side_bar_rect
                                .is_some_and(|sr| sr.contains(p))
                    })
            })
        {
            close_popover = true;
        }

        if apply_filter
            && let ChartPopoverBody::Filter(draft) = &mut st.body
        {
            self.apply_chart_filter_draft(ci, draft);
        }

        if let Some(op) = elem_toggle {
            match op {
                1 => {
                    // 切换图表标题
                    let had_title = !ch_snap.title.is_empty();
                    let default_title = pick("图表标题", "Chart Title").to_owned();
                    self.mutate_chart_at(ci, "切换图表标题", |ch| {
                        if had_title {
                            ch.title.clear();
                        } else {
                            ch.title = default_title;
                        }
                        true
                    });
                }
                2 => {
                    // 切换坐标轴显隐
                    let any_visible = !ch_snap.x_axis.hidden || !ch_snap.y_axis.hidden;
                    self.mutate_chart_at(ci, "切换坐标轴", |ch| {
                        ch.x_axis.hidden = any_visible;
                        ch.y_axis.hidden = any_visible;
                        true
                    });
                }
                3 => {
                    // 切换主要网格线
                    let next = !ch_snap.y_axis.show_major_grid;
                    self.mutate_chart_at(ci, "切换主要网格线", |ch| {
                        ch.y_axis.show_major_grid = next;
                        true
                    });
                }
                4 => self.toggle_selected_chart_labels(),
                5 => {
                    // 切换图例
                    let next = !ch_snap.legend;
                    self.mutate_chart_at(ci, "切换图表图例", |ch| {
                        ch.legend = next;
                        if next && ch.legend_pos.is_empty() {
                            ch.legend_pos = "r".into();
                        }
                        true
                    });
                }
                6 => self.toggle_selected_chart_trendline(),
                7 => {
                    // 切换极值标注
                    let next = !ch_snap.analytics.highlight_extrema;
                    self.mutate_chart_at(ci, "切换极值标注", |ch| {
                        ch.analytics.highlight_extrema = next;
                        true
                    });
                }
                _ => {}
            }
        }
        if let Some(pos_code) = elem_legend_pos {
            self.mutate_chart_at(ci, "调整图例位置", |ch| {
                if ch.legend_pos == pos_code && ch.legend {
                    return false;
                }
                ch.legend = true;
                ch.legend_pos = pos_code.to_owned();
                true
            });
        }
        if let Some(tid) = style_theme {
            self.mutate_chart_at(ci, "切换图表主题", |ch| {
                if ch.style.theme == tid {
                    return false;
                }
                ch.style.theme = tid;
                true
            });
        }
        if let Some(op) = style_toggle {
            match op {
                1 => {
                    let next = !ch_snap.style.show_card_shadow;
                    self.mutate_chart_at(ci, "切换卡片投影", |ch| {
                        ch.style.show_card_shadow = next;
                        true
                    });
                }
                2 => {
                    let next = !ch_snap.style.transparent_bg;
                    self.mutate_chart_at(ci, "切换透明背景", |ch| {
                        ch.style.transparent_bg = next;
                        true
                    });
                }
                3 => {
                    let next = !ch_snap.style.rounded_bars;
                    self.mutate_chart_at(ci, "切换柱体圆角", |ch| {
                        ch.style.rounded_bars = next;
                        true
                    });
                }
                _ => {}
            }
        }

        if open_title_editor {
            self.chart_studio.inline_title_modal =
                Some(crate::canvas_objects::ObjectDraft::new(ci, (ch_snap.title.clone(), ch_snap.subtitle.clone())));
            return;
        }
        if let Some(tab) = open_studio_tab {
            self.chart_studio.active_tab = tab;
            self.open_chart_studio_for_selected();
            return;
        }
        if !close_popover {
            self.chart_studio.active_popover = Some(st);
        }
    }

    // =========================================================================
    // 4. 升级版全内存可撤销图表管理器（支持 22 种图型与 SVG 导出）
    // =========================================================================
    pub(crate) fn draw_modern_chart_manager(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.chart_mgr {
            return;
        }
        let en = is_en();
        let mut open = true;
        let mut open_wizard = false;
        let mut del: Option<usize> = None;
        let mut dup: Option<usize> = None;
        let mut svg: Option<usize> = None;
        let mut open_studio: Option<usize> = None;
        let mut retype: Option<(usize, ChartKind)> = None;
        let charts: Vec<ChartManagerRow> = self
            .wb
            .sheet(self.sheet_idx)
            .charts
            .iter()
            .map(|ch| ChartManagerRow {
                kind: ch.kind,
                title: ch.title.clone(),
                series_len: ch.series.len(),
                anchor: ch.anchor,
                placement: ch.placement,
                is_chartex: ch.is_chartex,
            })
            .collect();
        let mgr_w = if en { 640.0_f32 } else { 560.0_f32 };
        ui_kit::window(ctx, pick("图表管理", "Chart Manager"), mgr_w)
            .collapsible(false)
            .resizable(true)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(if en {
                        format!("{} chart(s) on this worksheet", charts.len())
                    } else {
                        format!("当前工作表共有 {} 张图表", charts.len())
                    });
                    if !charts.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::primary_button(ui, pick("+ 新建智能图表", "+ Smart Chart")).clicked() {
                                open_wizard = true;
                            }
                        });
                    }
                });
                ui.separator();
                let pal = crate::theme::palette();
                if charts.is_empty() {
                    if ui_kit::state_view_with_action(
                        ui,
                        ui_kit::StateKind::Empty,
                        crate::ui_icons::Icon::Chart,
                        pick("当前工作表暂无图表", "No Charts Yet"),
                        pick(
                            "选中数据区域后，点击下方按钮一键创建智能图表。",
                            "Select a data range and click below to create a Smart Chart.",
                        ),
                        Some(pick("+ 新建智能图表", "+ Smart Chart")),
                    ) {
                        open_wizard = true;
                    }
                } else {
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("chart_mgr_list")
                        .max_height(320.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for (i, ch) in charts.iter().enumerate() {
                                if i > 0 {
                                    ui.separator();
                                }
                                ui.horizontal(|ui| {
                                    let title = if ch.title.is_empty() {
                                        chart_kind_label(ch.kind)
                                    } else {
                                        ch.title.as_str()
                                    };
                                    let loc_desc = match ch.placement {
                                        ChartPlacement::FreeSize {
                                            width_emu,
                                            height_emu,
                                            ..
                                        } => match self.chart_studio.size_unit {
                                            ChartSizeUnit::Cm => format!(
                                                "{} · {:.1}×{:.1} cm",
                                                cell_name(ch.anchor.0, ch.anchor.1),
                                                ChartPlacement::emu_to_cm(width_emu),
                                                ChartPlacement::emu_to_cm(height_emu)
                                            ),
                                            ChartSizeUnit::Px => format!(
                                                "{} · {:.0}×{:.0} px",
                                                cell_name(ch.anchor.0, ch.anchor.1),
                                                ChartPlacement::emu_to_px(width_emu),
                                                ChartPlacement::emu_to_px(height_emu)
                                            ),
                                        },
                                        ChartPlacement::CellFit => format!(
                                            "{}-{}",
                                            cell_name(ch.anchor.0, ch.anchor.1),
                                            cell_name(ch.anchor.2, ch.anchor.3)
                                        ),
                                    };
                                    let details = if en {
                                        format!("{} series · {loc_desc}", ch.series_len)
                                    } else {
                                        format!("{}系列 · {loc_desc}", ch.series_len)
                                    };
                                    // 工作簿中的长标题可悬停查看全文，始终给位置和操作留出空间。
                                    let width = ui.available_width() - ui.spacing().item_spacing.x;
                                    let details_w = (width * 0.45).min(190.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(width - details_w, 22.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(egui::Label::new(
                                                egui::RichText::new(format!("{}. {title}", i + 1))
                                                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                                                    .color(pal.text),
                                            ).truncate());
                                        },
                                    );
                                    ui.add(egui::Label::new(
                                        egui::RichText::new(details).size(11.0).color(pal.text_weak),
                                    ).truncate());
                                });
                                ui.scope(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
                                        |ui| {
                                            if ui_kit::compact_danger_button(
                                                ui,
                                                pick("删除", "Delete"),
                                            )
                                            .clicked()
                                            {
                                                del = Some(i);
                                            }
                                            if !matches!(ch.kind, ChartKind::Unknown)
                                                && !ch.is_chartex
                                            {
                                                if ui_kit::compact_button(
                                                    ui,
                                                    pick("复制", "Duplicate"),
                                                )
                                                .clicked()
                                                {
                                                    dup = Some(i);
                                                }
                                                if ui_kit::compact_button(ui, "SVG").clicked() {
                                                    svg = Some(i);
                                                }
                                                if ui_kit::compact_button(
                                                    ui,
                                                    pick("设计器", "Design"),
                                                )
                                                .clicked()
                                                {
                                                    open_studio = Some(i);
                                                }
                                                let combo_w = if en { 146.0_f32 } else { 116.0_f32 };
                                                let opt_w = if en { 138.0_f32 } else { 108.0_f32 };
                                                ui_kit::combo_box_custom(
                                                    ui,
                                                    ("mgr_ret", i),
                                                    chart_kind_label(ch.kind),
                                                    combo_w,
                                                    |ui, close| {
                                                        for &k in ChartKind::all_creatable() {
                                                            if ui_kit::combo_option_row(
                                                                ui,
                                                                chart_kind_label(k),
                                                                ch.kind == k,
                                                                opt_w,
                                                            )
                                                            .clicked()
                                                            {
                                                                retype = Some((i, k));
                                                                *close = true;
                                                            }
                                                        }
                                                    },
                                                );
                                            } else if ch.is_chartex {
                                                if ui_kit::compact_button(
                                                    ui,
                                                    pick("复制为可编辑", "Duplicate Editable"),
                                                )
                                                .clicked()
                                                {
                                                    dup = Some(i);
                                                }
                                                if ui_kit::compact_button(ui, "SVG").clicked() {
                                                    svg = Some(i);
                                                }
                                                ui.label(pick("只读扩展图", "Read-only ChartEx"));
                                            } else {
                                                ui.label(pick("保留原图", "Preserved"));
                                            }
                                        },
                                    );
                                });
                            }
                        });
                });
                }
            });
        if let Some((i, k)) = retype
            && self.mutate_chart_at(i, "切换图表类型", |ch| {
                set_chart_kind(ch, k);
                if k == ChartKind::Doughnut {
                    ch.analytics.show_center_kpi = true;
                }
                if matches!(
                    k,
                    ChartKind::Waterfall
                        | ChartKind::Funnel
                        | ChartKind::Treemap
                        | ChartKind::Pie
                        | ChartKind::Doughnut
                ) && !chart_has_visible_data_labels(ch)
                {
                    enable_default_data_labels(ch);
                }
                true
            })
        {
            self.status = if en {
                format!("Changed chart type to {}", chart_kind_label(k))
            } else {
                format!("已切换为{}", k.label())
            };
        }
        if open_wizard {
            self.open_chart_create_wizard(None);
            open = false;
            if self.chart_studio.wizard.is_some() {
                ctx.request_discard("chart_mgr_open_wizard");
            } else if !self.status.is_empty() {
                crate::frame_pipeline::push_floating_toast(
                    ctx,
                    self.status.clone(),
                    ui_kit::ToastLevel::Warn,
                    3.0,
                );
            }
        }
        if let Some(i) = open_studio {
            self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(i));
            self.open_chart_studio_for_selected();
            open = false;
        }
        if let Some(i) = svg {
            self.export_chart_svg_dialog(i);
        }
        if let Some(i) = dup {
            self.duplicate_chart_at(i);
        }
        if let Some(i) = del {
            self.delete_chart_at(i);
        }
        if !open {
            self.dialogs.collab_chart_app.chart_mgr = false;
        }
    }
}

fn draw_disclosure_header(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    title: &str,
    count_badge: Option<&str>,
    expanded: bool,
    row_h: f32,
) -> bool {
    let pal = crate::theme::palette();
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(80.0), row_h),
        Sense::hover(),
    );
    let resp = ui.interact(rect, ui.id().with(id_salt), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(rect, 3.0, pal.hover);
    }
    let p = ui.painter();
    let cx = rect.left() + 8.0;
    let cy = rect.center().y;
    let tri = if expanded {
        vec![
            Pos2::new(cx - 3.5, cy - 2.0),
            Pos2::new(cx + 3.5, cy - 2.0),
            Pos2::new(cx, cy + 2.5),
        ]
    } else {
        vec![
            Pos2::new(cx - 2.0, cy - 3.5),
            Pos2::new(cx + 2.5, cy),
            Pos2::new(cx - 2.0, cy + 3.5),
        ]
    };
    p.add(egui::Shape::convex_polygon(tri, pal.text_weak, Stroke::NONE));
    p.text(
        Pos2::new(rect.left() + 17.0, cy),
        egui::Align2::LEFT_CENTER,
        title,
        ui_kit::medium_in(ui.ctx(), 12.0),
        pal.text,
    );
    if let Some(badge) = count_badge
        && !badge.is_empty()
    {
        p.text(
            Pos2::new(rect.right() - 6.0, cy),
            egui::Align2::RIGHT_CENTER,
            badge,
            FontId::proportional(11.0),
            pal.accent,
        );
    }
    ui_kit::focus_ring(ui, &resp, rect, 3.0);
    ui_kit::a11y_name(&resp, title, true, Some(expanded));
    resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn draw_chart_filter_popover_body(
    ui: &mut egui::Ui,
    ch: &Chart,
    chart_uid: u64,
    search_id: egui::Id,
    date_sys: sheetcore::model::DateSystem,
    list_h: f32,
    draft: &mut ChartFilterDraft,
    apply_filter: &mut bool,
    open_studio_tab: &mut Option<ChartStudioTab>,
) {
    let en = is_en();
    let pal = crate::theme::palette();

    ui_kit::dialog_tabs(
        ui,
        &mut draft.tab,
        &[pick("数值", "Values"), pick("名称", "Names")],
    );
    ui.add_space(6.0);

    let row_h = 24.0_f32;
    let cat_count = ch.category_count();

    if draft.tab == 0 {
        if ch.series.is_empty() {
            ui.add_space(16.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new(pick("当前图表暂无可筛选数据", "No data available to filter"))
                        .size(12.0)
                        .color(pal.text_weak),
                );
            });
            ui.add_space(16.0);
        } else {
            if cat_count > 12 {
                let avail_w = ui.available_width();
                ui_kit::singleline_edit_with_id(ui, search_id, &mut draft.search_query, |te| {
                    te.desired_width(avail_w)
                        .hint_text(pick("搜索类别…", "Search categories…"))
                });
                ui.add_space(4.0);
            }

            let q = draft.search_query.trim().to_lowercase();
            let matched_cats: Option<Vec<usize>> = if q.is_empty() {
                None
            } else {
                Some(
                    (0..cat_count)
                        .filter(|&k| ch.category_label_at(k, date_sys).to_lowercase().contains(&q))
                        .collect(),
                )
            };

            let ser_count = ch.series.len();
            let ser_vis_count = draft.series_checked.iter().filter(|&&c| c).count();
            let ser_all_checked = ser_count > 0 && ser_vis_count == ser_count;
            let ser_mixed = ser_vis_count > 0 && ser_vis_count < ser_count;
            let ser_badge = (ser_vis_count < ser_count).then(|| format!("{ser_vis_count}/{ser_count}"));

            let view_cat_len = matched_cats.as_ref().map_or(cat_count, Vec::len);
            let hidden_in_view = match &matched_cats {
                None => draft.hidden_categories.iter().filter(|&&i| i < cat_count).count(),
                Some(v) => v.iter().filter(|&&i| draft.is_cat_hidden(i)).count(),
            };
            let cat_all_checked = view_cat_len > 0 && hidden_in_view == 0;
            let cat_mixed = hidden_in_view > 0 && hidden_in_view < view_cat_len;
            let total_hidden_cats = draft.hidden_categories.iter().filter(|&&i| i < cat_count).count();
            let cat_badge = (total_hidden_cats > 0)
                .then(|| format!("{}/{}", cat_count.saturating_sub(total_hidden_cats), cat_count));

            // 统一虚拟化行索引映射：单滚动条同时承载「系列」与「类别」，万级类别保持 O(视口行数) 布局
            let ser_body_rows = if draft.series_expanded { 1 + ser_count } else { 0 };
            let r_ser_end = 1 + ser_body_rows;
            let has_cat_section = cat_count > 0;
            let r_spacer = r_ser_end;
            let r_cat_header = if has_cat_section { r_spacer + 1 } else { r_ser_end };
            let cat_body_rows = if has_cat_section && draft.cats_expanded {
                if view_cat_len > 0 { 1 + view_cat_len } else { 1 }
            } else {
                0
            };
            let total_rows = if has_cat_section {
                r_cat_header + 1 + cat_body_rows
            } else {
                r_ser_end
            };

            let hover_only_ser = Some(ui_kit::ChecklistHoverAction {
                label: pick("仅此项", "Only"),
                tooltip: pick("仅显示此系列", "Show only this series"),
            });
            let hover_only_cat = Some(ui_kit::ChecklistHoverAction {
                label: pick("仅此项", "Only"),
                tooltip: pick("仅显示此类别", "Show only this category"),
            });

            egui::ScrollArea::vertical()
                .id_salt(("chart_filter_values_scroll", chart_uid))
                .max_height(list_h)
                .auto_shrink([false, false])
                .show_rows(ui, row_h, total_rows, |ui, row_range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for row_idx in row_range {
                        if row_idx == 0 {
                            if draw_disclosure_header(
                                ui,
                                ("cf_hdr_ser", chart_uid),
                                pick("系列", "Series"),
                                ser_badge.as_deref(),
                                draft.series_expanded,
                                row_h,
                            ) {
                                draft.series_expanded = !draft.series_expanded;
                            }
                        } else if row_idx < r_ser_end {
                            let local = row_idx - 1;
                            if local == 0 {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.add_space(12.0);
                                    if ui_kit::checklist_row(
                                        ui,
                                        pick("(全选)", "(Select All)"),
                                        ser_all_checked,
                                        ser_mixed,
                                        row_h,
                                    ) {
                                        let next = !ser_all_checked;
                                        for c in &mut draft.series_checked {
                                            *c = next;
                                        }
                                    }
                                });
                            } else {
                                let si = local - 1;
                                if let Some(s) = ch.series.get(si) {
                                    let checked = draft.series_checked.get(si).copied().unwrap_or(true);
                                    let label = if s.name.is_empty() {
                                        if en {
                                            format!("Series {}", si + 1)
                                        } else {
                                            format!("系列 {}", si + 1)
                                        }
                                    } else {
                                        s.name.clone()
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        ui.add_space(12.0);
                                        let (dot_r, _) =
                                            ui.allocate_exact_size(Vec2::new(8.0, row_h), Sense::hover());
                                        let sc = series_rgb(ch, si);
                                        let dot_col = if checked {
                                            Color32::from_rgb(sc[0], sc[1], sc[2])
                                        } else {
                                            Color32::from_rgba_unmultiplied(sc[0], sc[1], sc[2], 96)
                                        };
                                        ui.painter().circle_filled(dot_r.center(), 3.5, dot_col);
                                        let res = ui_kit::checklist_row_with_hover_action(
                                            ui,
                                            ("cf_ser", chart_uid, si),
                                            &label,
                                            None,
                                            checked,
                                            false,
                                            row_h,
                                            hover_only_ser,
                                        );
                                        if res.action_clicked {
                                            for (i, c) in draft.series_checked.iter_mut().enumerate() {
                                                *c = i == si;
                                            }
                                        } else if res.toggled
                                            && let Some(slot) = draft.series_checked.get_mut(si)
                                        {
                                            *slot = !checked;
                                        }
                                    });
                                }
                            }
                        } else if has_cat_section && row_idx == r_spacer {
                            let (r, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width().max(80.0), row_h),
                                Sense::hover(),
                            );
                            let y = r.center().y;
                            ui.painter().line_segment(
                                [Pos2::new(r.left() + 4.0, y), Pos2::new(r.right() - 4.0, y)],
                                Stroke::new(1.0_f32, pal.chrome_separator()),
                            );
                        } else if has_cat_section && row_idx == r_cat_header {
                            if draw_disclosure_header(
                                ui,
                                ("cf_hdr_cat", chart_uid),
                                pick("类别", "Categories"),
                                cat_badge.as_deref(),
                                draft.cats_expanded,
                                row_h,
                            ) {
                                draft.cats_expanded = !draft.cats_expanded;
                            }
                        } else if has_cat_section && row_idx > r_cat_header {
                            let local = row_idx - r_cat_header - 1;
                            if view_cat_len == 0 {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    ui.label(
                                        egui::RichText::new(pick("无匹配类别", "No matching categories"))
                                            .size(11.0)
                                            .color(pal.text_muted),
                                    );
                                });
                            } else if local == 0 {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.add_space(12.0);
                                    if ui_kit::checklist_row(
                                        ui,
                                        pick("(全选)", "(Select All)"),
                                        cat_all_checked,
                                        cat_mixed,
                                        row_h,
                                    ) {
                                        let hide_target = cat_all_checked;
                                        match &matched_cats {
                                            None => {
                                                if hide_target {
                                                    draft.hidden_categories = (0..cat_count).collect();
                                                } else {
                                                    draft.hidden_categories.clear();
                                                }
                                            }
                                            Some(v) => {
                                                for &ci_cat in v {
                                                    draft.set_cat_hidden(ci_cat, hide_target);
                                                }
                                            }
                                        }
                                    }
                                });
                            } else {
                                let pos = local - 1;
                                let cat_idx = match &matched_cats {
                                    None => pos,
                                    Some(v) => v[pos],
                                };
                                let checked = !draft.is_cat_hidden(cat_idx);
                                let raw_lbl = ch.category_label_at(cat_idx, date_sys);
                                let disp_lbl = if raw_lbl.trim().is_empty() {
                                    pick("(空白)", "(Blank)").to_owned()
                                } else {
                                    raw_lbl
                                };
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.add_space(12.0);
                                    let res = ui_kit::checklist_row_with_hover_action(
                                        ui,
                                        ("cf_cat", chart_uid, cat_idx),
                                        &disp_lbl,
                                        None,
                                        checked,
                                        false,
                                        row_h,
                                        hover_only_cat,
                                    );
                                    if res.action_clicked {
                                        draft.hidden_categories =
                                            (0..cat_count).filter(|&k| k != cat_idx).collect();
                                    } else if res.toggled {
                                        draft.set_cat_hidden(cat_idx, checked);
                                    }
                                });
                            }
                        }
                    }
                });
        }
    } else {
        egui::ScrollArea::vertical()
            .id_salt(("chart_filter_names_scroll", chart_uid))
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui_kit::dialog_section_title(ui, pick("系列名称", "Series Names"));
                ui.add_space(2.0);
                ui.radio_value(
                    &mut draft.series_name_mode,
                    ChartNameSource::Auto,
                    pick("自动（使用源数据名称）", "Automatic (from source)"),
                );
                ui.radio_value(
                    &mut draft.series_name_mode,
                    ChartNameSource::None,
                    pick("无（显示为系列 1、2…）", "None (show as Series 1, 2…)"),
                );
                if !ch.series.is_empty() {
                    ui.add_space(4.0);
                    let muted = !draft.series_name_mode.is_auto();
                    for (si, s) in ch.series.iter().take(6).enumerate() {
                        let sname = if s.name.is_empty() {
                            if en {
                                format!("Series {}", si + 1)
                            } else {
                                format!("系列 {}", si + 1)
                            }
                        } else {
                            s.name.clone()
                        };
                        let detail = if s.name_ref.is_empty() {
                            sname
                        } else {
                            format!("{sname}  ({})", s.name_ref)
                        };
                        ui.label(
                            egui::RichText::new(detail)
                                .size(11.0)
                                .color(if muted { pal.text_muted } else { pal.text_weak }),
                        );
                    }
                    if ch.series.len() > 6 {
                        ui.label(
                            egui::RichText::new(if en {
                                format!("… {} series total", ch.series.len())
                            } else {
                                format!("… 共 {} 个系列", ch.series.len())
                            })
                            .size(11.0)
                            .color(pal.text_muted),
                        );
                    }
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                ui_kit::dialog_section_title(ui, pick("类别名称", "Category Names"));
                ui.add_space(2.0);
                ui.radio_value(
                    &mut draft.cat_name_mode,
                    ChartNameSource::Auto,
                    pick("自动（使用源数据类别）", "Automatic (from source)"),
                );
                ui.radio_value(
                    &mut draft.cat_name_mode,
                    ChartNameSource::None,
                    pick("无（显示为序号 1、2…）", "None (show as 1, 2…)"),
                );
                let cat_ref_disp = ch
                    .series
                    .iter()
                    .find_map(|s| (!s.cat_ref.is_empty()).then_some(s.cat_ref.as_str()));
                ui.add_space(4.0);
                let muted_cat = !draft.cat_name_mode.is_auto();
                ui.label(
                    egui::RichText::new(match cat_ref_disp {
                        Some(r) => r.to_owned(),
                        None => pick("（内联类别 / 序号）", "(Inline categories / indices)").to_owned(),
                    })
                    .size(11.0)
                    .color(if muted_cat { pal.text_muted } else { pal.text_weak }),
                );
            });
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(5.0);
    ui.horizontal(|ui| {
        let can_apply = draft.differs_from(ch);
        ui.add_enabled_ui(can_apply, |ui| {
            if ui_kit::compact_primary_button(ui, pick("应用", "Apply")).clicked() {
                *apply_filter = true;
            }
        });
        let has_draft_filter = !draft.hidden_categories.is_empty()
            || draft.series_checked.iter().any(|&c| !c)
            || !draft.series_name_mode.is_auto()
            || !draft.cat_name_mode.is_auto();
        if has_draft_filter && ui_kit::compact_button(ui, pick("重置", "Reset")).clicked() {
            for c in &mut draft.series_checked {
                *c = true;
            }
            draft.hidden_categories.clear();
            draft.series_name_mode = ChartNameSource::Auto;
            draft.cat_name_mode = ChartNameSource::Auto;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui_kit::link_button(ui, pick("选择数据…", "Select Data…")).clicked() {
                *open_studio_tab = Some(ChartStudioTab::Data);
            }
        });
    });
}

fn draw_chart_elements_popover_body(
    ui: &mut egui::Ui,
    ch: &Chart,
    _pal: crate::theme::ThemePalette,
    elem_toggle: &mut Option<u8>,
    elem_legend_pos: &mut Option<&'static str>,
    open_title_editor: &mut bool,
    open_studio_tab: &mut Option<ChartStudioTab>,
) {
    ui_kit::dialog_section_title(ui, pick("图表元素", "Chart Elements"));
    ui.add_space(4.0);

    let caps = chart_label_capabilities(ch);
    let supports_labels = caps.supports_value
        || caps.supports_category
        || caps.supports_series
        || caps.supports_percent;
    let is_cart = ch.kind.is_cartesian();
    let supports_trend = chart_control_capabilities(ch.kind).trendlines;
    let supports_extrema = chart_control_capabilities(ch.kind).extrema;

    ui.horizontal(|ui| {
        let mut has_title = !ch.title.is_empty();
        if ui_kit::checkbox(ui, &mut has_title, pick("图表标题", "Chart Title")).changed() {
            *elem_toggle = Some(1);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui_kit::compact_button(ui, pick("编辑", "Edit")).clicked() {
                *open_title_editor = true;
            }
        });
    });

    if is_cart {
        let mut show_axes = !ch.x_axis.hidden || !ch.y_axis.hidden;
        if ui_kit::checkbox(ui, &mut show_axes, pick("坐标轴", "Axes")).changed() {
            *elem_toggle = Some(2);
        }
        let mut show_grid = ch.y_axis.show_major_grid;
        if ui_kit::checkbox(ui, &mut show_grid, pick("主要网格线", "Major Gridlines")).changed() {
            *elem_toggle = Some(3);
        }
    }

    if supports_labels {
        let mut show_lbl = chart_has_visible_data_labels(ch);
        if ui_kit::checkbox(ui, &mut show_lbl, pick("数据标签", "Data Labels")).changed() {
            *elem_toggle = Some(4);
        }
    }

    if caps.supports_legend {
        let mut show_leg = ch.legend;
        if ui_kit::checkbox(ui, &mut show_leg, pick("图例", "Legend")).changed() {
            *elem_toggle = Some(5);
        }
        if ch.legend {
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                let cur_pos = if ch.legend_pos.is_empty() {
                    "r"
                } else {
                    ch.legend_pos.as_str()
                };
                for (code, lbl) in [
                    ("r", pick("右", "R")),
                    ("b", pick("下", "B")),
                    ("t", pick("上", "T")),
                    ("l", pick("左", "L")),
                ] {
                    if ui_kit::dialog_chip(ui, cur_pos == code, lbl, false, 20.0, "").clicked() {
                        *elem_legend_pos = Some(code);
                    }
                }
            });
        }
    }

    if supports_trend {
        let mut has_tl = ch.series.first().is_some_and(|s| !s.trendlines.is_empty());
        if ui_kit::checkbox(ui, &mut has_tl, pick("首系列趋势线", "First series trendline")).changed() {
            *elem_toggle = Some(6);
        }
    }

    if supports_extrema {
        let mut extrema = ch.analytics.highlight_extrema;
        if ui_kit::checkbox(ui, &mut extrema, pick("极值标注", "Highlight Extrema")).changed() {
            *elem_toggle = Some(7);
        }
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if ui_kit::link_button(ui, pick("更多元素设置…", "More Element Options…")).clicked() {
            *open_studio_tab = Some(ChartStudioTab::Labels);
        }
    });
}

fn draw_chart_styles_popover_body(
    ui: &mut egui::Ui,
    ch: &Chart,
    pal: crate::theme::ThemePalette,
    style_theme: &mut Option<ChartThemeId>,
    style_toggle: &mut Option<u8>,
    open_studio_tab: &mut Option<ChartStudioTab>,
) {
    ui_kit::dialog_section_title(ui, pick("出版配色主题", "Chart Styles"));
    ui.add_space(4.0);
    let swatch_w = ((ui.available_width() - 6.0) * 0.5).clamp(112.0, 148.0);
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
                    Pos2::new(r.min.x + 10.0 + k as f32 * 9.0, r.center().y),
                    3.5,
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
            tjob.wrap = egui::text::TextWrapping::truncate_at_width((r.width() - 50.0).max(20.0));
            let tg = p.layout_job(tjob);
            let elided = tg.elided;
            p.galley(
                Pos2::new(r.min.x + 46.0, r.center().y - tg.size().y * 0.5),
                tg,
                rgb(spec.title_fg),
            );
            ui_kit::focus_ring(ui, &resp, r, 4.0);
            ui_kit::a11y_name(&resp, lbl, true, Some(sel));
            let resp = if elided { resp.on_hover_text(lbl) } else { resp };
            if resp.clicked() && !sel {
                *style_theme = Some(tid);
            }
        }
    });

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    let mut shadow = ch.style.show_card_shadow;
    if ui_kit::checkbox(ui, &mut shadow, pick("卡片柔和投影", "Soft card shadow")).changed() {
        *style_toggle = Some(1);
    }
    let mut trans = ch.style.transparent_bg;
    if ui_kit::checkbox(ui, &mut trans, pick("透明卡片背景", "Transparent background")).changed() {
        *style_toggle = Some(2);
    }
    if matches!(
        ch.kind,
        ChartKind::Column
            | ChartKind::ColumnStacked
            | ChartKind::ColumnStacked100
            | ChartKind::Bar
            | ChartKind::BarStacked
            | ChartKind::BarStacked100
            | ChartKind::Combo
            | ChartKind::Waterfall
    ) {
        let mut rounded = ch.style.rounded_bars;
        if ui_kit::checkbox(ui, &mut rounded, pick("柱体微圆角", "Rounded bar corners")).changed() {
            *style_toggle = Some(3);
        }
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if ui_kit::link_button(ui, pick("更多样式设置…", "More Style Options…")).clicked() {
            *open_studio_tab = Some(ChartStudioTab::Style);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value};

    #[test]
    fn chart_clipboard_does_not_rebind_to_a_same_named_sheet_in_another_document() {
        use crate::test_env::FixtureSheets;
        let env = TestEnv::new("m3-chart-source");
        env.sc("SC_AUTO_SHARE","0");
        for cut in [false,true] {
            for destination in ["Report","Other"] {
                let mut app = SheetApp::new_with_context(&egui::Context::default(),None);
                app.workspace.show_start = false;
                app.workspace.has_open_workbook = true;
                app.app.autosave = false;
                app.doc.collab.auto_share = false;
                app.wb.fixture_sheet_mut(0).name = "Report".into();
                seed_sales_sheet(&mut app);
                app.wb.sheets.push(sheetcore::Sheet::new("Dashboard"));
                let ch = build_smart_chart(app.wb.sheet(0),"Report",(0,0,4,2),"Sales",ChartKind::Column,false,Some(&app.wb.styles),app.wb.date_system);
                let ci = app.insert_chart_in_memory(ch).unwrap();
                let source = app.doc_uid;
                assert!(app.copy_chart_at(ci,cut));
                assert!(app.clipboard.chart_clip_obj.is_some());
                app.open_new_tab_right_of(source);
                assert_ne!(app.doc_uid,source);
                app.wb.fixture_sheet_mut(0).name = destination.into();
                app.wb.fixture_sheet_mut(0).set(1,1,Cell { value:Value::Number(-300.), formula:None });
                assert!(app.paste_chart_clipboard());
                assert!(app.wb.sheet(0).charts.is_empty(),"{}",app.status);
                assert!(!app.undo.can_undo());
                assert!(app.clipboard.chart_clip_obj.is_some());
                app.switch_tab(0);
                assert_eq!(app.doc_uid,source);
                assert_eq!(app.wb.sheet(0).charts.len(),1);
                app.switch_sheet_view(1);
                assert!(app.paste_chart_clipboard());
                assert_eq!(app.wb.sheet(1).charts.len(),1,"{}",app.status);
                assert_eq!(app.wb.sheet(0).charts.len(),usize::from(!cut));
                assert!(app.wb.sheet(1).charts[0].source_range.contains("Report"));
                assert!(app.apply_undo_single(false));
                assert_eq!(app.wb.sheet(0).charts.len(),1);
                assert!(app.wb.sheet(1).charts.is_empty());
            }
        }
    }

    pub(super) fn seed_sales_sheet(app: &mut SheetApp) {
        let sh = app.wb.sheet_mut(0);
        let headers = ["月份", "营收", "利润率"];
        for (c, h) in headers.iter().enumerate() {
            sh.set(
                0,
                c as u32,
                Cell {
                    value: Value::Text((*h).into()),
                    formula: None,
                },
            );
        }
        let rows = [
            ("1月", 12000.0, 0.12),
            ("2月", 15400.0, 0.15),
            ("3月", 18200.0, 0.18),
            ("4月", 21000.0, 0.21),
        ];
        for (i, (m, rev, rate)) in rows.iter().enumerate() {
            let r = (i + 1) as u32;
            sh.set(r, 0, Cell { value: Value::Text((*m).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(*rev), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(*rate), formula: None });
        }
    }

    // A save really removes the last numbered chart from Data, then assigns
    // the now-free part name to a chart owned by a different drawing on Peer.
    fn start_reused_chart_save(path: &std::path::Path) -> (Box<SheetApp>, (String, String)) {
        use crate::{audit_history_tests as h, test_env::FixtureSheets};
        use sheetcore::{Workbook, xlsx};
        let make = |book: &Workbook, sheet: usize, name: &str, top: u32| {
            let sh = book.sheet(sheet);
            let mut chart = build_smart_chart(
                sh, &sh.name, (0, 0, 3, 1), name, ChartKind::Column, false,
                Some(&book.styles), book.date_system,
            );
            chart.title = name.to_owned();
            chart.title_ref.clear();
            chart.anchor = (top, 3, top + 12, 11);
            chart
        };
        let mut seed = Workbook::new_blank();
        seed.sheets.push(sheetcore::Sheet::new("Peer"));
        for (si, scale) in [100., 700.].into_iter().enumerate() {
            let sh = seed.fixture_sheet_mut(si);
            if si == 0 {
                sh.name = "Data".into();
            }
            for (r, month) in ["Month", "Jan", "Feb", "Mar"].into_iter().enumerate() {
                sh.set(r as u32, 0, sheetcore::wps_data::text_cell(month));
                sh.set(r as u32, 1, if r == 0 {
                    sheetcore::wps_data::text_cell("Net")
                } else {
                    h::num(scale * r as f64)
                });
            }
        }
        for (title, top) in [("First", 2), ("Removed", 17)] {
            let ch = make(&seed, 0, title, top);
            seed.fixture_sheet_mut(0).charts.push(ch);
        }
        seed.fixture_sheet_mut(0).charts_dirty = true;
        xlsx::save_atomic(path, &seed).unwrap();
        let mut a = h::open(path, "Test");
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
        assert_eq!(a.wb.sheet(0).charts.len(), 2);
        let victim = &a.wb.sheet(0).charts[1];
        assert_eq!(victim.title, "Removed");
        let old = (victim.drawing.clone(), victim.part.clone());
        a.delete_chart_at(1);
        assert_eq!(a.wb.sheet(0).deleted_charts, [old.clone()]);
        assert!(a.switch_sheet_view(1));
        let replacement = make(&a.wb, 1, "Second", 2);
        assert_eq!(a.insert_chart_in_memory(replacement), Some(0));
        assert!(a.switch_sheet_view(0));
        a.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
        a.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
        a.save(false);
        assert!(a.has_pending_save(), "{}", a.status);
        (a, old)
    }

    #[test]
    fn late_chart_343_title_undo_preserves_the_reused_part_on_another_sheet() {
        use crate::audit_history_tests as h;
        use sheetcore::xlsx;
        let env = TestEnv::new("chart-title-receipt");
        env.sc("SC_AUTO_SHARE", "0");
        for late in [false, true] {
            let path = env.path(&format!("title-{late}.xlsx"));
            let (mut a, old) = start_reused_chart_save(&path);
            // Same entry points as the title field's changed() and lost_focus().
            // Defer polling the real save worker until a live edit is pending.
            let type_title = |a: &mut SheetApp| {
                a.live_edit_chart(0, "修改图表标题", |c| c.title = "Changed".into());
                assert!(a.chart_studio.pending_undo.is_some(), "{}", a.status);
            };
            if late {
                type_title(&mut a);
            }
            h::wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
            assert!(a.wb.sheet(0).deleted_charts.is_empty(), "{}", a.status);
            let peer = &a.wb.sheet(1).charts[0];
            assert_eq!(peer.part, old.1);
            assert_ne!(peer.drawing, old.0);
            let raw = xlsx::read_part(&path, &old.1).unwrap();
            assert_eq!(xlsx::load(&path).unwrap().sheet(1).charts[0].title, "Second");
            if !late {
                type_title(&mut a);
            }
            let depth = a.undo.depth().0;
            a.flush_chart_pending_undo();
            assert_eq!(a.undo.depth().0, depth + 1);
            for redo in [false, true] {
                assert!(a.apply_undo(redo), "{}", a.status);
                let queued = a.wb.sheet(0).deleted_charts.clone();
                h::save(&mut a);
                assert!(!a.wb.dirty, "late={late}, redo={redo}, queued={queued:?}: {}", a.status);
                assert!(xlsx::read_part(&path, &old.1).as_deref() == Some(raw.as_slice()),
                    "late={late}, redo={redo}, queued={queued:?}");
                let disk = xlsx::load(&path).unwrap();
                assert_eq!(disk.sheet(0).charts.len(), 1);
                assert_eq!(disk.sheet(0).charts[0].title, if redo { "Changed" } else { "First" });
                assert_eq!(disk.sheet(1).charts.len(), 1);
                let other = &disk.sheet(1).charts[0];
                assert_eq!(other.title, "Second");
                assert_eq!(other.series[0].vals, [700., 1400., 2100.]);
                assert!(queued.is_empty(), "stale removal: {queued:?}");
            }
        }
    }

    #[test]
    fn late_chart_343_stale_drawing_pair_is_refused_before_an_unrelated_part_is_deleted() {
        use crate::{audit_history_tests as h, test_env::FixtureSheets};
        use sheetcore::xlsx;
        let env = TestEnv::new("chart-reused-owner");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("stale-queue.xlsx");
        let (mut a, old) = start_reused_chart_save(&path);
        h::wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
        assert!(a.wb.sheet(0).deleted_charts.is_empty());
        assert_eq!(a.wb.sheet(1).charts[0].part, old.1);
        assert_ne!(a.wb.sheet(1).charts[0].drawing, old.0);
        let original = std::fs::read(&path).unwrap();
        // Simulate an obsolete entry independently of the corrected UI producer.
        let sh = a.wb.fixture_sheet_mut(0);
        sh.deleted_charts.push(old.clone());
        sh.charts_dirty = true;
        let result = xlsx::save_snapshot_with_receipt(&path, a.wb.clone());
        assert!(std::fs::read(&path).unwrap() == original, "wrong owner changed the package");
        let err = result.err().expect("stale pair must not reach the replacement");
        assert!(format!("{err:#}").contains("chart-delete"), "{err:#}");
        assert_eq!(a.wb.sheet(0).deleted_charts, [old]);
        assert_eq!(xlsx::load(&path).unwrap().sheet(1).charts[0].title, "Second");
    }

    #[test]
    fn detached_extension_chart_blocks_replacement_without_dropping_the_original() {
        use crate::{audit_history_tests as h, test_env::FixtureSheets};
        use sheetcore::xlsx;
        let env = TestEnv::new("chart-deferred-unbound");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("owner.xlsx");
        let (mut a, _) = start_reused_chart_save(&path);
        h::wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
        let original = std::fs::read(&path).unwrap();
        for modern in [true, false] {
            let mut copy = a.wb.clone();
            let sh = copy.fixture_sheet_mut(0);
            let mut restored = sh.charts[0].clone();
            restored.drawing.clear();
            restored.part.clear();
            restored.is_chartex = modern;
            if !modern {
                restored.kind = ChartKind::Unknown;
            }
            restored.content_dirty = true;
            sh.charts.push(restored);
            sh.charts_dirty = true;
            let failure = xlsx::save_snapshot_with_receipt(&path, copy)
                .err().expect("unsupported chart needs its original part");
            assert!(format!("{failure:#}").contains("扩展图表"), "{failure:#}");
            assert!(std::fs::read(&path).unwrap() == original);
        }
        let disk = xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(0).charts[0].title, "First");
        assert_eq!(disk.sheet(1).charts[0].title, "Second");
    }

    // A chart deleted from a saved package and then restored through history
    // can still carry its original, nonempty part name. Exercise the actual
    // delete transaction and adopted save, not an artificially detached chart.
    fn deleted_extension_chart_controls(modern: bool) {
        use crate::audit_history_tests as h;
        use sheetcore::xlsx;
        let env = TestEnv::new("chart-missing-original-part");
        env.sc("SC_AUTO_SHARE", "0");
        env.sc("SC_SAVE_AS", "<cancel>");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/c19/advanced.xlsx");
        for save_delete in [false, true] {
            let path = env.path(&format!("chart-{modern}-{save_delete}.xlsx"));
            std::fs::copy(&fixture, &path).unwrap();
            let (idx, part) = if modern {
                (1usize, "xl/charts/chartEx1.xml")
            } else {
                // Only change the plot tag. Keep both the classic external
                // owner and its companion parts in the original package.
                let part = "xl/charts/chart1.xml";
                sheetcore::patch::rewrite_zip_where(
                    &path,
                    |entry| entry == part,
                    |_, bytes| {
                        let xml = String::from_utf8(bytes).unwrap();
                        assert!(xml.contains("<c:radarChart>"));
                        xml.replace("c:radarChart", "c:futureChart").into_bytes()
                    },
                ).unwrap();
                (0, part)
            };
            let original = xlsx::read_part(&path, part).unwrap();
            let sibling = "xl/charts/chartEx2.xml";
            let other = xlsx::read_part(&path, sibling).unwrap();
            let mut app = h::open(&path, "Test");
            app.workspace.has_open_workbook = true;
            app.workspace.show_start = false;
            app.app.autosave = false;
            app.app.prefs.backup_enabled = false;
            app.app.prefs.autorecover = false;
            app.doc.collab.auto_share = false;
            assert!(app.net.is_none());
            if app.sheet_idx != idx {
                assert!(app.switch_sheet_view(idx));
            }
            let check = |wb: &sheetcore::Workbook| {
                assert_eq!(wb.sheet(idx).charts.len(), 1);
                let c = &wb.sheet(idx).charts[0];
                assert_eq!(c.part, part);
                assert!(!c.drawing.is_empty());
                assert_eq!(c.is_chartex, modern);
                if !modern {
                    assert!(matches!(c.kind, ChartKind::Unknown));
                }
            };
            check(&app.wb);
            let depth = app.undo.depth().0;
            app.delete_chart_at(0);
            assert!(app.wb.sheet(idx).charts.is_empty(), "{}", app.status);
            assert_eq!(app.undo.depth().0, depth + 1);
            if save_delete {
                h::save(&mut app);
                assert!(!app.wb.dirty, "{}", app.status);
                assert!(xlsx::load(&path).unwrap().sheet(idx).charts.is_empty());
                assert!(xlsx::read_part(&path, part).is_none());
                assert_eq!(xlsx::read_part(&path, sibling).as_ref(), Some(&other));
            }
            let before_undo = std::fs::read(&path).unwrap();
            assert!(app.apply_undo(false), "{}", app.status);
            assert_eq!(app.undo.depth().0, depth);
            check(&app.wb);
            assert!(app.wb.sheet(idx).charts_dirty);
            let history = app.undo.depth();
            h::save(&mut app);
            let reopened = xlsx::load(&path).unwrap();
            eprintln!(
                "part={part}, save_delete={save_delete}, dirty={}, disk={}, status={}",
                app.wb.dirty, reopened.sheet(idx).charts.len(), app.status,
            );
            assert_eq!(app.undo.depth(), history);
            assert_eq!(xlsx::read_part(&path, sibling).as_ref(), Some(&other));
            check(&app.wb);
            if save_delete {
                assert!(app.wb.dirty, "a missing extension must not be acknowledged");
                assert!(app.wb.sheet(idx).charts_dirty);
                assert!(std::fs::read(&path).unwrap() == before_undo);
                assert!(reopened.sheet(idx).charts.is_empty());
                assert!(xlsx::read_part(&path, part).is_none());
                // The rejected write must not consume the user's redo.
                assert!(app.apply_undo(true), "{}", app.status);
                assert!(app.wb.sheet(idx).charts.is_empty());
                assert_eq!(app.undo.depth().0, depth + 1);
                h::save(&mut app);
                assert!(!app.wb.dirty, "{}", app.status);
                assert!(xlsx::load(&path).unwrap().sheet(idx).charts.is_empty());
                assert!(xlsx::read_part(&path, part).is_none());
                assert_eq!(xlsx::read_part(&path, sibling).as_ref(), Some(&other));
            } else {
                assert!(!app.wb.dirty, "{}", app.status);
                check(&reopened);
                assert_eq!(xlsx::read_part(&path, part).as_ref(), Some(&original));
            }
        }
    }

    #[test]
    fn chart_ex_undo_after_saved_delete_refuses_a_missing_original_part() {
        deleted_extension_chart_controls(true);
    }

    #[test]
    fn unknown_chart_undo_after_saved_delete_refuses_a_missing_original_part() {
        deleted_extension_chart_controls(false);
    }

    fn assert_saved_chart_replay(cross: bool) {
        use crate::{audit_history_tests as h, test_env::FixtureSheets};
        use sheetcore::{Workbook, xlsx};
        let env = TestEnv::new("chart-two-undo-reuse");
        env.sc("SC_AUTO_SHARE", "0");
        env.sc("SC_SAVE_AS", "<cancel>");
        let chart = |w: &Workbook, si: usize, left: u32, title: &str| {
            let sh = w.sheet(si);
            let mut c = build_smart_chart(
                sh, &sh.name, (0, left, 3, left + 1), title, ChartKind::Column, false,
                Some(&w.styles), w.date_system,
            );
            c.title = title.to_owned();
            c.title_ref.clear();
            c.anchor = (5, 2, 18, 12);
            c
        };
        let contents = |w: &Workbook| {
            let mut items = Vec::new();
            for (si, sheet) in w.sheets.iter().enumerate() {
                for chart in sheet.charts.iter() {
                    let amounts = chart.series.first().map(|s| s.vals.clone()).unwrap_or_default();
                    items.push((si, chart.title.clone(), amounts));
                }
            }
            items
        };
        let expected = vec![(0usize, "Original".to_owned(), vec![100., 200., 300.])];
        let dest = usize::from(cross);
        let replacement = vec![(dest, "Replacement".to_owned(), vec![700., 1400., 2100.])];
        let mut failures = Vec::new();
        // Keep the direct double undo separate from checkpoints inserted
        // after deleting the old chart and/or undoing the new chart.
        for (step, after_delete, after_insert, between_undos) in [
            ("no-intermediate-save", false, false, false),
            ("after-insert", false, true, false),
            ("receipt-after-two-undos", false, true, false),
            ("after-delete-and-insert", true, true, false),
            ("after-delete-only", true, false, false),
            ("save-after-first-undo", false, true, true),
            ("save-each-step", true, true, true),
        ] {
            let path = env.path(&format!("chart-{cross}-{step}.xlsx"));
            let mut seed = Workbook::new_blank();
            seed.sheets.push(sheetcore::Sheet::new("Peer"));
            seed.fixture_sheet_mut(0).name = "Data".into();
            for (si, left, amount) in [(0, 0, 100.), (dest, 3, 700.)] {
                let sh = seed.fixture_sheet_mut(si);
                for (r, month) in ["Month", "Jan", "Feb", "Mar"].into_iter().enumerate() {
                    sh.set(r as u32, left, sheetcore::wps_data::text_cell(month));
                    sh.set(r as u32, left + 1, if r == 0 {
                        sheetcore::wps_data::text_cell("Net")
                    } else {
                        h::num(amount * r as f64)
                    });
                }
            }
            let first = chart(&seed, 0, 0, "Original");
            seed.fixture_sheet_mut(0).charts.push(first);
            seed.fixture_sheet_mut(0).charts_dirty = true;
            xlsx::save_atomic(&path, &seed).unwrap();
            let mut a = h::open(&path, "Test");
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.app.prefs.autorecover = false;
            a.doc.collab.auto_share = false;
            assert!(a.net.is_none());
            assert_eq!(contents(&a.wb), expected, "seed {step}");
            let original = a.wb.sheet(0).charts[0].part.clone();
            assert!(!original.is_empty());
            let depth = a.undo.depth().0;
            a.delete_chart_at(0);
            assert!(contents(&a.wb).is_empty(), "{}", a.status);
            if after_delete {
                h::save(&mut a);
                assert!(!a.wb.dirty, "{step}: {}", a.status);
                assert!(contents(&xlsx::load(&path).unwrap()).is_empty());
            }
            if cross {
                assert!(a.switch_sheet_view(dest));
            }
            let next = chart(&a.wb, dest, 3, "Replacement");
            assert_eq!(a.insert_chart_in_memory(next), Some(0), "{}", a.status);
            assert_eq!(a.undo.depth().0, depth + 2);
            assert_eq!(contents(&a.wb), replacement);
            let deferred = step == "receipt-after-two-undos";
            if deferred {
                a.save(false);
                assert!(a.has_pending_save(), "{}", a.status);
            } else if after_insert {
                h::save(&mut a);
                assert!(!a.wb.dirty, "{step}: {}", a.status);
                assert_eq!(contents(&xlsx::load(&path).unwrap()), replacement);
            }
            let assigned = a.wb.sheet(dest).charts[0].part.clone();
            assert!(a.apply_undo(false), "{step}: {}", a.status);
            assert!(contents(&a.wb).is_empty());
            if between_undos {
                h::save(&mut a);
                assert!(!a.wb.dirty, "{step}: {}", a.status);
                assert!(contents(&xlsx::load(&path).unwrap()).is_empty());
            }
            assert!(a.apply_undo(false), "{step}: {}", a.status);
            assert_eq!(a.undo.depth().0, depth);
            assert_eq!(contents(&a.wb), expected, "live {step}");
            if deferred {
                h::wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
                assert_eq!(contents(&xlsx::load(&path).unwrap()), replacement);
                assert_eq!(contents(&a.wb), expected);
                assert!(a.wb.dirty, "a stale save cannot acknowledge the restored chart");
            }
            let restored = a.wb.sheet(0).charts[0].part.clone();
            let queued = a.wb.sheet(dest).deleted_charts.clone();
            h::save(&mut a);
            let disk = xlsx::load(&path).unwrap();
            let actual = contents(&disk);
            let owns_restored = disk.sheet(0).charts.first().is_some_and(|on_disk| {
                on_disk.part == a.wb.sheet(0).charts[0].part
                    && on_disk.drawing == a.wb.sheet(0).charts[0].drawing
                    && xlsx::read_part(&path, &on_disk.part).is_some()
            });
            let detail = format!(
                "{step}: old={original}, inserted={assigned}, restored={restored}, queued={queued:?}, \
                 dirty={}, owner={owns_restored}, disk={actual:?}, status={}",
                a.wb.dirty, a.status,
            );
            eprintln!("{detail}");
            if a.wb.dirty || !owns_restored || actual != expected || contents(&a.wb) != expected {
                failures.push(detail);
            }
        }
        assert!(failures.is_empty(), "cross={cross}: {failures:#?}");
    }

    #[test]
    fn late_chart_replay_343_two_undos_on_the_same_sheet_restore_the_original_plot() {
        assert_saved_chart_replay(false);
    }

    #[test]
    fn late_chart_replay_343_two_undos_across_sheets_restore_the_original_plot() {
        assert_saved_chart_replay(true);
    }

    #[test]
    fn chart_wizard_works_on_unsaved_workbook_and_supports_full_undo_redo() {
        let _env = TestEnv::new("chart-studio-wizard-undo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);
        assert!(app.wb.path.is_none(), "must work on unsaved blank workbook");

        // 仅选中单格，应自动扩选 A1:C5 并分析出双量级组合图推荐
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.open_chart_create_wizard(None);
        let wiz = app.chart_studio.wizard.take().expect("wizard opened");
        assert_eq!(wiz.source_rect, (0, 0, 4, 2));
        assert!(wiz.profile.scale_ratio > 100.0);
        assert!(
            wiz.recs.iter().any(|r| r.kind == ChartKind::Combo),
            "should recommend dual-axis Combo when scale ratio is huge"
        );

        let idx = app.insert_chart_in_memory(wiz.preview_chart);
        assert_eq!(idx, Some(0));
        assert_eq!(app.wb.sheet(0).charts.len(), 1);
        assert_eq!(app.interaction.selected_chart(), Some(0));
        assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ChartStudio));

        // 切换主题 + 行列互换 + 趋势线 + 删除 → 全程一步一撤销
        let orig_theme = app.wb.sheet(0).charts[0].style.theme;
        app.ribbon_action("ChartTheme:morandi", &ctx);
        assert_ne!(app.wb.sheet(0).charts[0].style.theme, orig_theme);

        app.switch_selected_chart_row_col();
        assert!(app.wb.sheet(0).charts[0].style.switch_row_col);

        app.toggle_selected_chart_trendline();
        assert_eq!(app.wb.sheet(0).charts[0].series[0].trendlines.len(), 1);

        app.delete_selected_chart();
        assert!(app.wb.sheet(0).charts.is_empty());

        // 撤销删除 → 恢复图表
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).charts.len(), 1);
        // 撤销趋势线
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).charts[0].series[0].trendlines.is_empty());
        // 撤销行列互换
        assert!(app.apply_undo(false));
        assert!(!app.wb.sheet(0).charts[0].style.switch_row_col);
        // 重做行列互换
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).charts[0].style.switch_row_col);
    }

    #[test]
    fn chart_live_refresh_and_legend_isolation_and_fingerprint_invalidation() {
        let _env = TestEnv::new("chart-studio-live-refresh");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(Some(ChartKind::Column));
        let wiz = app.chart_studio.wizard.take().unwrap();
        app.insert_chart_in_memory(wiz.preview_chart);
        let fp1 = crate::grid_render_cache::charts_fingerprint(&app.wb.sheet(0).charts);

        // 修改源单元格并触发同步刷新
        app.wb.sheet_mut(0).set(
            1,
            1,
            Cell {
                value: Value::Number(99999.0),
                formula: None,
            },
        );
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.sync_live_charts();
        assert_eq!(app.wb.sheet(0).charts[0].series[0].vals[0], 99999.0);
        let fp2 = crate::grid_render_cache::charts_fingerprint(&app.wb.sheet(0).charts);
        assert_ne!(fp1, fp2, "value edit must invalidate chart cache fingerprint");

        // 图例双击隔离 + 再双击恢复
        app.apply_chart_interaction(
            0,
            chart_view::ChartInteractionOut {
                isolated_legend_series: Some(1),
                ..Default::default()
            },
        );
        assert!(app.wb.sheet(0).charts[0].series[0].hidden);
        assert!(!app.wb.sheet(0).charts[0].series[1].hidden);
        let fp3 = crate::grid_render_cache::charts_fingerprint(&app.wb.sheet(0).charts);
        assert_ne!(fp2, fp3, "hidden series must invalidate chart cache fingerprint");

        app.apply_chart_interaction(
            0,
            chart_view::ChartInteractionOut {
                isolated_legend_series: Some(1),
                ..Default::default()
            },
        );
        assert!(!app.wb.sheet(0).charts[0].series[0].hidden);
        assert!(!app.wb.sheet(0).charts[0].series[1].hidden);
    }

    #[test]
    fn chart_wizard_and_all_five_studio_tabs_and_manager_render_cleanly() {
        let _env = TestEnv::new("chart-studio-ui-render");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        let run_raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };

        // 1. 渲染新建智能图表向导
        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(None);
        let _ = ctx.run(run_raw(), |ctx| {
            app.draw_chart_create_wizard(ctx);
        });
        assert!(app.chart_studio.wizard.is_some());

        // 2. 插入图表并渲染网格（含源区域高亮+交互叠层）与五大设计器页签 + 图表管理器
        let wiz = app.chart_studio.wizard.take().unwrap();
        app.insert_chart_in_memory(wiz.preview_chart);
        app.dialogs.collab_chart_app.chart_mgr = true;
        for tab in [
            ChartStudioTab::Style,
            ChartStudioTab::Data,
            ChartStudioTab::Axes,
            ChartStudioTab::Labels,
            ChartStudioTab::Analytics,
        ] {
            app.chart_studio.active_tab = tab;
            let _ = ctx.run(run_raw(), |ctx| {
                app.draw_chart_studio_sidebar(ctx);
                app.draw_modern_chart_manager(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.draw_grid_pane(ui, ctx, false);
                });
            });
        }
        assert_eq!(app.wb.sheet(0).charts.len(), 1);
    }

    #[test]
    fn sync_live_charts_skips_unrelated_sheet_edits_and_refreshes_referenced_sheet() {
        let _env = TestEnv::new("chart-sync-unrelated-sheet-skip");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);
        app.wb.sheets.push(sheetcore::Sheet::new("Unrelated"));

        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(None);
        let wiz = app.chart_studio.wizard.take().unwrap();
        app.insert_chart_in_memory(wiz.preview_chart);

        app.doc_gen += 1;
        app.sync_live_charts();
        let after_first = app.chart_studio.refresh_eval_count;
        assert!(after_first >= 1);

        // Edit an unrelated sheet ("Unrelated"): sync_live_charts must NOT recompute Sheet 0's chart.
        app.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count, after_first,
            "edits on unrelated sheets must skip chart refresh"
        );

        // Edit the referenced source sheet (Sheet 0, B2): sync_live_charts MUST recompute immediately.
        app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(99999.0), formula: None });
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count,
            after_first + 1,
            "edits on the referenced source sheet must refresh the chart"
        );
        assert_eq!(app.wb.sheet(0).charts[0].series[0].vals[0], 99999.0);
    }

    #[test]
    fn sync_live_charts_skips_unrelated_same_sheet_cells_and_refreshes_chart_range_and_visibility() {
        let _env = TestEnv::new("chart-sync-same-sheet-range-skip");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(None);
        let wiz = app.chart_studio.wizard.take().unwrap();
        app.insert_chart_in_memory(wiz.preview_chart);

        app.doc_gen += 1;
        app.sync_live_charts();
        let after_first = app.chart_studio.refresh_eval_count;
        assert!(after_first >= 1);

        // 1. Edit an unrelated cell far outside A1:C5 on the SAME sheet: must NOT re-evaluate charts!
        app.wb
            .sheet_mut(0)
            .set(50, 10, Cell { value: Value::Number(777.0), formula: None });
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count, after_first,
            "same-sheet edits outside chart source ranges must skip chart refresh"
        );

        // 2. Edit B2 inside the chart's source range: MUST refresh immediately!
        app.wb
            .sheet_mut(0)
            .set(1, 1, Cell { value: Value::Number(54321.0), formula: None });
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count,
            after_first + 1,
            "same-sheet edits inside chart source range must refresh the chart"
        );
        assert_eq!(app.wb.sheet(0).charts[0].series[0].vals[0], 54321.0);

        // 3. Hide row 2 with plot_vis_only enabled: MUST refresh immediately!
        {
            let mut charts: Vec<Chart> = app.wb.sheet(0).charts.iter().cloned().collect();
            charts[0].style.plot_vis_only = true;
            app.wb.sheet_mut(0).charts = SharedList::from(charts);
            app.doc_gen += 1;
            app.sync_live_charts();
        }
        let after_vis_toggle = app.chart_studio.refresh_eval_count;
        app.wb.sheet_mut(0).hidden_rows_user.insert(2);
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count,
            after_vis_toggle + 1,
            "hiding rows with plot_vis_only=true must refresh the chart"
        );
    }

    #[test]
    fn chartex_is_locked_readonly_until_duplicated_as_editable() {
        let _env = TestEnv::new("chartex-readonly-lock");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        let mut cx = Chart {
            kind: ChartKind::Waterfall,
            title: "原瀑布图".into(),
            part: "xl/charts/chartEx1.xml".into(),
            is_chartex: true,
            series: vec![sheetcore::charts::Series {
                name: "利润".into(),
                cats: vec!["收入".into(), "成本".into()],
                vals: vec![100.0, -40.0],
                ..Default::default()
            }],
            anchor: (1, 4, 15, 11),
            ..Chart::default()
        };
        cx.content_dirty = false;
        app.wb.sheets[0].charts = SharedList::from(vec![cx]);
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));

        // 1) All content mutations on is_chartex chart must be blocked without dirtying content
        assert!(
            !app.mutate_chart_at(0, "改标题", |c| {
                c.title = "非法修改".into();
                true
            }),
            "mutate_chart_at must reject is_chartex edits"
        );
        assert_eq!(app.wb.sheet(0).charts[0].title, "原瀑布图");
        assert!(!app.wb.sheet(0).charts[0].content_dirty);

        app.live_edit_chart(0, "改副标题", |c| c.subtitle = "非法副标题".into());
        assert!(app.wb.sheet(0).charts[0].subtitle.is_empty());
        assert!(!app.wb.sheet(0).charts[0].content_dirty);

        app.apply_chart_interaction(
            0,
            chart_view::ChartInteractionOut {
                title_double_clicked: true,
                ..Default::default()
            },
        );
        assert!(
            app.chart_studio.inline_title_modal.is_none(),
            "double-clicking title on is_chartex must not open inline title editor"
        );

        app.switch_selected_chart_row_col();
        assert!(!app.wb.sheet(0).charts[0].content_dirty);

        // 2) "复制为可编辑图表" (duplicate_chart_at) creates an editable copy with is_chartex == false
        app.duplicate_chart_at(0);
        assert_eq!(app.wb.sheet(0).charts.len(), 2);
        assert!(!app.wb.sheet(0).charts[1].is_chartex);
        assert!(app.mutate_chart_at(1, "修改副本标题", |c| {
            c.title = "可编辑瀑布图".into();
            true
        }));
        assert_eq!(app.wb.sheet(0).charts[1].title, "可编辑瀑布图");

        // 3) Deleting the original read-only chartEx chart remains allowed
        app.delete_chart_at(0);
        assert_eq!(app.wb.sheet(0).charts.len(), 1);
        assert_eq!(app.wb.sheet(0).charts[0].title, "可编辑瀑布图");
    }

    #[test]
    fn chart_theme_and_series_color_never_recolor_source_or_pivot_table() {
        let _env = TestEnv::new("chart-theme-pivot-no-recolor");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.seed_pivot_demo_workbook();
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        let p0 = app.wb.pivots[0].clone();
        let pivot_sheet = p0.target_sheet;
        let (pr1, pc1, pr2, pc2) = p0.rect;
        assert_eq!(app.sheet_idx, pivot_sheet);

        let snapshot_pivot_visuals = |a: &SheetApp| {
            let p = &a.wb.pivots[0];
            let sh = a.wb.sheet(pivot_sheet);
            let mut cells = Vec::new();
            for r in pr1..=pr2 {
                for c in pc1..=pc2 {
                    cells.push((r, c, sh.style_of(r, c), p.render_cell_style(r, c)));
                }
            }
            (p.options.style_theme, p.options.style_name.clone(), cells)
        };
        let baseline_pivot = snapshot_pivot_visuals(&app);

        // 1) 选中透视表的一部分数据生成图表（联动透视图路径）：
        //    插入后自动切到「图表工具」、隐藏「透视表设计」，且不在透视表上叠加彩色源区遮罩。
        app.sel = (pr1 + 2, pc1);
        app.sel_end = ((pr1 + 4).min(pr2), (pc1 + 2).min(pc2));
        app.chrome.ribbon_tab = 104; // 模拟此前停留在「透视表设计」
        app.open_chart_create_wizard(None);
        let wiz = app.chart_studio.wizard.take().expect("wizard opened on pivot subset");
        assert!(!wiz.pivot_source.is_empty());
        let linked_ci = app
            .insert_chart_in_memory(wiz.preview_chart)
            .expect("insert linked pivot chart");
        assert_eq!(app.chrome.ribbon_tab, 101, "插入图表后应切换到图表工具");
        assert!(crate::ribbon::ui::context_tab_visible(&app, "TabSetChartTools"));
        assert!(
            !crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotDesign"),
            "选中图表时不得显示透视表设计页签，防止误改原透视表配色"
        );
        assert!(
            !crate::palette::entries(&app)
                .iter()
                .any(|e| e.action.starts_with("PivotStyle") || e.action.starts_with("PivotApplyStyle:")),
            "选中图表时命令面板也不应暴露透视表配色动作"
        );
        assert!(
            app.collect_selected_chart_source_highlights().is_empty(),
            "联动透视图选中时不应在原透视表上叠加彩色遮罩"
        );

        // 依次切换全部 8 套出版配色主题并修改系列自定义色：透视表样式与高亮输出均零变化
        for &tid in ChartThemeId::all() {
            app.mutate_chart_at(linked_ci, "切换图表主题", |ch| {
                ch.style.theme = tid;
                true
            });
            assert!(app.collect_selected_chart_source_highlights().is_empty());
            assert_eq!(
                snapshot_pivot_visuals(&app),
                baseline_pivot,
                "切换图表主题 {:?} 不得改变原透视表配色",
                tid
            );
        }
        app.mutate_chart_at(linked_ci, "修改系列颜色", |ch| {
            if let Some(s) = ch.series.first_mut() {
                s.color = Some([220, 38, 38]);
            }
            true
        });
        assert!(app.collect_selected_chart_source_highlights().is_empty());
        assert_eq!(snapshot_pivot_visuals(&app), baseline_pivot);

        // 1b) 实际渲染网格验证：把图表放到透视表右侧，切换图表主题时透视表区域的绘制矩形色值必须逐项一致
        app.mutate_chart_at(linked_ci, "移开透视图以便验证网格绘制", |ch| {
            ch.anchor = (1, pc2 + 3, 14, pc2 + 10);
            ch.style.theme = ChartThemeId::CellanModern;
            for s in &mut ch.series {
                s.color = None;
            }
            true
        });
        let capture_pivot_area_rects = |a: &mut SheetApp| -> Vec<(Color32, Color32)> {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        a.draw_grid_pane(ui, ctx, false);
                    });
                },
            );
            // 取透视表所在左侧区域（远小于图表所在列 pc2 + 3）的全部矩形填充/描边颜色
            let mut rects = Vec::new();
            let visit = |s: &egui::Shape, out_vec: &mut Vec<(Color32, Color32)>| {
                if let egui::Shape::Rect(r) = s
                    && r.rect.max.x < 460.0
                    && r.rect.min.y > 24.0
                {
                    out_vec.push((r.fill, r.stroke.color));
                }
            };
            for clipped in &out.shapes {
                match &clipped.shape {
                    egui::Shape::Vec(v) => {
                        for inner in v {
                            visit(inner, &mut rects);
                        }
                    }
                    other => visit(other, &mut rects),
                }
            }
            rects
        };
        let rendered_modern = capture_pivot_area_rects(&mut app);
        assert!(!rendered_modern.is_empty(), "应采集到透视表区域的绘制矩形");
        for &tid in &[
            ChartThemeId::Financial,
            ChartThemeId::DarkBi,
            ChartThemeId::OfficeClassic,
        ] {
            app.mutate_chart_at(linked_ci, "切换图表主题", |ch| {
                ch.style.theme = tid;
                true
            });
            let rendered_after = capture_pivot_area_rects(&mut app);
            assert_eq!(
                rendered_after, rendered_modern,
                "切换图表主题 {:?} 后，网格上透视表区域的实际绘制颜色必须完全一致",
                tid
            );
        }

        // 若外部把 ribbon_tab 拨到 104（透视表设计），渲染功能区主体时应自动弹回 101（图表工具）
        app.chrome.ribbon_tab = 104;
        let run_raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let _ = ctx.run(run_raw(), |ctx| {
            egui::TopBottomPanel::top("test_ribbon_pivot_guard").show(ctx, |ui| {
                crate::ribbon::ui::body(&mut app, ui);
            });
        });
        assert_eq!(app.chrome.ribbon_tab, 101, "选中图表时不得停留在透视表设计页签");

        // 2) 非联动普通图表直接引用透视表的一部分单元格：
        //    仅绘制固定语义色细边框（fill_alpha == 0，不染原透视表底色），且切换 8 套主题/系列色时零变化。
        let sh_name = app.wb.sheet(pivot_sheet).name.clone();
        let sub_rect = (pr1 + 2, pc1, (pr1 + 4).min(pr2), (pc1 + 2).min(pc2));
        let mut unlinked = build_smart_chart(
            app.wb.sheet(pivot_sheet),
            &sh_name,
            sub_rect,
            "局部透视数据图",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        unlinked.pivot_source.clear();
        assert!(!unlinked.series.is_empty(), "应从局部透视数据构建出系列");
        let unlinked_ci = app
            .insert_chart_in_memory(unlinked)
            .expect("insert unlinked chart referencing pivot subset");
        assert!(
            !crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotDesign")
                && !crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"),
            "选中普通图表时应隐藏所有透视表上下文页签"
        );
        let unlinked_hl = app.collect_selected_chart_source_highlights();
        assert!(!unlinked_hl.is_empty());
        assert!(
            unlinked_hl.iter().all(|b| b.fill_alpha == 0),
            "引用透视表局部单元格时不得叠加半透明底色填充: {:?}",
            unlinked_hl
        );
        assert!(
            unlinked_hl.iter().any(|b| b.color == CHART_SOURCE_VAL_COLOR),
            "数值源区应使用固定参考蓝色，而非图表套色"
        );
        for &tid in ChartThemeId::all() {
            app.mutate_chart_at(unlinked_ci, "切换图表主题", |ch| {
                ch.style.theme = tid;
                true
            });
            assert_eq!(
                app.collect_selected_chart_source_highlights(),
                unlinked_hl,
                "切换图表主题 {:?} 不得改变透视表局部源区高亮颜色",
                tid
            );
            assert_eq!(snapshot_pivot_visuals(&app), baseline_pivot);
        }
        app.mutate_chart_at(unlinked_ci, "修改系列颜色", |ch| {
            for s in &mut ch.series {
                s.color = Some([239, 68, 68]);
            }
            true
        });
        assert_eq!(
            app.collect_selected_chart_source_highlights(),
            unlinked_hl,
            "修改系列自定义色不得改变透视表局部源区高亮颜色"
        );
        assert_eq!(snapshot_pivot_visuals(&app), baseline_pivot);

        // 取消选中图表后，光标仍在透视表内，应恢复「透视表设计」与「透视表分析」页签
        app.clear_canvas_focus();
        assert!(crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotDesign"));
        assert!(crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"));
        assert!(!crate::ribbon::ui::context_tab_visible(&app, "TabSetChartTools"));

        // 3) 普通非透视表数据区图表：源区高亮保持固定语义色，切换 8 套主题与系列颜色时高亮色不变
        let mut plain_app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut plain_app);
        plain_app.sel = (0, 0);
        plain_app.sel_end = (4, 2);
        plain_app.open_chart_create_wizard(Some(ChartKind::Column));
        let pwiz = plain_app.chart_studio.wizard.take().unwrap();
        let plain_ci = plain_app.insert_chart_in_memory(pwiz.preview_chart).unwrap();
        let plain_hl = plain_app.collect_selected_chart_source_highlights();
        assert!(!plain_hl.is_empty());
        assert!(plain_hl.iter().any(|b| b.color == CHART_SOURCE_VAL_COLOR && b.fill_alpha > 0));
        for &tid in ChartThemeId::all() {
            plain_app.mutate_chart_at(plain_ci, "切换图表主题", |ch| {
                ch.style.theme = tid;
                true
            });
            assert_eq!(
                plain_app.collect_selected_chart_source_highlights(),
                plain_hl,
                "普通数据表源区高亮颜色不得随图表主题 {:?} 变化",
                tid
            );
        }
        plain_app.mutate_chart_at(plain_ci, "修改系列颜色", |ch| {
            ch.series[0].color = Some([12, 200, 90]);
            true
        });
        assert_eq!(
            plain_app.collect_selected_chart_source_highlights(),
            plain_hl,
            "普通数据表源区高亮颜色不得随系列自定义色变化"
        );
    }

    #[test]
    fn chart_labels_toggle_ribbon_state_and_studio_panel_cover_all_22_kinds() {
        let _env = TestEnv::new("chart-labels-ui-contract");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        let run_raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };

        // 1) 插入饼图：默认开启类别+百分比+引导线；快捷/功能区标签切换可完整关掉并撤销恢复
        app.sel = (0, 0);
        app.sel_end = (4, 1);
        app.open_chart_create_wizard(Some(ChartKind::Pie));
        let wiz = app.chart_studio.wizard.take().unwrap();
        assert!(wiz.preview_chart.label_opts.show_cat);
        assert!(wiz.preview_chart.label_opts.show_pct);
        assert!(wiz.preview_chart.label_opts.leader_lines);
        app.insert_chart_in_memory(wiz.preview_chart);

        let st_on = app.ctl_state("ChartToggleLabels");
        assert!(st_on.enabled && st_on.checked, "Pie defaults should mark ChartToggleLabels checked");

        app.toggle_selected_chart_labels();
        assert!(!chart_has_visible_data_labels(&app.wb.sheet(0).charts[0]));
        assert!(!app.ctl_state("ChartToggleLabels").checked);

        // 撤销应恢复默认标签组合
        assert!(app.apply_undo(false));
        assert!(chart_has_visible_data_labels(&app.wb.sheet(0).charts[0]));
        assert!(app.wb.sheet(0).charts[0].label_opts.show_cat);
        assert!(app.wb.sheet(0).charts[0].label_opts.show_pct);

        // 再次切换关闭后再开启，应恢复饼图默认组合
        app.toggle_selected_chart_labels();
        assert!(!chart_has_visible_data_labels(&app.wb.sheet(0).charts[0]));
        app.toggle_selected_chart_labels();
        assert!(app.wb.sheet(0).charts[0].label_opts.show_cat);
        assert!(app.wb.sheet(0).charts[0].label_opts.show_pct);

        // 2) 遍历全部 22 种图型渲染「标签」页签，并覆盖空图、扇区内部位置与分类箱线图
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
        app.chart_studio.active_tab = ChartStudioTab::Labels;
        for &kind in ChartKind::all_creatable() {
            app.mutate_chart_at(0, "切换图型测试", |ch| {
                ch.kind = kind;
                if kind == ChartKind::Pie {
                    ch.label_opts.position = "ctr".into();
                } else {
                    ch.label_opts.position.clear();
                }
                true
            });
            let _ = ctx.run(run_raw(), |ctx| {
                app.draw_chart_studio_sidebar(ctx);
            });
        }

        // 3) 无有效数据图表应禁用功能区标签开关，且 toggle 不改变状态也不写入撤销栈
        app.mutate_chart_at(0, "清空数据测试", |ch| {
            ch.kind = ChartKind::Column;
            ch.series.clear();
            true
        });
        let st_empty = app.ctl_state("ChartToggleLabels");
        assert!(!st_empty.enabled, "empty-data chart must disable ChartToggleLabels");
        let gen_before = app.doc_gen;
        app.toggle_selected_chart_labels();
        assert_eq!(app.doc_gen, gen_before, "toggle on empty-data chart must be a no-op");
        let _ = ctx.run(run_raw(), |ctx| {
            app.draw_chart_studio_sidebar(ctx);
        });
    }

    #[test]
    fn chart_create_wizard_action_buttons_visible_without_scroll() {
        let _env = TestEnv::new("chart-wizard-layout-bounds");
        struct LangGuard(crate::i18n::AppLang);
        impl Drop for LangGuard {
            fn drop(&mut self) {
                let _ = crate::i18n::sync_current_lang(self.0);
            }
        }
        let _lang_guard = LangGuard(crate::i18n::current_lang());

        let find_visible_text = |out: &egui::FullOutput, label: &str| -> Option<Rect> {
            out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    s.clip_rect.contains(rect.center()).then_some(rect)
                }
                _ => None,
            })
        };

        let seed_rich_profile_sheet = |app: &mut SheetApp| {
            // 构造同时触发「时间序列」「量级差·双轴」「正负变动」多枚画像徽章的数据表
            let sh = app.wb.sheet_mut(0);
            let rows: &[(&str, f64, f64)] = &[
                ("2025-01", 10000.0, 2.0),
                ("2025-02", 8000.0, -1.5),
                ("2025-03", 6000.0, 1.0),
                ("2025-04", 4000.0, 0.5),
            ];
            sh.set(0, 0, Cell { value: Value::Text("月份".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("营收".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("增速".into()), formula: None });
            for (i, (m, rev, rate)) in rows.iter().enumerate() {
                let r = (i + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text((*m).into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(*rev), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(*rate), formula: None });
            }
        };

        for (lang, title, ok_label, cancel_label, last_opt_label) in [
            (
                crate::i18n::AppLang::ZhCn,
                "新建智能图表",
                "插入图表",
                "取消",
                "底部统计条",
            ),
            (
                crate::i18n::AppLang::EnUs,
                "Smart Chart Studio",
                "Insert Chart",
                "Cancel",
                "Summary Bar",
            ),
        ] {
            crate::i18n::sync_current_lang(lang);
            let area = egui::Id::new(("dlgwin", title)).with("area");

            for (width, height, scale, expect_full_unscrolled) in [
                (1920.0_f32, 1080.0_f32, 1.0_f32, true),
                (1280.0, 800.0, 1.0, true),
                (1280.0, 720.0, 1.25, true),
                (1280.0, 720.0, 1.5, true),
                (1092.0, 614.0, 1.0, true),
                (1024.0, 600.0, 1.0, false),
                (760.0, 420.0, 1.5, false),
                (560.0, 480.0, 1.0, false),
            ] {
                let ctx = egui::Context::default();
                crate::install_fonts(&ctx);
                ctx.set_pixels_per_point(scale);
                let mut app = SheetApp::new_with_context(&ctx, None);
                crate::i18n::sync_current_lang(lang);
                seed_rich_profile_sheet(&mut app);
                app.sel = (0, 0);
                app.sel_end = (4, 2);
                app.open_chart_create_wizard(None);
                assert!(app.chart_studio.wizard.is_some());

                let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height));
                let mut last_out = None;
                for _ in 0..6 {
                    let out = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| app.draw_chart_create_wizard(ctx),
                    );
                    last_out = Some(out);
                }
                let out = last_out.unwrap();
                let dlg_rect = ctx
                    .memory(|m| m.area_rect(area))
                    .expect("wizard area_rect should exist");
                assert!(
                    screen.expand(1.0).contains_rect(dlg_rect),
                    "{lang:?} {width}x{height}@{scale}: dialog {dlg_rect:?} overflows screen {screen:?}"
                );

                // 无需任何滚动，「插入图表」与「取消」必须完整可见并落在弹窗和屏幕内
                let ok_rect = find_visible_text(&out, ok_label).unwrap_or_else(|| {
                    panic!("{lang:?} {width}x{height}@{scale}: primary button '{ok_label}' not visible without scroll")
                });
                let cancel_rect = find_visible_text(&out, cancel_label).unwrap_or_else(|| {
                    panic!("{lang:?} {width}x{height}@{scale}: cancel button '{cancel_label}' not visible without scroll")
                });
                assert!(
                    dlg_rect.contains_rect(ok_rect) && screen.contains_rect(ok_rect),
                    "{lang:?} {width}x{height}@{scale}: ok_rect {ok_rect:?} outside dlg {dlg_rect:?}"
                );
                assert!(
                    dlg_rect.contains_rect(cancel_rect) && screen.contains_rect(cancel_rect),
                    "{lang:?} {width}x{height}@{scale}: cancel_rect {cancel_rect:?} outside dlg {dlg_rect:?}"
                );

                if expect_full_unscrolled {
                    let (content, viewport) = ctx.data(|d| {
                        d.get_temp::<(Vec2, Vec2)>(egui::Id::new("chart_wizard_extents")).unwrap()
                    });
                    assert!(
                        content.x <= viewport.x && content.y <= viewport.y,
                        "{lang:?} {width}x{height}@{scale}: wizard body {content:?} exceeds {viewport:?}"
                    );
                    let last = crate::i18n::pick("贴合单元格", "Fit to Cells");
                    let preset = find_visible_text(&out, last).expect("last sizing preset must be visible");
                    assert!(dlg_rect.contains_rect(preset) && preset.bottom() < ok_rect.top());
                    // 常规屏下一屏直接可见全部 8 套配色（4×2 两行）以及底部选项复选框
                    let mut theme_ys: Vec<f32> = Vec::new();
                    for &tid in ChartThemeId::all() {
                        let lbl = chart_theme_label(tid);
                        let tr = find_visible_text(&out, lbl).unwrap_or_else(|| {
                            panic!("{lang:?} {width}x{height}: theme '{lbl}' not visible")
                        });
                        assert!(dlg_rect.contains_rect(tr));
                        if !theme_ys.iter().any(|y| (*y - tr.center().y).abs() < 4.0) {
                            theme_ys.push(tr.center().y);
                        }
                    }
                    assert_eq!(
                        theme_ys.len(),
                        2,
                        "{lang:?} {width}x{height}: 8 chart themes should form 2 rows (4×2), got {} rows ({theme_ys:?})",
                        theme_ys.len()
                    );
                    let opt_rect = find_visible_text(&out, last_opt_label).unwrap_or_else(|| {
                        panic!("{lang:?} {width}x{height}: option '{last_opt_label}' not visible without scroll")
                    });
                    assert!(
                        opt_rect.bottom() < ok_rect.top(),
                        "{lang:?} {width}x{height}: option {opt_rect:?} should sit above footer {ok_rect:?}"
                    );
                }

                // 真实指针直接点击「插入图表」，无需先滚动即可插入图表并关闭向导
                let click_pos = ok_rect.center();
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events: vec![egui::Event::PointerMoved(click_pos)],
                        ..Default::default()
                    },
                    |ctx| app.draw_chart_create_wizard(ctx),
                );
                for pressed in [true, false] {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events: vec![egui::Event::PointerButton {
                                pos: click_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            }],
                            ..Default::default()
                        },
                        |ctx| app.draw_chart_create_wizard(ctx),
                    );
                }
                assert!(
                    app.chart_studio.wizard.is_none(),
                    "{lang:?} {width}x{height}@{scale}: clicking '{ok_label}' should close wizard"
                );
                assert_eq!(
                    app.wb.sheet(0).charts.len(),
                    1,
                    "{lang:?} {width}x{height}@{scale}: clicking '{ok_label}' should insert chart"
                );
            }
        }
    }

    #[test]
    fn sync_live_charts_retains_snapshots_across_sheet_switches_and_enforces_bounded_eviction() {
        let _env = TestEnv::new("chart-sync-sheet-switch-retention");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);
        app.wb.sheets.push(sheetcore::Sheet::new("EmptyTab"));

        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(Some(ChartKind::Column));
        let wiz = app.chart_studio.wizard.take().unwrap();
        app.insert_chart_in_memory(wiz.preview_chart);

        app.doc_gen += 1;
        app.sync_live_charts();
        let after_first = app.chart_studio.refresh_eval_count;
        assert!(after_first >= 1);
        assert_eq!(app.chart_studio.sheet_refresh_cache.len(), 1);

        // 1) Switch to an empty sheet and back without edits: must hit retained snapshot cache (0 re-evals).
        app.sheet_idx = 1;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.sheet_refresh_cache.len(),
            1,
            "switching to an empty sheet must NOT purge snapshots of other chart sheets"
        );
        app.sheet_idx = 0;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count, after_first,
            "returning to chart sheet without edits must skip rescan"
        );

        // 2) Switch away, edit an UNRELATED cell on Sheet 0 (far outside A1:C5), return:
        //    retained snapshot allows range-diff to prove chart range untouched (0 re-evals).
        app.sheet_idx = 1;
        app.sync_live_charts();
        app.wb
            .sheet_mut(0)
            .set(200, 15, Cell { value: Value::Number(42.0), formula: None });
        app.doc_gen += 1;
        app.sheet_idx = 0;
        app.sync_live_charts();
        assert_eq!(
            app.chart_studio.refresh_eval_count, after_first,
            "unrelated edit while on another tab must still skip chart refresh via retained snapshot"
        );

        // 3) Switch away, edit an IN-RANGE cell B2 on Sheet 0, return: MUST refresh immediately.
        app.sheet_idx = 1;
        app.sync_live_charts();
        app.wb
            .sheet_mut(0)
            .set(1, 1, Cell { value: Value::Number(88888.0), formula: None });
        app.doc_gen += 1;
        app.sheet_idx = 0;
        app.sync_live_charts();
        assert_eq!(app.chart_studio.refresh_eval_count, after_first + 1);
        assert_eq!(app.wb.sheet(0).charts[0].series[0].vals[0], 88888.0);

        // 4) Bounded LRU eviction: visit MAX_CHART_REFRESH_CACHE_SHEETS + 4 distinct chart sheets.
        for k in 0..(MAX_CHART_REFRESH_CACHE_SHEETS + 4) {
            let mut sh = sheetcore::Sheet::new(format!("ExtraChartSheet{k}"));
            sh.set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(10.0 + k as f64), formula: None });
            let ch = Chart {
                kind: ChartKind::Column,
                series: vec![Series {
                    name: "V".into(),
                    cat_ref: format!("'ExtraChartSheet{k}'!$A$1:$A$1"),
                    val_ref: format!("'ExtraChartSheet{k}'!$B$1:$B$1"),
                    cats: vec!["Cat".into()],
                    vals: vec![10.0 + k as f64],
                    ..Default::default()
                }],
                ..Default::default()
            };
            sh.charts = SharedList::from(vec![ch]);
            app.wb.sheets.push(sh);
            app.sheet_idx = app.wb.sheets.len() - 1;
            app.sync_live_charts();
            assert!(
                app.chart_studio.sheet_refresh_cache.len() <= MAX_CHART_REFRESH_CACHE_SHEETS,
                "refresh snapshot cache must stay strictly bounded (len={} > cap={})",
                app.chart_studio.sheet_refresh_cache.len(),
                MAX_CHART_REFRESH_CACHE_SHEETS
            );
        }

        // 5) Deleting all charts on a cached sheet immediately evicts its snapshot entry on next sync (M9).
        let last_idx = app.wb.sheets.len() - 1;
        let last_id = app.wb.sheets[last_idx].identity;
        assert!(app.chart_studio.sheet_refresh_cache.contains_key(&(app.doc_uid, last_id)));
        app.wb.sheets[last_idx].charts = SharedList::new();
        app.doc_gen += 1;
        app.sync_live_charts();
        assert!(
            !app.chart_studio.sheet_refresh_cache.contains_key(&(app.doc_uid, last_id)),
            "deleting charts on a sheet must evict its retained snapshot cache entry"
        );
    }

    #[test]
    fn chart_studio_sidebar_and_manager_render_metadata_without_losing_labels_or_waterfall_controls() {
        let _env = TestEnv::new("chart-studio-metadata-only-sidebar");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);

        let wf = Chart {
            kind: ChartKind::Waterfall,
            title: "Waterfall Bridge".into(),
            series: vec![Series {
                name: "Delta".into(),
                cats: vec!["Start".into(), "Sales".into(), "Cost".into(), "Net".into()],
                vals: vec![100.0, 50.0, -30.0, 120.0],
                ..Default::default()
            }],
            ..Default::default()
        };
        let ci = app.insert_chart_in_memory(wf).expect("insert waterfall");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
        app.dialogs.collab_chart_app.chart_mgr = true;

        let run_raw = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        // Labels tab must still see real data capabilities (not empty-data disabled state!)
        app.chart_studio.active_tab = ChartStudioTab::Labels;
        let _ = ctx.run(run_raw(), |ctx| {
            app.draw_chart_studio_sidebar(ctx);
            app.draw_modern_chart_manager(ctx);
        });
        assert!(app.ctl_state("ChartToggleLabels").enabled);

        // Analytics tab must render Waterfall subtotal chips from the live chart's first <=20 items.
        app.chart_studio.active_tab = ChartStudioTab::Analytics;
        let out = ctx.run(run_raw(), |ctx| {
            app.draw_chart_studio_sidebar(ctx);
        });
        assert!(
            out.shapes.iter().any(|s| match &s.shape {
                egui::Shape::Text(t) => t.galley.text() == "Start",
                _ => false,
            }),
            "Waterfall subtotal chips must still render category labels with metadata-only sidebar snapshot"
        );
    }

    #[test]
    fn chart_manager_keeps_long_titles_clear_of_actions() {
        let _env = TestEnv::new("chart-manager-long-title");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);
        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(None);
        let mut chart = app.chart_studio.wizard.take().unwrap().preview_chart;
        chart.title = "Quarterly revenue and net profit by department ".repeat(12);
        app.insert_chart_in_memory(chart);
        app.dialogs.collab_chart_app.chart_mgr = true;
        for width in [1280.0, 506.0] {
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 480.0));
            let mut texts = Vec::new();
            for _ in 0..5 {
                let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() },
                    |ctx| app.draw_modern_chart_manager(ctx));
                texts.clear();
                for shape in &out.shapes {
                    collect_text_rects(std::slice::from_ref(&shape.shape), &mut texts);
                }
            }
            let title = texts.iter().find(|(t, _)| t.starts_with("1. Quarterly")).unwrap().1;
            let mut prev = title;
            for label in [crate::i18n::pick("设计器", "Design"), "SVG", crate::i18n::pick("复制", "Duplicate"),
                crate::i18n::pick("删除", "Delete")] {
                let rect = texts.iter().find(|(t, _)| t == label).unwrap_or_else(|| panic!("{label}")).1;
                assert!(screen.contains_rect(rect) && !prev.intersects(rect) && rect.top() > title.bottom(),
                    "{label} {rect:?} {prev:?} {title:?}");
                prev = rect;
            }
        }
    }

    #[test]
    fn chart_manager_empty_state_omits_ghost_frame_and_opens_wizard() {
        fn collect_shapes(
            shapes: &[egui::epaint::Shape],
            texts: &mut Vec<(String, Rect)>,
            rects: &mut Vec<Rect>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(t) => {
                        texts.push((t.galley.text().to_owned(), Rect::from_min_size(t.pos, t.galley.size())));
                    }
                    egui::epaint::Shape::Rect(r) if r.stroke.width > 0.0 => {
                        rects.push(r.rect);
                    }
                    egui::epaint::Shape::Vec(v) => collect_shapes(v, texts, rects),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("chart-mgr-empty-no-ghost");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);
        app.dialogs.collab_chart_app.chart_mgr = true;

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let mut last_out = None;
        for _ in 0..2 {
            last_out = Some(ctx.run(raw.clone(), |ctx| {
                app.draw_modern_chart_manager(ctx);
            }));
        }
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for cs in &last_out.unwrap().shapes {
            collect_shapes(std::slice::from_ref(&cs.shape), &mut texts, &mut rects);
        }
        assert!(
            texts.iter().any(|(t, _)| t == "当前工作表暂无图表"),
            "empty chart manager should render unified empty state title"
        );
        let create_btns: Vec<Rect> = texts
            .iter()
            .filter(|(t, _)| t == "+ 新建智能图表")
            .map(|(_, r)| *r)
            .collect();
        assert_eq!(
            create_btns.len(),
            1,
            "empty chart manager should render exactly one primary create button (no header duplicate)"
        );
        assert!(
            !rects.iter().any(|r| r.width() >= 400.0 && r.height() <= 24.0),
            "empty chart manager must not paint a collapsed ghost list frame: {rects:?}"
        );

        let click_pos = create_btns[0].center();
        for pressed in [true, false] {
            let mut click_raw = raw.clone();
            click_raw.events = vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click_raw, |ctx| app.draw_modern_chart_manager(ctx));
        }
        assert!(
            app.chart_studio.wizard.is_some(),
            "clicking empty state CTA must open the smart chart wizard"
        );
        assert!(
            !app.dialogs.collab_chart_app.chart_mgr,
            "opening smart chart wizard from chart manager must close chart manager"
        );
    }

    #[test]
    fn chart_manager_new_smart_chart_closes_manager_and_keeps_wizard_interactive() {
        let _env = crate::test_env::TestEnv::new("chart-mgr-to-wizard-interactive");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);
        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.dialogs.collab_chart_app.chart_mgr = true;

        let make_raw = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            time: Some(t),
            events,
            ..Default::default()
        };
        let run_both = |app: &mut SheetApp, t: f64, events: Vec<egui::Event>| {
            ctx.run(make_raw(t, events), |ctx| {
                ui_kit::reset_dialog_blocking(ctx);
                app.draw_modern_chart_manager(ctx);
                app.draw_chart_create_wizard(ctx);
            })
        };
        let find_text = |out: &egui::FullOutput, needle: &str| -> Option<Pos2> {
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_text_rects(std::slice::from_ref(&cs.shape), &mut texts);
            }
            texts.into_iter().find(|(t, _)| t == needle).map(|(_, r)| r.center())
        };
        let click_point = |app: &mut SheetApp, t0: f64, pos: Pos2| {
            let mut last = None;
            for (idx, pressed) in [true, false].into_iter().enumerate() {
                last = Some(run_both(
                    app,
                    t0 + idx as f64 * 0.05,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ));
            }
            last.unwrap()
        };

        // 1) Open empty Chart Manager and click "+ 新建智能图表".
        let _ = run_both(&mut app, 0.0, vec![]);
        let out = run_both(&mut app, 0.2, vec![]);
        let cta_pos = find_text(&out, "+ 新建智能图表").expect("empty-state create CTA");
        let _ = click_point(&mut app, 0.4, cta_pos);
        assert!(app.chart_studio.wizard.is_some(), "wizard must open from empty chart manager");
        assert!(
            !app.dialogs.collab_chart_app.chart_mgr,
            "chart manager must close when opening wizard so it cannot cover or deadlock wizard"
        );

        // 2) Render wizard alone and click "插入图表" — must commit cleanly without scrim blocking.
        let out = run_both(&mut app, 0.7, vec![]);
        assert!(find_text(&out, "新建智能图表").is_some());
        assert!(find_text(&out, "图表管理").is_none());
        let insert_pos = find_text(&out, "插入图表").expect("wizard Insert Chart button");
        let _ = click_point(&mut app, 0.9, insert_pos);
        assert!(app.chart_studio.wizard.is_none(), "clicking Insert Chart must close wizard");
        assert_eq!(app.wb.sheet(0).charts.len(), 1, "wizard must insert chart cleanly");

        // 3) Reopen non-empty Chart Manager and click header "+ 新建智能图表" -> Cancel wizard.
        app.dialogs.collab_chart_app.chart_mgr = true;
        let _ = run_both(&mut app, 1.2, vec![]);
        let out = run_both(&mut app, 1.4, vec![]);
        let hdr_cta = find_text(&out, "+ 新建智能图表").expect("non-empty header create CTA");
        let _ = click_point(&mut app, 1.6, hdr_cta);
        assert!(app.chart_studio.wizard.is_some());
        assert!(!app.dialogs.collab_chart_app.chart_mgr);
        let out = run_both(&mut app, 1.9, vec![]);
        let cancel_pos = find_text(&out, "取消").expect("wizard Cancel button");
        let _ = click_point(&mut app, 2.1, cancel_pos);
        assert!(app.chart_studio.wizard.is_none(), "clicking Cancel must dismiss wizard");

        // 4) Reopen Chart Manager and click "设计器" -> closes manager and opens Chart Studio sidebar.
        app.dialogs.collab_chart_app.chart_mgr = true;
        let _ = run_both(&mut app, 2.4, vec![]);
        let out = run_both(&mut app, 2.6, vec![]);
        let design_pos = find_text(&out, "设计器").expect("Design button in chart manager");
        let _ = click_point(&mut app, 2.8, design_pos);
        assert!(!app.dialogs.collab_chart_app.chart_mgr, "clicking Design must close chart manager");
        assert!(
            app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ChartStudio),
            "clicking Design must open Chart Studio sidebar"
        );

        // 5) Empty cell selection: clicking "+ 新建智能图表" closes manager so user can select data.
        app.sel = (40, 20);
        app.sel_end = (40, 20);
        app.dialogs.collab_chart_app.chart_mgr = true;
        let _ = run_both(&mut app, 3.1, vec![]);
        let out = run_both(&mut app, 3.3, vec![]);
        let hdr_cta = find_text(&out, "+ 新建智能图表").expect("header create CTA on empty sel");
        let _ = click_point(&mut app, 3.5, hdr_cta);
        assert!(app.chart_studio.wizard.is_none());
        assert!(
            !app.dialogs.collab_chart_app.chart_mgr,
            "chart manager must close on empty-selection create so user can select a range"
        );
        assert!(app.status.contains("数据"), "status should guide user to select data: {}", app.status);
    }

    pub(super) fn collect_text_rects(shapes: &[egui::epaint::Shape], out: &mut Vec<(String, Rect)>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(t) => {
                    out.push((
                        t.galley.text().to_owned(),
                        Rect::from_min_size(t.pos, t.galley.size()),
                    ));
                }
                egui::epaint::Shape::Vec(v) => collect_text_rects(v, out),
                _ => {}
            }
        }
    }

    fn settle_popover(
        ctx: &egui::Context,
        app: &mut SheetApp,
        raw: &egui::RawInput,
    ) -> egui::FullOutput {
        let _ = ctx.run(raw.clone(), |ctx| app.draw_chart_popover(ctx));
        ctx.run(raw.clone(), |ctx| app.draw_chart_popover(ctx))
    }

    fn click_point_in_popover(
        ctx: &egui::Context,
        app: &mut SheetApp,
        raw: &egui::RawInput,
        pos: Pos2,
    ) -> egui::FullOutput {
        let mut ev_move = raw.clone();
        ev_move.events = vec![egui::Event::PointerMoved(pos)];
        let _ = ctx.run(ev_move, |ctx| app.draw_chart_popover(ctx));
        for pressed in [true, false] {
            let mut ev = raw.clone();
            ev.events = vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }];
            let _ = ctx.run(ev, |ctx| app.draw_chart_popover(ctx));
        }
        ctx.run(raw.clone(), |ctx| app.draw_chart_popover(ctx))
    }

    #[test]
    fn chart_filter_popover_side_buttons_values_names_apply_undo_redo_and_select_data() {
        let _env = crate::test_env::TestEnv::new("chart-filter-popover-e2e");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);

        // 插入一张多系列多月折线图（4 个月 × 2 个系列）
        let ch = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 2),
            "月度收入",
            ChartKind::Line,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        let ci = app.insert_chart_in_memory(ch).expect("insert chart");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        app.close_non_ai_sidebar(
            crate::app_state::RightSidebarSlot::ChartStudio,
            crate::app_state::CloseReason::Preempted,
        );

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let chart_rect = Rect::from_min_size(Pos2::new(80.0, 120.0), Vec2::new(420.0, 260.0));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        // 1. 渲染选中态图表悬浮控制，确认右侧竖排 4 枚浮钮出现且第 3 枚（漏斗筛选）可点击触发 OpenFilter
        let mut side_strip = None;
        for _ in 0..2 {
            let _ = ctx.run(raw.clone(), |ctx| {
                let p = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Background,
                    egui::Id::new("test_chart_layer"),
                ));
                let out = chart_view::paint_chart_interactive_overlay_for_surface_with_controls(
                    &p,
                    chart_rect,
                    &app.wb.sheet(0).charts[ci],
                    None,
                    None,
                    None,
                    true,
                    app.wb.date_system,
                    false,
                    None,
                    chart_view::ChartSideControlsState::default(),
                );
                side_strip = out.side_bar_rect;
            });
        }
        let strip = side_strip.expect("right-side vertical floating strip must be positioned");
        assert!(strip.left() > chart_rect.right(), "side strip should dock outside right edge");
        // 第 3 枚按钮（图表筛选器）中心：offset = 2 * (28 + 5) + 14 = 80px
        let filter_btn_pos = Pos2::new(strip.center().x, strip.top() + 80.0);
        let mut triggered_out = None;
        let click_seq = [
            vec![egui::Event::PointerMoved(filter_btn_pos)],
            vec![egui::Event::PointerButton {
                pos: filter_btn_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerButton {
                pos: filter_btn_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ];
        for events in click_seq {
            let mut ev = raw.clone();
            ev.events = events;
            let _ = ctx.run(ev, |ctx| {
                let p = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Background,
                    egui::Id::new("test_chart_layer"),
                ));
                let out = chart_view::paint_chart_interactive_overlay_for_surface_with_controls(
                    &p,
                    chart_rect,
                    &app.wb.sheet(0).charts[ci],
                    Some(filter_btn_pos),
                    None,
                    None,
                    true,
                    app.wb.date_system,
                    false,
                    None,
                    chart_view::ChartSideControlsState::default(),
                );
                if out.quick_action.is_some() {
                    triggered_out = Some(out);
                }
            });
        }
        let out = triggered_out.expect("clicking funnel side button must trigger OpenFilter");
        assert_eq!(out.quick_action, Some(chart_view::ChartQuickAction::OpenFilter));
        app.chart_studio.last_ui_pass = ctx.cumulative_pass_nr();
        app.chart_studio.last_side_bar_rect = Some(strip);
        app.apply_chart_interaction(ci, out);
        assert!(app.chart_studio.active_popover.is_some());
        assert!(app.ctl_state("ChartFilter").checked);

        // 2. 渲染筛选弹窗并检查「数值 / 名称 / 系列 / 类别 / 应用 / 选择数据…」真实文本
        let frame_out = settle_popover(&ctx, &mut app, &raw);
        let mut texts = Vec::new();
        for cs in &frame_out.shapes {
            collect_text_rects(std::slice::from_ref(&cs.shape), &mut texts);
        }
        for needle in ["数值", "名称", "系列", "类别", "(全选)", "应用", "选择数据…"] {
            assert!(
                texts.iter().any(|(t, _)| t == needle),
                "Chart Filter popover must render {needle}; got {texts:?}"
            );
        }

        // 3. 在真实 UI 上点击取消勾选第 2 个类别（Q2 / 2月）与第 4 个类别（Q4 / 4月）
        let cat1 = app.wb.sheet(0).charts[ci].category_label_at(1, app.wb.date_system);
        let cat3 = app.wb.sheet(0).charts[ci].category_label_at(3, app.wb.date_system);
        let pos_cat1 = texts
            .iter()
            .find(|(t, _)| *t == cat1)
            .expect("cat1 visible")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_cat1);
        let pos_cat3 = texts
            .iter()
            .find(|(t, _)| *t == cat3)
            .expect("cat3 visible")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_cat3);

        // 切至「名称」页签并切换系列名称为「无」
        let pos_names_tab = texts
            .iter()
            .find(|(t, _)| t == "名称")
            .expect("Names tab")
            .1
            .center();
        let names_out = click_point_in_popover(&ctx, &mut app, &raw, pos_names_tab);
        let mut names_texts = Vec::new();
        for cs in &names_out.shapes {
            collect_text_rects(std::slice::from_ref(&cs.shape), &mut names_texts);
        }
        let pos_ser_none = names_texts
            .iter()
            .find(|(t, _)| t.starts_with("无（显示为系列"))
            .expect("series none radio")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_ser_none);

        // 4. 点击「应用」提交筛选并校验渲染指纹、撤销、重做与空操作保护
        let fp_before = crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        let undo_len_before = app.undo.depth().0;
        let pos_apply = names_texts
            .iter()
            .find(|(t, _)| t == "应用")
            .expect("Apply button")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_apply);

        assert_eq!(app.wb.sheet(0).charts[ci].hidden_categories, vec![1, 3]);
        assert_eq!(
            app.wb.sheet(0).charts[ci].series_name_mode,
            ChartNameSource::None
        );
        assert_eq!(app.undo.depth().0, undo_len_before + 1, "Apply must produce exactly 1 undo step");
        let fp_after = crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(fp_before, fp_after, "render cache fingerprint must change after filtering");

        // 再次用相同草稿提交必须是严格空操作
        let gen_after_apply = app.doc_gen;
        let same_draft = ChartFilterDraft::from_chart(&app.wb.sheet(0).charts[ci]);
        assert!(!app.apply_chart_filter_draft(ci, &same_draft));
        assert_eq!(app.undo.depth().0, undo_len_before + 1);
        assert_eq!(app.doc_gen, gen_after_apply);

        // 撤销与重做
        app.apply_undo(false);
        assert!(app.wb.sheet(0).charts[ci].hidden_categories.is_empty());
        assert_eq!(app.wb.sheet(0).charts[ci].series_name_mode, ChartNameSource::Auto);
        app.apply_undo(true);
        assert_eq!(app.wb.sheet(0).charts[ci].hidden_categories, vec![1, 3]);
        assert_eq!(app.wb.sheet(0).charts[ci].series_name_mode, ChartNameSource::None);

        // 5. 点击「选择数据…」关闭筛选浮窗并打开 Chart Studio 的「数据」页签
        let pos_select_data = names_texts
            .iter()
            .find(|(t, _)| t == "选择数据…")
            .expect("Select Data link")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_select_data);
        assert!(app.chart_studio.active_popover.is_none());
        assert!(app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ChartStudio));
        assert_eq!(app.chart_studio.active_tab, ChartStudioTab::Data);

        // 6. 功能区 ChartFilter 命令可以打开/关闭筛选器
        app.ribbon_action("ChartFilter", &ctx);
        assert!(app.chart_studio.active_popover.is_some());
        app.ribbon_action("ChartFilter", &ctx);
        assert!(app.chart_studio.active_popover.is_none());
    }

    #[test]
    fn chart_filter_popover_rejects_protected_chartex_and_virtualizes_large_categories() {
        let _env = crate::test_env::TestEnv::new("chart-filter-guards-large");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();

        // 构造含 20,000 个类别的图表验证虚拟化列表渲染不卡顿且仅布局视口行
        let big_chart = Chart {
            kind: ChartKind::Line,
            title: "20k 点趋势".into(),
            series: vec![Series {
                name: "汇率".into(),
                cats: (0..20_000).map(|i| format!("D-{i:05}")).collect(),
                vals: (0..20_000).map(|i| 1.0 + (i % 100) as f64 * 0.01).collect(),
                ..Series::default()
            }],
            ..Chart::default()
        };
        let ci = app.insert_chart_in_memory(big_chart).expect("insert big chart");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        assert!(app.open_or_toggle_chart_popover(ci, chart_view::ChartSidePopoverKind::Filter, None));

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let out = settle_popover(&ctx, &mut app, &raw);
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_text_rects(std::slice::from_ref(&cs.shape), &mut texts);
        }
        // 仅应渲染可视视口附近少量文本图元，而非全部 20,000 条
        assert!(
            texts.len() < 120,
            "20k-category filter popover must virtualize rows, got {} text shapes",
            texts.len()
        );
        assert!(texts.iter().any(|(t, _)| t == "D-00000"));

        // Esc 关闭浮窗并保持图表焦点
        let mut esc_raw = raw.clone();
        esc_raw.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(esc_raw, |ctx| app.draw_chart_popover(ctx));
        assert!(app.chart_studio.active_popover.is_none());
        assert_eq!(app.interaction.selected_chart(), Some(ci));

        // 工作表保护禁止编辑对象时，打开与提交筛选均须拒绝且零副作用
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.sheet = true;
        prot.objects = true;
        prot.perms.edit_objects = false;
        app.wb.sheet_mut(0).protection = Some(prot);
        let undo_before = app.undo.depth().0;
        let gen_before = app.doc_gen;
        assert!(!app.open_or_toggle_chart_popover(
            ci,
            chart_view::ChartSidePopoverKind::Filter,
            None
        ));
        let mut draft = ChartFilterDraft::from_chart(&app.wb.sheet(0).charts[ci]);
        draft.set_cat_hidden(0, true);
        assert!(!app.apply_chart_filter_draft(ci, &draft));
        assert!(app.wb.sheet(0).charts[ci].hidden_categories.is_empty());
        assert_eq!(app.undo.depth().0, undo_before);
        assert_eq!(app.doc_gen, gen_before);
        app.wb.sheet_mut(0).protection = None;

        // 外部 chartEx 只读图表同样拒绝筛选修改且零副作用
        app.wb.sheet_mut(0).charts[ci].is_chartex = true;
        assert!(!app.open_or_toggle_chart_popover(
            ci,
            chart_view::ChartSidePopoverKind::Filter,
            None
        ));
        assert!(!app.apply_chart_filter_draft(ci, &draft));
        assert!(app.wb.sheet(0).charts[ci].hidden_categories.is_empty());
        assert_eq!(app.undo.depth().0, undo_before);
    }

    #[test]
    fn chart_side_elements_and_styles_popovers_respect_capabilities_and_undo() {
        let _env = crate::test_env::TestEnv::new("chart-side-elem-style");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);

        let pie = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 1),
            "占比分布",
            ChartKind::Pie,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        let ci = app.insert_chart_in_memory(pie).expect("insert pie");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };

        // 饼图的「图表元素」面板不得暴露无意义的坐标轴/网格线/趋势线开关
        assert!(app.open_or_toggle_chart_popover(
            ci,
            chart_view::ChartSidePopoverKind::Elements,
            None
        ));
        let elem_out = settle_popover(&ctx, &mut app, &raw);
        let mut elem_texts = Vec::new();
        for cs in &elem_out.shapes {
            collect_text_rects(std::slice::from_ref(&cs.shape), &mut elem_texts);
        }
        assert!(elem_texts.iter().any(|(t, _)| t == "图表标题"));
        assert!(elem_texts.iter().any(|(t, _)| t == "数据标签"));
        assert!(elem_texts.iter().any(|(t, _)| t == "图例"));
        assert!(
            !elem_texts.iter().any(|(t, _)| matches!(t.as_str(), "坐标轴" | "主要网格线" | "回归趋势线")),
            "Pie chart elements popover must hide non-cartesian controls: {elem_texts:?}"
        );

        // 切到「图表样式」面板并点击切换主题，验证生效与撤销
        assert!(app.open_or_toggle_chart_popover(
            ci,
            chart_view::ChartSidePopoverKind::Styles,
            None
        ));
        let style_out = settle_popover(&ctx, &mut app, &raw);
        let mut style_texts = Vec::new();
        for cs in &style_out.shapes {
            collect_text_rects(std::slice::from_ref(&cs.shape), &mut style_texts);
        }
        let pos_fin = style_texts
            .iter()
            .find(|(t, _)| t == "金融研报")
            .expect("Financial theme swatch")
            .1
            .center();
        let _ = click_point_in_popover(&ctx, &mut app, &raw, pos_fin);
        assert_eq!(app.wb.sheet(0).charts[ci].style.theme, ChartThemeId::Financial);
        app.apply_undo(false);
        assert_eq!(app.wb.sheet(0).charts[ci].style.theme, ChartThemeId::CellanModern);
    }

    #[test]
    fn chart_free_size_studio_cm_px_switch_aspect_presets_snap_undo_and_protection() {
        let _env = crate::test_env::TestEnv::new("chart-free-size-studio-ui");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);

        // 1) 通过新建向导默认创建图表：应默认为自由尺寸 16:9（560×315 px = 14.82×8.33 cm）
        app.sel = (0, 0);
        app.sel_end = (4, 2);
        app.open_chart_create_wizard(Some(ChartKind::Column));
        let wiz = app.chart_studio.wizard.take().expect("wizard open");
        assert_eq!(wiz.placement_preset, 0);
        assert_eq!(wiz.preview_chart.placement, ChartPlacement::default_free());
        let ci = app.insert_chart_in_memory(wiz.preview_chart).expect("insert free chart");
        assert_eq!(app.wb.sheet(0).charts[ci].placement, ChartPlacement::default_free());
        assert!(!app.ctl_state("ChartToggleFitToCells").checked);

        // 也验证向导「贴合单元格」预设能直接生成贴合单元格图表
        app.open_chart_create_wizard(Some(ChartKind::Line));
        let mut wiz_fit = app.chart_studio.wizard.take().expect("wizard open 2");
        wiz_fit.placement_preset = 3;
        app.rebuild_wizard_preview(&mut wiz_fit);
        assert_eq!(wiz_fit.preview_chart.placement, ChartPlacement::CellFit);

        // 2) 打开右侧 Chart Studio 面板，验证默认 cm 单位显示、按钮/芯片与 cm ↔ px 切换（纯视图切换不脏文档）
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);
        app.chart_studio.active_tab = ChartStudioTab::Style;
        assert_eq!(app.chart_studio.size_unit, ChartSizeUnit::Cm);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 900.0))),
            ..Default::default()
        };
        let render_studio = |ctx: &egui::Context, app: &mut SheetApp| -> Vec<(String, Rect)> {
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                out = ctx.run(raw.clone(), |ctx| {
                    app.draw_chart_studio_sidebar(ctx);
                });
            }
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_text_rects(std::slice::from_ref(&cs.shape), &mut texts);
            }
            texts
        };
        let texts_cm = render_studio(&ctx, &mut app);
        for needle in ["尺寸与位置", "cm", "px", "自由尺寸", "贴合单元格", "对齐网格", "锁定纵横比", "16:9", "4:3", "1:1"] {
            assert!(
                texts_cm.iter().any(|(t, _)| t == needle),
                "Chart Studio must render {needle}; got: {:?}",
                texts_cm.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
            );
        }
        assert!(
            texts_cm.iter().any(|(t, _)| t.contains("14.82 × 8.33 cm")),
            "Default free chart summary must show 14.82 × 8.33 cm"
        );

        // 点击「px」切换单位：不修改工作簿、不增加撤销历史
        let undo_before_unit = app.undo.depth();
        let gen_before_unit = app.doc_gen;
        let px_pos = texts_cm.iter().find(|(t, _)| t == "px").unwrap().1.center();
        for evs in [
            vec![egui::Event::PointerMoved(px_pos)],
            vec![egui::Event::PointerButton {
                pos: px_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerButton {
                pos: px_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ] {
            let mut r = raw.clone();
            r.events = evs;
            let _ = ctx.run(r, |ctx| app.draw_chart_studio_sidebar(ctx));
        }
        assert_eq!(app.chart_studio.size_unit, ChartSizeUnit::Px);
        assert_eq!(app.undo.depth(), undo_before_unit);
        assert_eq!(app.doc_gen, gen_before_unit);

        // 3) 精确输入尺寸、应用比例预设、锁定纵横比、一键对齐网格、功能区切换贴合单元格与完整撤销/重做
        let w_cm = ChartPlacement::cm_to_emu(12.0);
        let h_cm = ChartPlacement::cm_to_emu(9.0);
        assert!(app.set_chart_size_emu(ci, w_cm, h_cm));
        assert_eq!(app.wb.sheet(0).charts[ci].size_emu_on_sheet(app.wb.sheet(0)), (w_cm, h_cm));
        // 幂等无变化调用必须保留重做分支、不增撤销步
        assert!(app.apply_undo(false));
        let depth_with_redo = app.undo.depth();
        assert_eq!(depth_with_redo.1, 1);
        assert!(!app.set_chart_placement_mode(ci, true));
        assert!(!app.set_chart_lock_aspect(ci, false));
        assert_eq!(app.undo.depth(), depth_with_redo, "no-op layout calls must preserve redo branch");
        assert!(app.apply_undo(true));

        // 常用比例预设 1:1（保持宽度 12cm → 高 12cm）
        assert!(app.apply_chart_aspect_ratio(ci, 1, 1));
        assert_eq!(app.wb.sheet(0).charts[ci].size_emu_on_sheet(app.wb.sheet(0)), (w_cm, w_cm));

        // 锁定纵横比 + 复制副本保留 placement 与 lock_aspect
        assert!(app.set_chart_lock_aspect(ci, true));
        assert!(app.wb.sheet(0).charts[ci].lock_aspect);
        app.duplicate_chart_at(ci);
        assert_eq!(app.wb.sheet(0).charts.len(), 2);
        assert_eq!(app.wb.sheet(0).charts[1].placement, app.wb.sheet(0).charts[ci].placement);
        assert!(app.wb.sheet(0).charts[1].lock_aspect);
        assert!(app.apply_undo(false)); // 撤销复制，回到 1 张图
        assert_eq!(app.wb.sheet(0).charts.len(), 1);
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));

        // 一次性对齐网格：四边贴合网格线且保持自由尺寸模式
        assert!(app.snap_chart_to_grid(ci));
        assert!(app.wb.sheet(0).charts[ci].placement.is_free());
        if let ChartPlacement::FreeSize { col_off, row_off, .. } = app.wb.sheet(0).charts[ci].placement {
            assert_eq!((col_off, row_off), (0, 0));
        }

        // 功能区命令「贴合单元格」在 FreeSize <-> CellFit 间切换，且 CellFit 下不暴露无效的「对齐网格」按钮
        app.ribbon_action("ChartToggleFitToCells", &ctx);
        assert_eq!(app.wb.sheet(0).charts[ci].placement, ChartPlacement::CellFit);
        assert!(app.ctl_state("ChartToggleFitToCells").checked);
        let texts_fit = render_studio(&ctx, &mut app);
        assert!(
            !texts_fit.iter().any(|(t, _)| t == "对齐网格"),
            "CellFit mode must hide redundant Snap Grid button"
        );
        // 在 CellFit 模式下应用 4:3 比例会自动切换回 FreeSize
        assert!(app.apply_chart_aspect_ratio(ci, 4, 3));
        assert!(app.wb.sheet(0).charts[ci].placement.is_free());
        let (rw, rh) = app.wb.sheet(0).charts[ci].size_emu_on_sheet(app.wb.sheet(0));
        assert!(((rw as f64 / rh as f64) - (4.0 / 3.0)).abs() < 0.01);

        // 4) 保护工作表（禁止编辑对象）时，全部布局修改均拒绝且零副作用（保留重做分支）
        assert!(app.apply_undo(false));
        let undo_before_prot = app.undo.depth();
        assert!(undo_before_prot.1 >= 1);
        let charts_before_prot = app.wb.sheet(0).charts.clone();
        let gen_before_prot = app.doc_gen;
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            objects: true,
            perms: sheetcore::protection::ProtPerms {
                edit_objects: false,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(!app.set_chart_placement_mode(ci, true));
        assert!(!app.set_chart_size_emu(ci, w_cm, h_cm));
        assert!(!app.set_chart_lock_aspect(ci, false));
        assert!(!app.apply_chart_aspect_ratio(ci, 16, 9));
        assert!(!app.snap_chart_to_grid(ci));
        app.ribbon_action("ChartToggleFitToCells", &ctx);
        assert_eq!(app.wb.sheet(0).charts, charts_before_prot);
        assert_eq!(app.undo.depth(), undo_before_prot);
        assert_eq!(app.doc_gen, gen_before_prot);

        // 5) 只读 ChartEx 外部扩展图表允许调整尺寸/模式/锁定纵横比，且不标 content_dirty
        app.wb.sheet_mut(0).protection = None;
        let mut cx = Chart {
            kind: ChartKind::Waterfall,
            title: "外部瀑布图".into(),
            anchor: (1, 1, 12, 8),
            placement: ChartPlacement::CellFit,
            is_chartex: true,
            content_dirty: false,
            ..Chart::default()
        };
        cx.content_dirty = false;
        let cx_idx = app.wb.sheet(0).charts.len();
        app.wb.sheet_mut(0).charts.push(cx);
        app.wb.sheet_mut(0).charts[cx_idx].content_dirty = false;
        assert!(app.set_chart_size_emu(cx_idx, w_cm, h_cm));
        assert!(app.set_chart_lock_aspect(cx_idx, true));
        assert!(app.wb.sheet(0).charts[cx_idx].placement.is_free());
        assert!(app.wb.sheet(0).charts[cx_idx].lock_aspect);
        assert!(
            !app.wb.sheet(0).charts[cx_idx].content_dirty,
            "layout edit on read-only ChartEx must not dirty chartEx XML content"
        );
    }

    #[test]
    fn chart_free_size_canvas_drag_shift_aspect_alt_snap_and_zoom_roundtrip() {
        let _env = crate::test_env::TestEnv::new("chart-free-size-drag-zoom");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);

        let ch = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 2),
            "拖拽缩放图",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        let ci = app.insert_chart_in_memory(ch).expect("insert chart");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));

        // 1) 在 100% 和 150% 缩放下，自由尺寸图表屏幕宽高严格按 zoom 缩放，且拉宽底层列宽不改变图表像素宽高
        let base_w_px = ChartPlacement::emu_to_px(sheetcore::charts::DEFAULT_FREE_CHART_W_EMU) as f32;
        let base_h_px = ChartPlacement::emu_to_px(sheetcore::charts::DEFAULT_FREE_CHART_H_EMU) as f32;
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 900.0));
        let mut frame = eframe::Frame::_new_kittest();
        let mut clock = 1.0_f64;
        let mut step_frame = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            clock += 0.05;
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(clock),
                modifiers,
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
        };
        app.doc.view.zoom = 1.0;
        step_frame(&mut app, Vec::new(), egui::Modifiers::NONE);
        step_frame(&mut app, Vec::new(), egui::Modifiers::NONE);
        let r100 = app.chart_studio.last_selected_chart_rect.expect("chart rect at 100%");
        assert!((r100.width() - base_w_px).abs() < 1.5, "got {:?}", r100);
        assert!((r100.height() - base_h_px).abs() < 1.5, "got {:?}", r100);

        // 把图表底下的列宽翻倍、行高翻倍，自由尺寸图表屏幕宽高必须纹丝不动
        let c_start = app.wb.sheet(0).charts[ci].anchor.1;
        let r_start = app.wb.sheet(0).charts[ci].anchor.0;
        app.wb.sheet_mut(0).cols.set(c_start + 1, 200.0);
        app.wb.sheet_mut(0).rows.set(r_start + 1, 60.0);
        step_frame(&mut app, Vec::new(), egui::Modifiers::NONE);
        let r_after_axis = app.chart_studio.last_selected_chart_rect.expect("chart rect after axis resize");
        assert!((r_after_axis.width() - base_w_px).abs() < 1.5);
        assert!((r_after_axis.height() - base_h_px).abs() < 1.5);

        // 150% 缩放下宽高严格为 1.5 倍
        app.doc.view.zoom = 1.5;
        step_frame(&mut app, Vec::new(), egui::Modifiers::NONE);
        let r150 = app.chart_studio.last_selected_chart_rect.expect("chart rect at 150%");
        assert!((r150.width() - base_w_px * 1.5).abs() < 2.0, "r150={r150:?}");
        assert!((r150.height() - base_h_px * 1.5).abs() < 2.0, "r150={r150:?}");
        app.doc.view.zoom = 1.0;
        step_frame(&mut app, Vec::new(), egui::Modifiers::NONE);

        // 2) 真实 RawInput 拖拽图表本体移动：亚格自由偏移生效，且原始宽高 EMU 零漂移
        let before_rect = app.chart_studio.last_selected_chart_rect.expect("rect before move");
        let start_pt = before_rect.center();
        let end_pt = start_pt + Vec2::new(23.0, 17.0);
        let mut run_drag = |app: &mut SheetApp, a: Pos2, b: Pos2, mods: egui::Modifiers| {
            let mid = a.lerp(b, 0.5);
            for evs in [
                vec![egui::Event::PointerMoved(a)],
                vec![egui::Event::PointerButton {
                    pos: a,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: mods,
                }],
                vec![egui::Event::PointerMoved(mid)],
                vec![egui::Event::PointerMoved(b)],
                vec![egui::Event::PointerButton {
                    pos: b,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: mods,
                }],
            ] {
                step_frame(app, evs, mods);
            }
            step_frame(app, Vec::new(), egui::Modifiers::NONE);
        };
        run_drag(&mut app, start_pt, end_pt, egui::Modifiers::NONE);
        let moved_placement = app.wb.sheet(0).charts[ci].placement;
        match moved_placement {
            ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                assert_eq!(width_emu, sheetcore::charts::DEFAULT_FREE_CHART_W_EMU);
                assert_eq!(height_emu, sheetcore::charts::DEFAULT_FREE_CHART_H_EMU);
                assert!(
                    col_off > 0 || row_off > 0,
                    "free drag by (23, 17) px must land at sub-cell offset: {moved_placement:?}"
                );
            }
            other => panic!("expected FreeSize after drag move, got {other:?}"),
        }

        // 3) 按住 Shift 拖拽右下角手柄缩放：保持 16:9 纵横比
        let rect_before_resize = app.chart_studio.last_selected_chart_rect.expect("rect before resize");
        let br = rect_before_resize.right_bottom();
        let shift_mods = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        run_drag(&mut app, br, br + Vec2::new(160.0, 10.0), shift_mods);
        let (w_after_shift, h_after_shift) = app.wb.sheet(0).charts[ci].size_emu_on_sheet(app.wb.sheet(0));
        assert!(w_after_shift > sheetcore::charts::DEFAULT_FREE_CHART_W_EMU);
        assert!(
            ((w_after_shift as f64 / h_after_shift as f64) - (16.0 / 9.0)).abs() < 0.03,
            "Shift corner resize must preserve 16:9 ratio: w={w_after_shift} h={h_after_shift}"
        );

        // 4) 按住 Alt 拖拽图表本体移动：左上角自动吸附到单元格网格线（col_off == 0, row_off == 0）
        let rect_before_alt = app.chart_studio.last_selected_chart_rect.expect("rect before alt");
        let alt_mods = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        run_drag(
            &mut app,
            rect_before_alt.center(),
            rect_before_alt.center() + Vec2::new(19.0, 11.0),
            alt_mods,
        );
        match app.wb.sheet(0).charts[ci].placement {
            ChartPlacement::FreeSize {
                col_off, row_off, ..
            } => {
                assert_eq!(col_off, 0, "Alt drag must snap left edge to cell grid");
                assert_eq!(row_off, 0, "Alt drag must snap top edge to cell grid");
            }
            other => panic!("expected FreeSize after Alt snap drag, got {other:?}"),
        }
    }

    #[test]
    fn chart_context_menu_opens_when_hidden_rows_or_columns_follow_the_chart() {
        type HideFn = fn(&mut sheetcore::Sheet);
        let cases: [(&str, HideFn); 3] = [
            ("filter-hidden row", |sh| {
                sh.hidden_rows.insert(60);
            }),
            ("user-hidden row", |sh| {
                sh.hidden_rows_user.insert(60);
            }),
            ("hidden column", |sh| {
                sh.hidden_cols.insert(20);
            }),
        ];
        for (name, hide) in cases {
            let _env = TestEnv::new("chart_ctx_menu_hidden_axis");
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            seed_sales_sheet(&mut app);
            let ch = build_smart_chart(
                app.wb.sheet(0),
                &app.wb.sheet(0).name,
                (0, 0, 4, 2),
                "汇率走势",
                ChartKind::Line,
                false,
                Some(&app.wb.styles),
                app.wb.date_system,
            );
            let ci = app.insert_chart_in_memory(ch).expect("insert chart");
            {
                let sh = app.wb.sheet_mut(0);
                sh.charts[ci].anchor = (6, 1, 20, 7);
                sh.charts[ci].placement = ChartPlacement::CellFit;
                hide(sh);
            }
            app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));

            let run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
                let mut frame = eframe::Frame::_new_kittest();
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
            };
            run_frame(&mut app, vec![]);
            run_frame(&mut app, vec![]);
            let hit_pos = app
                .chart_studio
                .last_selected_chart_rect
                .expect("selected chart rect must be recorded")
                .center();
            for pressed in [true, false] {
                run_frame(
                    &mut app,
                    vec![
                        egui::Event::PointerMoved(hit_pos),
                        egui::Event::PointerButton {
                            pos: hit_pos,
                            button: egui::PointerButton::Secondary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            // 菜单在打开后的下一帧才计算图表尺寸并绘制
            run_frame(&mut app, vec![]);
            assert!(app.interaction.chart_ctx_menu.is_some(), "{name}: menu must stay open");

            let before = app.wb.sheet(0).charts[ci].size_px_on_sheet(app.wb.sheet(0));
            app.apply_chart_ctx_action(
                ci,
                crate::chart_ctx_menu::ChartCtxAction::SetPlacementFree(true),
            );
            let chart = &app.wb.sheet(0).charts[ci];
            assert!(chart.placement.is_free(), "{name}");
            let after = chart.size_px_on_sheet(app.wb.sheet(0));
            assert!(
                (before.0 - after.0).abs() < 0.1 && (before.1 - after.1).abs() < 0.1,
                "{name}: size changed from {before:?} to {after:?}"
            );
        }
    }

    #[test]
    fn chart_context_menu_right_click_mini_toolbar_submenus_templates_png_and_move() {
        let _env = TestEnv::new("chart_ctx_menu_e2e");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        seed_sales_sheet(&mut app);
        app.wb.sheets.push(sheetcore::Sheet::new("汇总看板"));

        let ch = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 2),
            "季度营收",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        let ci = app.insert_chart_in_memory(ch).expect("insert chart");
        app.clear_canvas_focus();

        let run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let mut frame = eframe::Frame::_new_kittest();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| {
                eframe::App::update(app, ctx, &mut frame);
            })
        };

        // 1) 首帧渲染并获取图表屏幕位置，直接在图表本体右键 → 打开图表专属菜单（绝不弹单元格右键菜单）
        let _ = run_frame(&mut app, vec![]);
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        let _ = run_frame(&mut app, vec![]);
        let chart_rect = app
            .chart_studio
            .last_selected_chart_rect
            .expect("selected chart rect must be recorded");
        app.clear_canvas_focus();
        let _ = run_frame(&mut app, vec![]);

        let hit_pos = chart_rect.center();
        let _ = run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(hit_pos),
                egui::Event::PointerButton {
                    pos: hit_pos,
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(hit_pos),
                egui::Event::PointerButton {
                    pos: hit_pos,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(
            app.interaction.chart_ctx_menu.is_some(),
            "right-clicking chart body must open chart_ctx_menu"
        );
        assert!(
            app.interaction.ctx_menu.is_none(),
            "right-clicking chart body must NOT open cell context menu"
        );
        assert_eq!(app.interaction.selected_chart(), Some(ci));

        // 2) 依次在浅色与深色主题下渲染主菜单、4 个顶部迷你工具条面板与全部 7 个二级飞出子菜单
        for th in [crate::theme::AppTheme::Light, crate::theme::AppTheme::Dark] {
            crate::theme::set_current_theme(th);
            for tab in [
                crate::chart_ctx_menu::ChartMiniTab::Style,
                crate::chart_ctx_menu::ChartMiniTab::Fill,
                crate::chart_ctx_menu::ChartMiniTab::Outline,
                crate::chart_ctx_menu::ChartMiniTab::Size,
            ] {
                if let Some(cm) = app.interaction.chart_ctx_menu.as_mut() {
                    cm.mini_tab = Some(tab);
                    cm.submenu = None;
                }
                let _ = run_frame(&mut app, vec![]);
            }
            for sub in [
                crate::chart_ctx_menu::ChartCtxSubmenu::ChangeType,
                crate::chart_ctx_menu::ChartCtxSubmenu::Elements,
                crate::chart_ctx_menu::ChartCtxSubmenu::Typography,
                crate::chart_ctx_menu::ChartCtxSubmenu::ExportImage,
                crate::chart_ctx_menu::ChartCtxSubmenu::Templates,
                crate::chart_ctx_menu::ChartCtxSubmenu::MoveSheet,
                crate::chart_ctx_menu::ChartCtxSubmenu::Arrange,
            ] {
                if let Some(cm) = app.interaction.chart_ctx_menu.as_mut() {
                    cm.mini_tab = None;
                    cm.submenu = Some(sub);
                }
                let _ = run_frame(&mut app, vec![]);
            }
        }
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);

        // Esc 先收起子菜单，再按一次 Esc 关闭右键菜单
        let esc_event = || egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run_frame(&mut app, vec![esc_event()]);
        assert!(
            app.interaction.chart_ctx_menu.as_ref().is_some_and(|m| m.submenu.is_none()),
            "first Esc must dismiss active submenu while keeping main chart menu open"
        );
        let _ = run_frame(&mut app, vec![esc_event()]);
        assert!(
            app.interaction.chart_ctx_menu.is_none(),
            "second Esc must close chart_ctx_menu"
        );

        // 3) 迷你工具条与子菜单动作：自定义填充、轮廓颜色与线宽、整体字号、改图表类型、撤销/重做
        use crate::chart_ctx_menu::ChartCtxAction as A;
        let fp0 = crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        app.apply_chart_ctx_action(ci, A::SetBgColor([15, 23, 42]));
        let fp_bg = crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(fp0, fp_bg, "single_chart_fingerprint must change on bg_color edit");
        app.apply_chart_ctx_action(ci, A::SetNoBorder);
        let fp_no_border =
            crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(
            fp_bg, fp_no_border,
            "single_chart_fingerprint must change on no_border edit"
        );
        app.apply_chart_ctx_action(ci, A::SetBorderColor([37, 99, 235]));
        let fp_border_color =
            crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(
            fp_no_border, fp_border_color,
            "single_chart_fingerprint must change on border_color edit"
        );
        app.apply_chart_ctx_action(ci, A::SetBorderWidthPt(2.25));
        let fp_border_w =
            crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(
            fp_border_color, fp_border_w,
            "single_chart_fingerprint must change on border_width_pt edit"
        );
        app.apply_chart_ctx_action(ci, A::SetFontScalePct(115));
        let fp_font_scale =
            crate::grid_render_cache::single_chart_fingerprint(&app.wb.sheet(0).charts[ci]);
        assert_ne!(
            fp_border_w, fp_font_scale,
            "single_chart_fingerprint must change on font_scale_pct edit"
        );
        app.apply_chart_ctx_action(ci, A::ChangeKind(ChartKind::Line));
        let styled = &app.wb.sheet(0).charts[ci];
        assert_eq!(styled.style.bg_color, Some([15, 23, 42]));
        assert_eq!(styled.style.border_color, Some([37, 99, 235]));
        assert!((styled.style.border_width_pt - 2.25).abs() < 0.02);
        assert_eq!(styled.style.effective_font_scale_pct(), 115);
        assert_eq!(styled.kind, ChartKind::Line);

        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).charts[ci].kind, ChartKind::Column);
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).charts[ci].kind, ChartKind::Line);

        // 4) 本机图表样式模板：隔离在 TestEnv 中保存、套用到新图并删除
        let tpl = crate::chart_ctx_menu::ChartTemplate::from_chart(
            "深蓝汇报 16:9".into(),
            &app.wb.sheet(0).charts[ci],
            true,
        );
        let saved_list = crate::chart_ctx_menu::save_chart_template(tpl).unwrap();
        app.chart_studio.templates_cache = Some(saved_list);
        assert_eq!(app.chart_templates().len(), 1);
        let plain_ch = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 2),
            "待套用图表",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        let ci2 = app.insert_chart_in_memory(plain_ch).expect("insert second chart");
        assert!(app.apply_chart_template_by_name(ci2, "深蓝汇报 16:9"));
        assert_eq!(app.wb.sheet(0).charts[ci2].style.bg_color, Some([15, 23, 42]));
        assert_eq!(app.wb.sheet(0).charts[ci2].style.border_color, Some([37, 99, 235]));
        assert_eq!(app.wb.sheet(0).charts[ci2].style.effective_font_scale_pct(), 115);
        app.apply_chart_ctx_action(ci2, A::DeleteTemplate("深蓝汇报 16:9".into()));
        assert!(app.chart_templates().is_empty());

        // 5) 高清 PNG 渲染（2× 与 3×）保持真实 16:9 自由尺寸比例
        let png_2x = SheetApp::render_chart_png_bytes(
            app.wb.sheet(0),
            &app.wb.sheet(0).charts[ci],
            192,
            app.wb.date_system,
        )
            .expect("render 2x PNG");
        let img_2x = image::load_from_memory(&png_2x).expect("decode 2x PNG");
        let ratio = img_2x.width() as f64 / img_2x.height() as f64;
        assert!(
            (ratio - 16.0 / 9.0).abs() < 0.04,
            "2x PNG must preserve 16:9 FreeSize aspect: {}x{}",
            img_2x.width(),
            img_2x.height()
        );
        let png_3x = SheetApp::render_chart_png_bytes(
            app.wb.sheet(0),
            &app.wb.sheet(0).charts[ci],
            288,
            app.wb.date_system,
        )
            .expect("render 3x PNG");
        let img_3x = image::load_from_memory(&png_3x).expect("decode 3x PNG");
        assert!(img_3x.width() > img_2x.width());

        // 6) 跨表复制粘贴（Ctrl+C / Ctrl+V）与跨表原子移动（单步可撤销回原表）
        assert!(app.copy_chart_at(ci, false));
        app.switch_sheet_view(1);
        assert!(app.paste_chart_clipboard());
        assert_eq!(app.wb.sheet(1).charts.len(), 1);
        assert!(
            app.wb.sheet(1).charts[0].source_range.contains('!'),
            "cross-sheet pasted chart must keep qualified sheet reference"
        );
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(1).charts.is_empty());

        app.switch_sheet_view(0);
        let before_s0 = app.wb.sheet(0).charts.len();
        assert!(app.move_chart_to_sheet(ci, 1));
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.wb.sheet(0).charts.len(), before_s0 - 1);
        assert_eq!(app.wb.sheet(1).charts.len(), 1);
        assert!(app.apply_undo(false), "undo move chart: {}", app.status);
        assert_eq!(app.wb.sheet(0).charts.len(), before_s0);
        assert!(app.wb.sheet(1).charts.is_empty());

        // 6b) 移动到新工作表：append tab 切换焦点后仍必须从原源工作表移出图表，并支持撤销还原
        app.switch_sheet_view(0);
        let sheets_before_new = app.wb.sheets.len();
        assert!(
            app.move_chart_to_new_sheet(ci),
            "move_chart_to_new_sheet must move chart from original source sheet: {}",
            app.status
        );
        assert_eq!(app.wb.sheets.len(), sheets_before_new + 1);
        let new_sheet_idx = app.wb.sheets.len() - 1;
        assert_eq!(app.sheet_idx, new_sheet_idx);
        assert_eq!(app.wb.sheet(0).charts.len(), before_s0 - 1);
        assert_eq!(app.wb.sheet(new_sheet_idx).charts.len(), 1);
        assert!(
            app.wb.sheet(new_sheet_idx).charts[0]
                .source_range
                .contains('!'),
            "moved chart on new sheet must keep qualified source sheet reference"
        );
        assert!(app.apply_undo(false), "undo move chart to new sheet: {}", app.status);
        assert_eq!(app.wb.sheet(0).charts.len(), before_s0);
        assert!(app.wb.sheet(new_sheet_idx).charts.is_empty());
        assert!(app.apply_undo(false), "undo append chart sheet: {}", app.status);
        assert_eq!(app.wb.sheets.len(), sheets_before_new);

        // 7) 保护工作表与只读 ChartEx 拒绝内容修改且不留脏态
        app.switch_sheet_view(0);
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        let undo_before = app.undo.depth();
        app.apply_chart_ctx_action(0, A::SetBgColor([255, 0, 0]));
        assert_eq!(app.undo.depth(), undo_before, "protected sheet must block fill edit");
        assert!(!app.move_chart_to_sheet(0, 1), "protected sheet must block cross-sheet move");
        app.wb.sheet_mut(0).protection = None;
    }

    #[test]
    fn applying_chart_data_keeps_series_formatting_and_undo() {
        let _env = TestEnv::new("chart-apply-source");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);
        let sheet = app.wb.sheet(0);
        let mut chart = build_smart_chart(
            sheet, &sheet.name, (0, 0, 3, 2), "Sales", ChartKind::Combo,
            false, Some(&app.wb.styles), app.wb.date_system,
        );
        let series = &mut chart.series[0];
        series.kind = Some(ChartKind::Line);
        series.secondary = true;
        series.trendlines.push(Trendline::default());
        series.error_bars = Some(ErrorBar { kind: ErrorBarKind::Fixed(10.0), ..Default::default() });
        series.dash = LineDash::DashDot;
        series.line_width = 3.5;
        series.marker = MarkerStyle::Diamond;
        series.point_colors.push((1, [35, 77, 156]));
        chart.series[1].secondary = false;
        let original = chart.series.clone();
        let ci = app.insert_chart_in_memory(chart).unwrap();
        app.chart_studio.active_tab = ChartStudioTab::Data;
        let frame = |app: &mut SheetApp, events| {
            ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 960.0))),
                events,
                ..Default::default()
            }, |ctx| app.draw_chart_studio_sidebar(ctx))
        };
        for _ in 0..3 { frame(&mut app, vec![]); }
        let out = frame(&mut app, vec![]);
        let mut texts = vec![];
        for shape in &out.shapes {
            collect_text_rects(std::slice::from_ref(&shape.shape), &mut texts);
        }
        let pos = texts.iter().find(|(t, _)| t == pick("应用", "Apply")).unwrap().1.center();
        let apply = |app: &mut SheetApp| {
            frame(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                frame(app, vec![egui::Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
                }]);
            }
        };
        app.chart_studio.source_edit_buf = "A1:C5".into();
        apply(&mut app);
        let changed = &app.wb.sheet(0).charts[ci].series[0];
        assert_eq!(changed.vals.len(), 4);
        assert_eq!(changed.vals[3], 21000.0);
        assert!(changed.val_ref.ends_with("$B$5"));
        assert_eq!(changed.kind, Some(ChartKind::Line));
        assert!(changed.secondary);
        assert!(!app.wb.sheet(0).charts[ci].series[1].secondary);
        assert_eq!(changed.trendlines, original[0].trendlines);
        assert_eq!(changed.error_bars, original[0].error_bars);
        assert_eq!(changed.dash, original[0].dash);
        assert_eq!(changed.marker, original[0].marker);
        assert_eq!(changed.line_width, original[0].line_width);
        assert_eq!(changed.point_colors, original[0].point_colors);
        let depth = app.undo.depth();
        apply(&mut app);
        assert_eq!(app.undo.depth(), depth);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).charts[ci].series, original);
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).charts[ci].series[0].vals.len(), 4);
        let path = _env.path("rebound.xlsx");
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        let rebound = reopened.sheet(0).charts[ci].series.iter()
            .find(|s| s.val_ref.ends_with("$B$5")).unwrap();
        assert_eq!(rebound.trendlines.len(), 1);
        assert!(rebound.error_bars.is_some());
        assert!(rebound.secondary);
        assert_eq!(rebound.dash, LineDash::DashDot);
        let after = app.wb.sheet(0).charts[ci].clone();
        let depth = app.undo.depth();
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        frame(&mut app, vec![]);
        app.chart_studio.source_edit_buf = "A1:C3".into();
        apply(&mut app);
        assert_eq!(app.wb.sheet(0).charts[ci], after);
        assert_eq!(app.undo.depth(), depth);
    }

    #[test]
    fn chart_controls_follow_the_renderer_for_bars_pies_and_category_axes() {
        let _env = TestEnv::new("chart-control-support");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);
        let sheet = app.wb.sheet(0);
        let chart = build_smart_chart(
            sheet, &sheet.name, (0, 0, 4, 2), "Sales", ChartKind::Bar,
            false, Some(&app.wb.styles), app.wb.date_system,
        );
        let ci = app.insert_chart_in_memory(chart).unwrap();
        assert!(!app.ctl_state("ChartToggleTrendline").enabled);
        let depth = app.undo.depth();
        app.ribbon_action("ChartToggleTrendline", &ctx);
        assert_eq!(app.undo.depth(), depth);
        assert!(app.wb.sheet(0).charts[ci].series[0].trendlines.is_empty());
        let tab_text = |app: &mut SheetApp, kind, tab| {
            app.wb.sheet_mut(0).charts[ci].kind = kind;
            app.chart_studio.active_tab = tab;
            app.chart_studio.axis_tab = ChartAxisTab::X;
            let mut out = egui::FullOutput::default();
            for _ in 0..3 {
                out = ctx.run(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 1800.0))),
                    ..Default::default()
                }, |ctx| app.draw_chart_studio_sidebar(ctx));
            }
            let mut texts = vec![];
            for shape in &out.shapes {
                collect_text_rects(std::slice::from_ref(&shape.shape), &mut texts);
            }
            texts.into_iter().map(|(s, _)| s).collect::<Vec<_>>().join("\n")
        };
        let bar = tab_text(&mut app, ChartKind::Bar, ChartStudioTab::Analytics);
        assert!(bar.contains(pick("导出与管理", "Export & Manage")));
        assert!(!bar.contains(pick("+ 添加", "+ Add")));
        assert!(!bar.contains(pick("误差线", "Error Bars")));
        let pie = tab_text(&mut app, ChartKind::Pie, ChartStudioTab::Analytics);
        assert!(!pie.contains(pick("+ 均值线", "+ Mean")));
        let column = tab_text(&mut app, ChartKind::Column, ChartStudioTab::Axes);
        assert!(column.contains(pick("隐藏该坐标轴", "Hide axis")));
        assert!(!column.contains(pick("刻度范围与步长", "Bounds & Units")));
        assert!(!column.contains(pick("数字格式", "Number Format")));
        let scatter = tab_text(&mut app, ChartKind::Scatter, ChartStudioTab::Axes);
        assert!(scatter.contains(pick("刻度范围与步长", "Bounds & Units")));
        assert!(scatter.contains(pick("数字格式", "Number Format")));
    }

    #[test]
    fn chart_studio_sidebar_polish_keeps_spaced_single_line_layout_and_square_checkboxes() {
        let _env = TestEnv::new("chart-studio-sidebar-polish");
        crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        seed_sales_sheet(&mut app);

        let mut combo = build_smart_chart(
            app.wb.sheet(0),
            &app.wb.sheet(0).name,
            (0, 0, 4, 2),
            "经营分析",
            ChartKind::Combo,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        combo.series[0].name = "检查说明".into();
        let ci = app.insert_chart_in_memory(combo).expect("insert combo chart");
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::ChartStudio);

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 960.0))),
            ..Default::default()
        };

        let run_tab = |ctx: &egui::Context,
                       app: &mut SheetApp,
                       tab: ChartStudioTab|
         -> (Vec<(String, Rect, usize)>, Vec<(Rect, egui::CornerRadius)>) {
            app.chart_studio.active_tab = tab;
            let mut out = egui::FullOutput::default();
            for _ in 0..3 {
                out = ctx.run(raw.clone(), |ctx| {
                    app.draw_chart_studio_sidebar(ctx);
                });
            }
            fn walk(
                shapes: &[egui::epaint::Shape],
                texts: &mut Vec<(String, Rect, usize)>,
                rects: &mut Vec<(Rect, egui::CornerRadius)>,
            ) {
                for s in shapes {
                    match s {
                        egui::epaint::Shape::Text(t) => {
                            let r = Rect::from_min_size(t.pos, t.galley.size());
                            texts.push((t.galley.text().to_owned(), r, t.galley.rows.len()));
                        }
                        egui::epaint::Shape::Rect(r) => {
                            rects.push((r.rect, r.corner_radius));
                        }
                        egui::epaint::Shape::Vec(v) => walk(v, texts, rects),
                        _ => {}
                    }
                }
            }
            let mut texts = Vec::new();
            let mut rects = Vec::new();
            for cs in &out.shapes {
                walk(std::slice::from_ref(&cs.shape), &mut texts, &mut rects);
            }
            (texts, rects)
        };

        let click_at = |ctx: &egui::Context, app: &mut SheetApp, pos: Pos2| {
            for evs in [
                vec![egui::Event::PointerMoved(pos)],
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ] {
                let mut r = raw.clone();
                r.events = evs;
                let _ = ctx.run(r, |ctx| app.draw_chart_studio_sidebar(ctx));
            }
        };

        // 1) 分析页：验证零断字折行、2x2 预设对齐、底部双排操作按钮、方圆角复选框与真实点击交互
        let (texts, rects) = run_tab(&ctx, &mut app, ChartStudioTab::Analytics);
        let find_text = |needle: &str| -> (Rect, usize) {
            texts
                .iter()
                .find(|(t, _, _)| t == needle)
                .map(|(_, r, rows)| (*r, *rows))
                .unwrap_or_else(|| {
                    panic!(
                        "missing text `{needle}` in Analytics tab; got: {:?}",
                        texts.iter().map(|(t, _, _)| t.as_str()).collect::<Vec<_>>()
                    )
                })
        };

        // 所有按钮文案必须单行显示（不得出现「+ 最大\n值线」「删除图\n表」）。
        for btn_lbl in [
            "+ 均值线",
            "+ 中位数",
            "+ ±1σ 波动带",
            "+ 最大值线",
            "+ 添加",
            "+ 常量线",
            "+ 警示带",
            "导出高清 SVG…",
            "复制图表",
            "删除图表",
        ] {
            let (r, rows) = find_text(btn_lbl);
            assert_eq!(rows, 1, "button `{btn_lbl}` must stay single-line, got {rows} rows ({r:?})");
        }

        // 2×2 参考线快捷预设：上排齐平、下排在下且水平/垂直均有间隙。
        let (r_mean, _) = find_text("+ 均值线");
        let (r_med, _) = find_text("+ 中位数");
        let (r_std, _) = find_text("+ ±1σ 波动带");
        let (r_max, _) = find_text("+ 最大值线");
        assert!((r_mean.center().y - r_med.center().y).abs() < 2.0, "top preset row misaligned");
        assert!((r_std.center().y - r_max.center().y).abs() < 2.0, "bottom preset row misaligned");
        assert!(r_std.top() > r_mean.bottom() + 6.0, "preset rows need vertical gap");
        assert!(r_med.left() > r_mean.right() + 12.0, "preset columns need horizontal separation");

        // 导出与管理：主按钮独占上行，复制/删除等高并排在下行。
        let (r_svg, _) = find_text("导出高清 SVG…");
        let (r_dup, _) = find_text("复制图表");
        let (r_del, _) = find_text("删除图表");
        assert!(r_dup.top() > r_svg.bottom() + 6.0, "secondary/danger row must sit below Export SVG");
        assert!((r_dup.center().y - r_del.center().y).abs() < 2.0, "Duplicate and Delete must share one row");
        assert!(r_del.left() > r_dup.right() + 12.0, "Duplicate and Delete must have clear horizontal gap");

        // 表单标签与控件之间恢复正常间距（不得因 item_spacing = ZERO 粘连）。
        let (r_ser_lbl, _) = find_text("目标系列");
        let (r_ser_val, _) = find_text("检查说明");
        assert!(
            r_ser_val.left() > r_ser_lbl.right() + 4.0,
            "form label and combo must not touch at 0px gap: lbl={r_ser_lbl:?}, val={r_ser_val:?}"
        );

        // 复选框指示框必须为 14×14 方圆角（radius=3），不得退化为 6px 圆形单选框。
        let square_boxes: Vec<_> = rects
            .iter()
            .filter(|(r, _)| (r.width() - 14.0).abs() < 0.5 && (r.height() - 14.0).abs() < 0.5)
            .collect();
        assert!(
            square_boxes.len() >= 4,
            "Analytics tab must render >=4 Fluent square checkboxes, got {}",
            square_boxes.len()
        );
        for (r, cr) in &square_boxes {
            assert_eq!(
                *cr,
                egui::CornerRadius::same(3),
                "checkbox box {r:?} must use 3px square corners, not pill/circle {cr:?}"
            );
        }

        // 真实指针点击交互：勾选「自动高亮极值点」、点击「+ 最大值线」与「+ 添加」，均可撤销。
        let (r_ext, _) = find_text("自动高亮极值点 (Max / Min)");
        assert!(!app.wb.sheet(0).charts[ci].analytics.highlight_extrema);
        click_at(&ctx, &mut app, r_ext.center());
        assert!(app.wb.sheet(0).charts[ci].analytics.highlight_extrema);

        click_at(&ctx, &mut app, r_max.center());
        assert!(
            app.wb.sheet(0).charts[ci]
                .ref_lines
                .iter()
                .any(|rl| matches!(rl.mode, RefLineMode::Max)),
            "clicking + 最大值线 must add a Max reference line"
        );
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).charts[ci].ref_lines.is_empty());

        let (r_add_tl, _) = find_text("+ 添加");
        click_at(&ctx, &mut app, r_add_tl.center());
        assert_eq!(app.wb.sheet(0).charts[ci].series[0].trendlines.len(), 1);
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).charts[ci].series[0].trendlines.is_empty());

        // 2) 依次切过其余 4 个页签（外观/数据/坐标轴/标签），确认均正常渲染且使用方圆角复选框
        for tab in [
            ChartStudioTab::Style,
            ChartStudioTab::Data,
            ChartStudioTab::Axes,
            ChartStudioTab::Labels,
        ] {
            let (_t, tab_rects) = run_tab(&ctx, &mut app, tab);
            let boxes: Vec<_> = tab_rects
                .iter()
                .filter(|(r, _)| (r.width() - 14.0).abs() < 0.5 && (r.height() - 14.0).abs() < 0.5)
                .collect();
            assert!(
                !boxes.is_empty(),
                "tab {tab:?} must render Fluent square checkboxes"
            );
            for (r, cr) in boxes {
                assert_eq!(*cr, egui::CornerRadius::same(3), "tab {tab:?} checkbox {r:?}");
            }
        }
    }

    #[test]
    fn ocr_chart_ui_guards_unknown_radar_dynamic_titles_pivot_wizard_and_row_col() {
        let _env = TestEnv::new("ocr-chart-ui-guards");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;

        // 1) C-5: duplicate / copy / paste reject ChartKind::Unknown cleanly without creating empty-part Unknown charts.
        app.wb.sheet_mut(0).charts.push(Chart {
            kind: ChartKind::Unknown,
            title: "StockChart".into(),
            part: "xl/charts/chart1.xml".into(),
            ..Chart::default()
        });
        app.duplicate_chart_at(0);
        assert_eq!(app.wb.sheet(0).charts.len(), 1, "Unknown chart must not be duplicated");
        assert!(app.copy_chart_at(0, false));
        assert!(app.clipboard.chart_clip_obj.is_none(), "Unknown chart must not enter clipboard");
        app.clipboard.chart_clip_obj = Some(Box::new((
            app.doc_uid, app.wb.sheet(0).identity(), "Sheet1".into(),
            Chart { kind: ChartKind::Unknown, ..Chart::default() }, false,
        )));
        assert!(app.paste_chart_clipboard());
        assert_eq!(app.wb.sheet(0).charts.len(), 1, "Unknown chart must not be pasted");

        // 2) H-6: Radar capability gates exclude trendlines, error bars, and smooth; Area allows trendlines/error bars.
        assert!(!crate::chart_ctx_menu::trendline_capable_kind(ChartKind::Radar));
        assert!(!crate::chart_ctx_menu::error_bars_capable_kind(ChartKind::Radar));
        assert!(!crate::chart_ctx_menu::smooth_capable_kind(ChartKind::Radar));
        assert!(crate::chart_ctx_menu::trendline_capable_kind(ChartKind::Area));
        assert!(crate::chart_ctx_menu::error_bars_capable_kind(ChartKind::Area));
        app.wb.sheet_mut(0).charts.push(Chart {
            kind: ChartKind::Radar,
            series: vec![Series { name: "R".into(), cats: vec!["A".into()], vals: vec![1.0], ..Series::default() }],
            ..Chart::default()
        });
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(1));
        app.toggle_selected_chart_trendline();
        assert!(
            app.wb.sheet(0).charts[1].series[0].trendlines.is_empty(),
            "toggle_selected_chart_trendline must not add trendline to Radar"
        );

        // 3) H-5: sync_live_charts tracks dynamic title_ref and axis title_ref edits.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("TitleV1".into()), formula: None });
            sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("YAxisV1".into()), formula: None });
            sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("A".into()), formula: None });
            sh.set(1, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(10.0), formula: None });
            let mut dyn_ch = Chart {
                kind: ChartKind::Column,
                title_ref: "Sheet1!$A$1".into(),
                series: vec![Series {
                    cat_ref: "Sheet1!$A$2:$A$2".into(),
                    val_ref: "Sheet1!$B$2:$B$2".into(),
                    ..Series::default()
                }],
                ..Chart::default()
            };
            dyn_ch.y_axis.title_ref = "Sheet1!$B$1".into();
            sh.charts.push(dyn_ch);
        }
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(app.wb.sheet(0).charts[2].title, "TitleV1");
        assert_eq!(app.wb.sheet(0).charts[2].y_axis.title, "YAxisV1");

        // Edit ONLY the title_ref cells (data cells untouched) -> fast-path range diff MUST still refresh titles!
        app.wb.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("TitleV2".into()), formula: None });
        app.wb.sheet_mut(0).set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("YAxisV2".into()), formula: None });
        app.doc_gen += 1;
        app.sync_live_charts();
        assert_eq!(app.wb.sheet(0).charts[2].title, "TitleV2");
        assert_eq!(app.wb.sheet(0).charts[2].y_axis.title, "YAxisV2");

        // 4) H-11 & M-9: open_chart_create_wizard on a PivotTable uses pivot_chart(...) and
        //    switch_selected_chart_row_col rejects linked PivotCharts cleanly.
        let mut p_app = SheetApp::new_with_context(&ctx, None);
        p_app.seed_pivot_demo_workbook();
        p_app.workspace.show_start = false;
        p_app.workspace.has_open_workbook = true;
        let p0 = p_app.wb.pivots[0].clone();
        p_app.sheet_idx = p0.target_sheet;
        p_app.sel = (p0.rect.0 + 1, p0.rect.1);
        p_app.sel_end = p_app.sel;
        p_app.open_chart_create_wizard(Some(ChartKind::Column));
        let wiz = p_app.chart_studio.wizard.take().expect("wizard opened on pivot");
        assert!(wiz.pivot_id == Some(p0.id));
        assert!(!wiz.pivot_source.is_empty());
        let expected_pc = crate::pivot_ui::pivot_chart(
            &p0,
            p_app.wb.sheet(p0.target_sheet),
            &p_app.wb.styles,
            p_app.wb.date_system,
            ChartKind::Column,
        )
        .expect("pivot_chart");
        assert_eq!(
            wiz.preview_chart.series.len(),
            expected_pc.series.len(),
            "wizard preview must match pivot_chart() series, not raw build_smart_chart"
        );
        let ci = p_app.insert_chart_in_memory(wiz.preview_chart).expect("insert pivot chart");
        let before_series = p_app.wb.sheet(p0.target_sheet).charts[ci].series.clone();
        p_app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
        p_app.switch_selected_chart_row_col();
        assert_eq!(
            p_app.wb.sheet(p0.target_sheet).charts[ci].series,
            before_series,
            "switch_selected_chart_row_col must not corrupt a linked PivotChart"
        );
    }
}

#[cfg(test)]
mod m4x18;

#[cfg(test)]
mod range_picker_tests;

#[cfg(test)]
mod m5p2c_q;
