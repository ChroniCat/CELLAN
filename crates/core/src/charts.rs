//! 图表核心模型、OOXML / chartEx / CELLAN 扩展解析与实时数据源刷新引擎。
//!
//! - 完整支持 22 种现代与财务专业图表（柱/堆积/100%堆积、条形/堆积/100%堆积、折线/堆积、面积/堆积/100%堆积、
//!   饼图、圆环图、散点图、气泡图、雷达图、自由组合图、财务瀑布图、转化漏斗图、矩形树图、直方图/帕累托、箱线图）。
//! - 原生解析趋势线、误差线、主/次坐标轴范围与格式、对数轴、反转轴、平滑线、标记点、空值策略、圆环内径与饼图起始角。
//! - 支持标准 OOXML `<c:extLst>` 扩展持久化（财务参考线/警示带、出版配色主题、副标题、极值标注、中心 KPI 等）。
//! - 数据刷新支持纵向列系列与横向行系列、跨工作表引用、筛选隐藏行过滤（`plot_vis_only`）以及空值 `NaN` 槽位对齐。

use crate::model::Sheet;
use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChartKind {
    #[default]
    Column,
    ColumnStacked,
    ColumnStacked100,
    Bar,
    BarStacked,
    BarStacked100,
    Line,
    LineStacked,
    Area,
    AreaStacked,
    AreaStacked100,
    Pie,
    Doughnut,
    Scatter,
    Bubble,
    Radar,
    /// 自由组合图：各系列可独立设置图型（柱/线/面积/散点）与主/次纵轴
    Combo,
    /// 财务瀑布图 / 损益桥图
    Waterfall,
    /// 转化漏斗图
    Funnel,
    /// 矩形树图（Squarified Treemap）
    Treemap,
    /// 直方图（支持自动分箱 + 帕累托累积百分比线）
    Histogram,
    /// 箱线图（四分位数 + 均值 + 离群点）
    BoxWhisker,
    /// 本应用不建模的外部高级/3D 图种：无损保留原部件并显示占位
    Unknown,
}

impl ChartKind {
    pub fn label(&self) -> &'static str {
        match self {
            ChartKind::Column => "柱状图",
            ChartKind::ColumnStacked => "堆积柱状图",
            ChartKind::ColumnStacked100 => "百分比堆积柱图",
            ChartKind::Bar => "条形图",
            ChartKind::BarStacked => "堆积条形图",
            ChartKind::BarStacked100 => "百分比堆积条图",
            ChartKind::Line => "折线图",
            ChartKind::LineStacked => "堆积折线图",
            ChartKind::Area => "面积图",
            ChartKind::AreaStacked => "堆积面积图",
            ChartKind::AreaStacked100 => "百分比堆积面积",
            ChartKind::Pie => "饼图",
            ChartKind::Doughnut => "圆环图",
            ChartKind::Scatter => "散点图",
            ChartKind::Bubble => "气泡图",
            ChartKind::Radar => "雷达图",
            ChartKind::Combo => "组合图",
            ChartKind::Waterfall => "瀑布图",
            ChartKind::Funnel => "转化漏斗图",
            ChartKind::Treemap => "矩形树图",
            ChartKind::Histogram => "直方图",
            ChartKind::BoxWhisker => "箱线图",
            ChartKind::Unknown => "高级/未知图表",
        }
    }

    pub fn category(&self) -> &'static str {
        match self {
            ChartKind::Column
            | ChartKind::ColumnStacked
            | ChartKind::ColumnStacked100
            | ChartKind::Bar
            | ChartKind::BarStacked
            | ChartKind::BarStacked100 => "柱形与条形",
            ChartKind::Line
            | ChartKind::LineStacked
            | ChartKind::Area
            | ChartKind::AreaStacked
            | ChartKind::AreaStacked100 => "折线与面积",
            ChartKind::Pie | ChartKind::Doughnut | ChartKind::Treemap | ChartKind::Funnel => {
                "占比与漏斗"
            }
            ChartKind::Scatter
            | ChartKind::Bubble
            | ChartKind::Histogram
            | ChartKind::BoxWhisker
            | ChartKind::Radar => "统计与相关",
            ChartKind::Waterfall | ChartKind::Combo | ChartKind::Unknown => "组合与瀑布",
        }
    }

    pub const fn all_creatable() -> &'static [ChartKind] {
        &[
            ChartKind::Column,
            ChartKind::ColumnStacked,
            ChartKind::ColumnStacked100,
            ChartKind::Bar,
            ChartKind::BarStacked,
            ChartKind::BarStacked100,
            ChartKind::Line,
            ChartKind::LineStacked,
            ChartKind::Area,
            ChartKind::AreaStacked,
            ChartKind::AreaStacked100,
            ChartKind::Combo,
            ChartKind::Waterfall,
            ChartKind::Pie,
            ChartKind::Doughnut,
            ChartKind::Funnel,
            ChartKind::Treemap,
            ChartKind::Scatter,
            ChartKind::Bubble,
            ChartKind::Histogram,
            ChartKind::BoxWhisker,
            ChartKind::Radar,
        ]
    }

    pub fn is_horizontal(self) -> bool {
        matches!(
            self,
            ChartKind::Bar | ChartKind::BarStacked | ChartKind::BarStacked100
        )
    }

    pub fn is_stacked(self) -> bool {
        matches!(
            self,
            ChartKind::ColumnStacked
                | ChartKind::ColumnStacked100
                | ChartKind::BarStacked
                | ChartKind::BarStacked100
                | ChartKind::LineStacked
                | ChartKind::AreaStacked
                | ChartKind::AreaStacked100
        )
    }

    pub fn is_percent_stacked(self) -> bool {
        matches!(
            self,
            ChartKind::ColumnStacked100 | ChartKind::BarStacked100 | ChartKind::AreaStacked100
        )
    }

    pub fn is_cartesian(self) -> bool {
        matches!(
            self,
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
                | ChartKind::Waterfall
                | ChartKind::Histogram
                | ChartKind::BoxWhisker
        )
    }

    pub fn ext_code(self) -> &'static str {
        match self {
            ChartKind::Column => "column",
            ChartKind::ColumnStacked => "columnStacked",
            ChartKind::ColumnStacked100 => "columnStacked100",
            ChartKind::Bar => "bar",
            ChartKind::BarStacked => "barStacked",
            ChartKind::BarStacked100 => "barStacked100",
            ChartKind::Line => "line",
            ChartKind::LineStacked => "lineStacked",
            ChartKind::Area => "area",
            ChartKind::AreaStacked => "areaStacked",
            ChartKind::AreaStacked100 => "areaStacked100",
            ChartKind::Pie => "pie",
            ChartKind::Doughnut => "doughnut",
            ChartKind::Scatter => "scatter",
            ChartKind::Bubble => "bubble",
            ChartKind::Radar => "radar",
            ChartKind::Combo => "combo",
            ChartKind::Waterfall => "waterfall",
            ChartKind::Funnel => "funnel",
            ChartKind::Treemap => "treemap",
            ChartKind::Histogram => "histogram",
            ChartKind::BoxWhisker => "boxWhisker",
            ChartKind::Unknown => "unknown",
        }
    }

    pub fn from_ext_code(code: &str) -> Option<ChartKind> {
        Some(match code {
            "column" => ChartKind::Column,
            "columnStacked" => ChartKind::ColumnStacked,
            "columnStacked100" => ChartKind::ColumnStacked100,
            "bar" => ChartKind::Bar,
            "barStacked" => ChartKind::BarStacked,
            "barStacked100" => ChartKind::BarStacked100,
            "line" => ChartKind::Line,
            "lineStacked" => ChartKind::LineStacked,
            "area" => ChartKind::Area,
            "areaStacked" => ChartKind::AreaStacked,
            "areaStacked100" => ChartKind::AreaStacked100,
            "pie" => ChartKind::Pie,
            "doughnut" => ChartKind::Doughnut,
            "scatter" => ChartKind::Scatter,
            "bubble" => ChartKind::Bubble,
            "radar" => ChartKind::Radar,
            "combo" => ChartKind::Combo,
            "waterfall" => ChartKind::Waterfall,
            "funnel" => ChartKind::Funnel,
            "treemap" => ChartKind::Treemap,
            "histogram" => ChartKind::Histogram,
            "boxWhisker" => ChartKind::BoxWhisker,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChartThemeId {
    #[default]
    CellanModern,
    Financial,
    Executive,
    Morandi,
    ColorblindSafe,
    DarkBi,
    Monochrome,
    OfficeClassic,
}

impl ChartThemeId {
    pub const fn all() -> &'static [ChartThemeId] {
        &[
            ChartThemeId::CellanModern,
            ChartThemeId::Financial,
            ChartThemeId::Executive,
            ChartThemeId::Morandi,
            ChartThemeId::ColorblindSafe,
            ChartThemeId::DarkBi,
            ChartThemeId::Monochrome,
            ChartThemeId::OfficeClassic,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            ChartThemeId::CellanModern => "现代商务",
            ChartThemeId::Financial => "金融研报",
            ChartThemeId::Executive => "深蓝高管",
            ChartThemeId::Morandi => "莫兰迪雅灰",
            ChartThemeId::ColorblindSafe => "色盲友好",
            ChartThemeId::DarkBi => "暗夜大屏",
            ChartThemeId::Monochrome => "极简灰度",
            ChartThemeId::OfficeClassic => "经典 Office",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            ChartThemeId::CellanModern => "cellanModern",
            ChartThemeId::Financial => "financial",
            ChartThemeId::Executive => "executive",
            ChartThemeId::Morandi => "morandi",
            ChartThemeId::ColorblindSafe => "colorblindSafe",
            ChartThemeId::DarkBi => "darkBi",
            ChartThemeId::Monochrome => "monochrome",
            ChartThemeId::OfficeClassic => "officeClassic",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "financial" => ChartThemeId::Financial,
            "executive" => ChartThemeId::Executive,
            "morandi" => ChartThemeId::Morandi,
            "colorblindSafe" => ChartThemeId::ColorblindSafe,
            "darkBi" => ChartThemeId::DarkBi,
            "monochrome" => ChartThemeId::Monochrome,
            "officeClassic" => ChartThemeId::OfficeClassic,
            _ => ChartThemeId::CellanModern,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MarkerStyle {
    #[default]
    Auto,
    None,
    Circle,
    Square,
    Diamond,
    Triangle,
}

impl MarkerStyle {
    pub fn label(self) -> &'static str {
        match self {
            MarkerStyle::Auto => "自动",
            MarkerStyle::None => "无标记",
            MarkerStyle::Circle => "圆形",
            MarkerStyle::Square => "方形",
            MarkerStyle::Diamond => "菱形",
            MarkerStyle::Triangle => "三角",
        }
    }

    pub fn ooxml_val(self) -> &'static str {
        match self {
            MarkerStyle::Auto => "auto",
            MarkerStyle::None => "none",
            MarkerStyle::Circle => "circle",
            MarkerStyle::Square => "square",
            MarkerStyle::Diamond => "diamond",
            MarkerStyle::Triangle => "triangle",
        }
    }

    pub fn from_ooxml(s: &str) -> Self {
        match s {
            "none" => MarkerStyle::None,
            "circle" | "dot" => MarkerStyle::Circle,
            "square" => MarkerStyle::Square,
            "diamond" => MarkerStyle::Diamond,
            "triangle" => MarkerStyle::Triangle,
            _ => MarkerStyle::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum LineDash {
    #[default]
    Solid,
    Dash,
    Dot,
    DashDot,
}

impl LineDash {
    pub fn label(self) -> &'static str {
        match self {
            LineDash::Solid => "实线",
            LineDash::Dash => "虚线",
            LineDash::Dot => "点线",
            LineDash::DashDot => "点划线",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            LineDash::Solid => "solid",
            LineDash::Dash => "dash",
            LineDash::Dot => "sysDot",
            LineDash::DashDot => "dashDot",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s {
            "dash" | "lgDash" | "sysDash" => LineDash::Dash,
            "dot" | "sysDot" => LineDash::Dot,
            "dashDot" | "lgDashDot" | "sysDashDot" => LineDash::DashDot,
            _ => LineDash::Solid,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum BlankPolicy {
    #[default]
    Gap,
    Zero,
    Span,
}

impl BlankPolicy {
    pub fn label(self) -> &'static str {
        match self {
            BlankPolicy::Gap => "空距断开",
            BlankPolicy::Zero => "按 0 绘制",
            BlankPolicy::Span => "直线连接",
        }
    }

    pub fn ooxml_val(self) -> &'static str {
        match self {
            BlankPolicy::Gap => "gap",
            BlankPolicy::Zero => "zero",
            BlankPolicy::Span => "span",
        }
    }

    pub fn from_ooxml(s: &str) -> Self {
        match s {
            "zero" => BlankPolicy::Zero,
            "span" => BlankPolicy::Span,
            _ => BlankPolicy::Gap,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TrendlineKind {
    Linear,
    Polynomial(u8),
    Exponential,
    Logarithmic,
    Power,
    MovingAverage(u8),
}

impl Default for TrendlineKind {
    fn default() -> Self {
        Self::Linear
    }
}

impl TrendlineKind {
    pub fn label(self) -> &'static str {
        match self {
            TrendlineKind::Linear => "线性趋势",
            TrendlineKind::Polynomial(_) => "多项式回归",
            TrendlineKind::Exponential => "指数拟合",
            TrendlineKind::Logarithmic => "对数拟合",
            TrendlineKind::Power => "幂函数拟合",
            TrendlineKind::MovingAverage(_) => "移动平均",
        }
    }
}

#[inline]
fn f64_eq(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

#[inline]
fn opt_f64_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => f64_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

#[inline]
fn f64_slice_eq(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(&x, &y)| f64_eq(x, y))
}

#[inline]
fn f32_eq(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Trendline {
    pub kind: TrendlineKind,
    pub name: String,
    pub forward: f64,
    pub backward: f64,
    pub show_equation: bool,
    pub show_r2: bool,
    pub color: Option<[u8; 3]>,
    pub dash: LineDash,
}

impl PartialEq for Trendline {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            kind,
            name,
            forward,
            backward,
            show_equation,
            show_r2,
            color,
            dash,
        } = self;
        *kind == other.kind
            && *name == other.name
            && f64_eq(*forward, other.forward)
            && f64_eq(*backward, other.backward)
            && *show_equation == other.show_equation
            && *show_r2 == other.show_r2
            && *color == other.color
            && *dash == other.dash
    }
}

impl Default for Trendline {
    fn default() -> Self {
        Self {
            kind: TrendlineKind::Linear,
            name: String::new(),
            forward: 0.0,
            backward: 0.0,
            show_equation: true,
            show_r2: true,
            color: None,
            dash: LineDash::Dash,
        }
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum ErrorBarKind {
    Fixed(f64),
    Percent(f64),
    StdDev(f64),
    StdErr,
}

impl PartialEq for ErrorBarKind {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Fixed(a), Self::Fixed(b))
            | (Self::Percent(a), Self::Percent(b))
            | (Self::StdDev(a), Self::StdDev(b)) => f64_eq(a, b),
            (Self::StdErr, Self::StdErr) => true,
            _ => false,
        }
    }
}

impl Default for ErrorBarKind {
    fn default() -> Self {
        Self::StdErr
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ErrorBarDir {
    #[default]
    Both,
    Plus,
    Minus,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ErrorBar {
    pub kind: ErrorBarKind,
    pub dir: ErrorBarDir,
    pub color: Option<[u8; 3]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RefLineAxis {
    #[default]
    YPrimary,
    YSecondary,
    X,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum RefLineMode {
    Fixed(f64),
    Mean,
    Median,
    Min,
    Max,
    Percentile(f64),
    Band { low: f64, high: f64 },
    StdDevBand,
}

impl PartialEq for RefLineMode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Fixed(a), Self::Fixed(b)) | (Self::Percentile(a), Self::Percentile(b)) => {
                f64_eq(*a, *b)
            }
            (Self::Band { low: l1, high: h1 }, Self::Band { low: l2, high: h2 }) => {
                f64_eq(*l1, *l2) && f64_eq(*h1, *h2)
            }
            (Self::Mean, Self::Mean)
            | (Self::Median, Self::Median)
            | (Self::Min, Self::Min)
            | (Self::Max, Self::Max)
            | (Self::StdDevBand, Self::StdDevBand) => true,
            _ => false,
        }
    }
}

impl Default for RefLineMode {
    fn default() -> Self {
        Self::Mean
    }
}

impl RefLineMode {
    pub fn label(&self) -> &'static str {
        match self {
            RefLineMode::Fixed(_) => "目标常量线",
            RefLineMode::Mean => "均值参考线",
            RefLineMode::Median => "中位数线",
            RefLineMode::Min => "最小值线",
            RefLineMode::Max => "最大值线",
            RefLineMode::Percentile(_) => "分位参考线",
            RefLineMode::Band { .. } => "目标区间带",
            RefLineMode::StdDevBand => "均值 ±1σ 区间",
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReferenceLine {
    pub label: String,
    pub axis: RefLineAxis,
    pub mode: RefLineMode,
    pub color: [u8; 3],
    pub dash: LineDash,
}

impl Default for ReferenceLine {
    fn default() -> Self {
        Self {
            label: "均值".into(),
            axis: RefLineAxis::YPrimary,
            mode: RefLineMode::Mean,
            color: [220, 76, 62],
            dash: LineDash::Dash,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AxisConfig {
    pub title: String,
    /// 动态坐标轴标题单元格公式引用（`<c:title><c:tx><c:strRef><c:f>` 或 `<cx:axis><cx:title><cx:tx><cx:txData><cx:f>`）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title_ref: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub major_unit: Option<f64>,
    pub log_base: Option<f64>,
    pub reverse: bool,
    pub num_fmt: String,
    pub show_major_grid: bool,
    pub show_minor_grid: bool,
    pub hidden: bool,
    /// 原图使用 `<c:dateAx>`（时间刻度日期轴）而非 `<c:catAx>`
    pub is_date_axis: bool,
    /// `<c:baseTimeUnit val="days|months|years"/>`
    pub base_time_unit: String,
    /// `<c:majorTimeUnit val="days|months|years"/>`
    pub major_time_unit: String,
    /// `<c:minorTimeUnit val="days|months|years"/>`
    pub minor_time_unit: String,
}

impl PartialEq for AxisConfig {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            title,
            title_ref,
            min,
            max,
            major_unit,
            log_base,
            reverse,
            num_fmt,
            show_major_grid,
            show_minor_grid,
            hidden,
            is_date_axis,
            base_time_unit,
            major_time_unit,
            minor_time_unit,
        } = self;
        *title == other.title
            && *title_ref == other.title_ref
            && opt_f64_eq(*min, other.min)
            && opt_f64_eq(*max, other.max)
            && opt_f64_eq(*major_unit, other.major_unit)
            && opt_f64_eq(*log_base, other.log_base)
            && *reverse == other.reverse
            && *num_fmt == other.num_fmt
            && *show_major_grid == other.show_major_grid
            && *show_minor_grid == other.show_minor_grid
            && *hidden == other.hidden
            && *is_date_axis == other.is_date_axis
            && *base_time_unit == other.base_time_unit
            && *major_time_unit == other.major_time_unit
            && *minor_time_unit == other.minor_time_unit
    }
}

impl Default for AxisConfig {
    fn default() -> Self {
        Self {
            title: String::new(),
            title_ref: String::new(),
            min: None,
            max: None,
            major_unit: None,
            log_base: None,
            reverse: false,
            num_fmt: String::new(),
            show_major_grid: true,
            show_minor_grid: false,
            hidden: false,
            is_date_axis: false,
            base_time_unit: String::new(),
            major_time_unit: String::new(),
            minor_time_unit: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AnalyticsOpts {
    pub highlight_extrema: bool,
    pub show_growth_badge: bool,
    pub show_summary_bar: bool,
    pub show_pareto_line: bool,
    pub hist_bins: Option<u32>,
    pub waterfall_totals: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waterfall_deltas: Vec<usize>,
    pub center_kpi_title: String,
    pub show_center_kpi: bool,
}

fn is_false_bool(v: &bool) -> bool {
    !*v
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}

fn is_default_font_scale_pct(v: &u16) -> bool {
    *v == 0 || *v == 100
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ChartStyleOpts {
    pub theme: ChartThemeId,
    pub rounded_bars: bool,
    pub show_card_shadow: bool,
    pub transparent_bg: bool,
    pub gap_width: u16,
    pub hole_size: u8,
    pub first_slice_ang: u16,
    pub pie_explosion: u8,
    pub plot_vis_only: bool,
    pub blank_policy: BlankPolicy,
    pub switch_row_col: bool,
    /// 自定义图表卡片背景填充色（`None` = 跟随配色主题；`transparent_bg == true` 时优先无填充）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_color: Option<[u8; 3]>,
    /// 自定义图表卡片外框轮廓颜色（`None` = 跟随配色主题；`no_border == true` 时优先无轮廓）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_color: Option<[u8; 3]>,
    /// 隐藏图表卡片外框轮廓（对应 OOXML `<c:spPr><a:ln><a:noFill/></a:ln></c:spPr>`）
    #[serde(default, skip_serializing_if = "is_false_bool")]
    pub no_border: bool,
    /// 自定义卡片外框线宽（磅 pt；`0.0` = 跟随主题默认 1px）
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub border_width_pt: f32,
    /// 图表整体字号缩放百分比（`0` 或 `100` = 标准 100%，有效范围 75..=150）
    #[serde(default, skip_serializing_if = "is_default_font_scale_pct")]
    pub font_scale_pct: u16,
}

impl PartialEq for ChartStyleOpts {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            theme,
            rounded_bars,
            show_card_shadow,
            transparent_bg,
            gap_width,
            hole_size,
            first_slice_ang,
            pie_explosion,
            plot_vis_only,
            blank_policy,
            switch_row_col,
            bg_color,
            border_color,
            no_border,
            border_width_pt,
            font_scale_pct,
        } = self;
        *theme == other.theme
            && *rounded_bars == other.rounded_bars
            && *show_card_shadow == other.show_card_shadow
            && *transparent_bg == other.transparent_bg
            && *gap_width == other.gap_width
            && *hole_size == other.hole_size
            && *first_slice_ang == other.first_slice_ang
            && *pie_explosion == other.pie_explosion
            && *plot_vis_only == other.plot_vis_only
            && *blank_policy == other.blank_policy
            && *switch_row_col == other.switch_row_col
            && *bg_color == other.bg_color
            && *border_color == other.border_color
            && *no_border == other.no_border
            && f32_eq(*border_width_pt, other.border_width_pt)
            && *font_scale_pct == other.font_scale_pct
    }
}

impl Default for ChartStyleOpts {
    fn default() -> Self {
        Self {
            theme: ChartThemeId::CellanModern,
            rounded_bars: true,
            show_card_shadow: true,
            transparent_bg: false,
            gap_width: 120,
            hole_size: 55,
            first_slice_ang: 0,
            pie_explosion: 0,
            plot_vis_only: true,
            blank_policy: BlankPolicy::Gap,
            switch_row_col: false,
            bg_color: None,
            border_color: None,
            no_border: false,
            border_width_pt: 0.0,
            font_scale_pct: 0,
        }
    }
}

impl ChartStyleOpts {
    #[inline]
    pub fn effective_font_scale_pct(&self) -> u16 {
        if self.font_scale_pct == 0 {
            100
        } else {
            self.font_scale_pct.clamp(75, 150)
        }
    }

    #[inline]
    pub fn effective_font_scale(&self) -> f32 {
        self.effective_font_scale_pct() as f32 / 100.0
    }

    #[inline]
    pub fn effective_border_width_px(&self) -> f32 {
        if self.no_border {
            0.0
        } else if !self.border_width_pt.is_finite() || self.border_width_pt <= 0.0 {
            1.0
        } else {
            (self.border_width_pt * (96.0 / 72.0)).clamp(0.75, 8.0)
        }
    }

    #[inline]
    pub fn effective_border_width_pt(&self) -> f32 {
        if self.no_border {
            0.0
        } else if !self.border_width_pt.is_finite() || self.border_width_pt <= 0.0 {
            0.75
        } else {
            self.border_width_pt.clamp(0.5, 6.0)
        }
    }

    #[inline]
    pub fn has_custom_surface(&self) -> bool {
        self.transparent_bg
            || self.bg_color.is_some()
            || self.no_border
            || self.border_color.is_some()
            || (self.border_width_pt.is_finite() && self.border_width_pt > 0.0)
    }

    pub fn normalized(&self) -> Self {
        let mut out = self.clone();
        if !out.border_width_pt.is_finite() || out.border_width_pt <= 0.0 {
            out.border_width_pt = 0.0;
        } else {
            out.border_width_pt = (out.border_width_pt.clamp(0.5, 6.0) * 100.0).round() / 100.0;
        }
        if out.no_border {
            out.border_color = None;
            out.border_width_pt = 0.0;
        }
        if out.transparent_bg {
            out.bg_color = None;
        }
        out.font_scale_pct = if out.font_scale_pct == 0 || out.font_scale_pct == 100 {
            0
        } else {
            out.font_scale_pct.clamp(75, 150)
        };
        out
    }

    #[inline]
    pub fn valid(&self) -> bool {
        self.border_width_pt.is_finite()
            && (0.0..=12.0).contains(&self.border_width_pt)
            && (self.font_scale_pct == 0 || (50..=200).contains(&self.font_scale_pct))
    }
}

/// 返回工作表名称在 Excel 公式/透视图引用中是否需要用单引号包裹（与 `refs::is_unquoted_local_sheet` 单一真源一致）。
pub fn needs_sheet_quotes(name: &str) -> bool {
    !crate::refs::is_unquoted_local_sheet(name)
}

#[derive(Clone, Debug, Default)]
pub struct Series {
    pub name: String,
    pub cats: Vec<String>,
    pub vals: Vec<f64>,
    /// 原始引用（没有缓存值时按它去表里取）
    pub name_ref: String,
    pub cat_ref: String,
    pub val_ref: String,
    /// 系列颜色（None = 用主题调色板）
    pub color: Option<[u8; 3]>,
    /// 散点图/气泡图的 X 值（xVal）；其它图型为空
    pub xv: Vec<f64>,
    /// 该系列自己的图型（组合图里柱/线/面积/散点混排）；None = 跟随图表主类型
    pub kind: Option<ChartKind>,
    /// 是否画在次坐标轴（axId 与主轴不同）
    pub secondary: bool,
    /// 气泡图第三维（bubbleSize）引用与缓存值
    pub size_ref: String,
    pub sizes: Vec<f64>,
    /// 平滑贝塞尔曲线（折线/面积/散点）
    pub smooth: bool,
    /// 阶梯折线（利率/库存阶跃变化）
    pub stepped: bool,
    /// 数据点标记样式
    pub marker: MarkerStyle,
    /// 线宽（pt；0.0 表示自动默认 2.0）
    pub line_width: f32,
    /// 线型（实线/虚线/点线/点划线）
    pub dash: LineDash,
    /// 交互式图例隐藏态（不删数据）
    pub hidden: bool,
    /// 叠加趋势线（线性/多项式/指数/对数/幂/移动平均）
    pub trendlines: Vec<Trendline>,
    /// 误差线
    pub error_bars: Option<ErrorBar>,
    /// 原样保留的自定义公式误差线 `<c:errBars>`（`<c:errValType val="cust"/>` + `<c:plus>`/`<c:minus>`）
    pub raw_custom_err_bars: Vec<String>,
    /// 按数据点下标覆盖的填充色（解析自 `<c:dPt>`），供画布按点着重配色
    pub point_colors: Vec<(usize, [u8; 3])>,
    /// 原样保留的 `<c:dPt>...</c:dPt>` 片段（逐点颜色/样式/爆炸偏移）
    pub raw_dpts: Vec<String>,
    /// 系列级 `<c:dLbls>` 内原样保留的逐点 `<c:dLbl>...</c:dLbl>` 片段
    pub raw_dlbls: Vec<String>,
    /// 系列级 `<c:dLbls>` 内原样保留的 `<c:extLst>...</c:extLst>`（如 `<c15:showDataLabelsRange>`）
    pub raw_dlbls_ext: String,
    /// 系列级 `<c:ser>` 尾部原样保留的 `<c:extLst>...</c:extLst>`（如 `<c15:datalabelsRange>`）
    pub raw_ser_ext: String,
    /// Physical point indices omitted from live caches by worksheet filters.
    /// Recomputed from the source sheets on load and refresh.
    pub source_hidden: Vec<usize>,
    /// A display projection can replace category labels with source ordinals.
    /// Keep its filtered semantic keys for grouping and waterfall total detection.
    pub analysis_categories: Option<Vec<String>>,
}

/// 空/文本/错误单元格在 `vals`/`xv`/`sizes` 中故意以 `f64::NAN` 占位，
/// 必须按 NaN 自反语义比较，确保保存回执与协作同步中 `saved == live` 恒成立。
impl PartialEq for Series {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            name,
            cats,
            vals,
            name_ref,
            cat_ref,
            val_ref,
            color,
            xv,
            kind,
            secondary,
            size_ref,
            sizes,
            smooth,
            stepped,
            marker,
            line_width,
            dash,
            hidden,
            trendlines,
            error_bars,
            raw_custom_err_bars,
            point_colors,
            raw_dpts,
            raw_dlbls,
            raw_dlbls_ext,
            raw_ser_ext,
            source_hidden,
            analysis_categories,
        } = self;
        *name == other.name
            && *cats == other.cats
            && f64_slice_eq(vals, &other.vals)
            && *name_ref == other.name_ref
            && *cat_ref == other.cat_ref
            && *val_ref == other.val_ref
            && *color == other.color
            && f64_slice_eq(xv, &other.xv)
            && *kind == other.kind
            && *secondary == other.secondary
            && *size_ref == other.size_ref
            && f64_slice_eq(sizes, &other.sizes)
            && *smooth == other.smooth
            && *stepped == other.stepped
            && *marker == other.marker
            && f32_eq(*line_width, other.line_width)
            && *dash == other.dash
            && *hidden == other.hidden
            && *trendlines == other.trendlines
            && *error_bars == other.error_bars
            && *raw_custom_err_bars == other.raw_custom_err_bars
            && *point_colors == other.point_colors
            && *raw_dpts == other.raw_dpts
            && *raw_dlbls == other.raw_dlbls
            && *raw_dlbls_ext == other.raw_dlbls_ext
            && *raw_ser_ext == other.raw_ser_ext
            && *source_hidden == other.source_hidden
            && *analysis_categories == other.analysis_categories
    }
}

impl Series {
    pub(crate) fn category_keys(&self) -> &[String] {
        self.analysis_categories.as_deref().unwrap_or(&self.cats)
    }

    fn visible_index(&self, source: usize) -> Option<usize> {
        self.source_hidden.binary_search(&source).err().map(|before| source - before)
    }

    pub fn source_index(&self, visible: usize) -> usize {
        let mut lo = 0;
        let mut hi = self.source_hidden.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.source_hidden[mid] - mid <= visible { lo = mid + 1; } else { hi = mid; }
        }
        visible + lo
    }

    /// A sparse OOXML numeric cache can omit trailing points. Only a
    /// wholly absent numeric axis should select implicit ordinal coordinates.
    pub fn scatter_x(&self, index: usize) -> f64 {
        if self.xv.is_empty() {
            (index + 1) as f64
        } else {
            self.xv.get(index).copied().unwrap_or(f64::NAN)
        }
    }

    /// The denominator for pie slices and the total of one doughnut ring.
    pub fn slice_total(&self) -> f64 {
        self.vals.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum()
    }

    pub fn effective_kind(&self, chart_kind: ChartKind) -> ChartKind {
        match self.kind.filter(|kind| *kind != ChartKind::Combo).unwrap_or(chart_kind) {
            ChartKind::Combo if self.secondary => ChartKind::Line,
            ChartKind::Combo => ChartKind::Column,
            kind => kind,
        }
    }

    /// Lightweight metadata-only clone that omits all per-point data arrays
    /// (`cats`, `vals`, `xv`, `sizes`, `point_colors`, and raw XML per-point buffers).
    /// Intended for UI inspectors / managers so opening or editing panels never deep-clones
    /// 200k-point series arrays at 60 FPS.
    pub fn clone_without_data(&self) -> Self {
        Self {
            name: self.name.clone(),
            cats: Vec::new(),
            vals: Vec::new(),
            name_ref: self.name_ref.clone(),
            cat_ref: self.cat_ref.clone(),
            val_ref: self.val_ref.clone(),
            color: self.color,
            xv: Vec::new(),
            kind: self.kind,
            secondary: self.secondary,
            size_ref: self.size_ref.clone(),
            sizes: Vec::new(),
            smooth: self.smooth,
            stepped: self.stepped,
            marker: self.marker,
            line_width: self.line_width,
            dash: self.dash,
            hidden: self.hidden,
            trendlines: self.trendlines.clone(),
            error_bars: self.error_bars.clone(),
            raw_custom_err_bars: Vec::new(),
            point_colors: Vec::new(),
            raw_dpts: Vec::new(),
            raw_dlbls: Vec::new(),
            raw_dlbls_ext: String::new(),
            raw_ser_ext: String::new(),
            source_hidden: Vec::new(),
            analysis_categories: None,
        }
    }

    /// Exact 128-bit content hash over `xv` and `vals` (detects any single-element in-place edit
    /// without cloning `Vec<f64>`).
    pub fn xy_data_hash(&self) -> u128 {
        let hx = hash_f64_slice_128(&self.xv);
        let hy = hash_f64_slice_128(&self.vals);
        combine_hash_128(hx, hy)
    }

    /// Exact 128-bit content hash over `xv`, `vals`, and `sizes` (for Bubble / XY caches).
    pub fn xy_size_data_hash(&self) -> u128 {
        let hxy = self.xy_data_hash();
        let hs = hash_f64_slice_128(&self.sizes);
        combine_hash_128(hxy, hs)
    }
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn combine_hash_128(a: u128, b: u128) -> u128 {
    let a_lo = a as u64;
    let a_hi = (a >> 64) as u64;
    let b_lo = b as u64;
    let b_hi = (b >> 64) as u64;
    let lo = mix64(a_lo ^ b_lo.rotate_left(19) ^ b_hi.rotate_left(41));
    let hi = mix64(a_hi ^ b_hi.rotate_left(29) ^ lo.rotate_left(13));
    ((hi as u128) << 64) | (lo as u128)
}

/// Fast 4-lane unrolled 128-bit content hash covering every `f64` element's exact bits.
#[inline]
fn hash_f64_slice_128(slice: &[f64]) -> u128 {
    const K0: u64 = 0x517c_c1b7_2722_0a95;
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    const K3: u64 = 0x94d0_49bb_1331_11eb;
    let mut h0 = (slice.len() as u64).wrapping_mul(K0) ^ 0x243f_6a88_85a3_08d3;
    let mut h1 = (slice.len() as u64).wrapping_mul(K1) ^ 0x1319_8a2e_0370_7344;
    let mut h2 = 0xa409_3822_299f_31d0u64;
    let mut h3 = 0x082e_fa98_ec4e_6c89u64;
    let mut chunks = slice.chunks_exact(4);
    for c in &mut chunks {
        h0 = (h0.rotate_left(5) ^ c[0].to_bits()).wrapping_mul(K0);
        h1 = (h1.rotate_left(7) ^ c[1].to_bits()).wrapping_mul(K1);
        h2 = (h2.rotate_left(11) ^ c[2].to_bits()).wrapping_mul(K2);
        h3 = (h3.rotate_left(13) ^ c[3].to_bits()).wrapping_mul(K3);
    }
    for (i, v) in chunks.remainder().iter().enumerate() {
        let bits = v.to_bits();
        match i {
            0 => h0 = (h0.rotate_left(5) ^ bits).wrapping_mul(K0),
            1 => h1 = (h1.rotate_left(7) ^ bits).wrapping_mul(K1),
            _ => h2 = (h2.rotate_left(11) ^ bits).wrapping_mul(K2),
        }
    }
    let lo = mix64(h0 ^ h2.rotate_left(17) ^ (slice.len() as u64));
    let hi = mix64(h1 ^ h3.rotate_left(23) ^ lo.rotate_left(31));
    ((hi as u128) << 64) | (lo as u128)
}

/// Fast 4-lane unrolled 128-bit exact content hash covering every `usize` element
/// with zero sampling blind spots (`O(1)` fast path when empty).
#[inline]
fn hash_usize_slice_128(slice: &[usize]) -> u128 {
    if slice.is_empty() {
        return 0;
    }
    const K0: u64 = 0x517c_c1b7_2722_0a95;
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    const K3: u64 = 0x94d0_49bb_1331_11eb;
    let mut h0 = (slice.len() as u64).wrapping_mul(K0) ^ 0x243f_6a88_85a3_08d3;
    let mut h1 = (slice.len() as u64).wrapping_mul(K1) ^ 0x1319_8a2e_0370_7344;
    let mut h2 = 0xa409_3822_299f_31d0u64;
    let mut h3 = 0x082e_fa98_ec4e_6c89u64;
    let mut chunks = slice.chunks_exact(4);
    for c in &mut chunks {
        h0 = (h0.rotate_left(5) ^ (c[0] as u64)).wrapping_mul(K0);
        h1 = (h1.rotate_left(7) ^ (c[1] as u64)).wrapping_mul(K1);
        h2 = (h2.rotate_left(11) ^ (c[2] as u64)).wrapping_mul(K2);
        h3 = (h3.rotate_left(13) ^ (c[3] as u64)).wrapping_mul(K3);
    }
    for (i, &v) in chunks.remainder().iter().enumerate() {
        let bits = v as u64;
        match i {
            0 => h0 = (h0.rotate_left(5) ^ bits).wrapping_mul(K0),
            1 => h1 = (h1.rotate_left(7) ^ bits).wrapping_mul(K1),
            _ => h2 = (h2.rotate_left(11) ^ bits).wrapping_mul(K2),
        }
    }
    let lo = mix64(h0 ^ h2.rotate_left(17) ^ (slice.len() as u64));
    let hi = mix64(h1 ^ h3.rotate_left(23) ^ lo.rotate_left(31));
    ((hi as u128) << 64) | (lo as u128)
}


/// 数据标签的逐项选项（Excel「设置数据标签格式」里的那组勾选）
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LabelOpts {
    /// 类别名称
    pub show_cat: bool,
    /// 系列名称
    pub show_ser: bool,
    /// 百分比（饼图/圆环/100%堆积/漏斗）
    pub show_pct: bool,
    /// 图例项标识
    pub show_legend_key: bool,
    /// 引导线（饼图）
    pub leader_lines: bool,
    /// 标签位置：ctr/inBase/inEnd/outEnd/bestFit/l/r/t/b，空=默认
    pub position: String,
    /// 数据标签自定义数字格式（空=沿用轴格式/自动）
    pub num_fmt: String,
    /// 图区级 `<c:dLbls>` 内原样保留的逐点 `<c:dLbl>...</c:dLbl>` 片段
    pub raw_dlbls: Vec<String>,
    /// 图区级 `<c:dLbls>` 内原样保留的 `<c:extLst>...</c:extLst>`（如 `<c15:showDataLabelsRange>`）
    pub raw_dlbls_ext: String,
}

/// Formula-bearing chart fields addressed by a clipboard move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChartFormula {
    Source,
    Title,
    XAxisTitle,
    YAxisTitle,
    Y2AxisTitle,
    Extra(usize),
    Name(usize),
    Categories(usize),
    Values(usize),
    Sizes(usize),
}

impl ChartFormula {
    pub(crate) fn fields(chart: &Chart) -> impl Iterator<Item = Self> {
        [
            Self::Source,
            Self::Title,
            Self::XAxisTitle,
            Self::YAxisTitle,
            Self::Y2AxisTitle,
        ]
        .into_iter()
        .chain((0..chart.extra_refs.len()).map(Self::Extra))
        .chain((0..chart.series.len()).flat_map(|n| {
            [
                Self::Name(n),
                Self::Categories(n),
                Self::Values(n),
                Self::Sizes(n),
            ]
        }))
    }
    pub(crate) fn get(self, ch: &Chart) -> Option<&str> {
        Some(match self {
            Self::Source => &ch.source_range,
            Self::Title => &ch.title_ref,
            Self::XAxisTitle => &ch.x_axis.title_ref,
            Self::YAxisTitle => &ch.y_axis.title_ref,
            Self::Y2AxisTitle => &ch.y2_axis.title_ref,
            Self::Extra(n) => ch.extra_refs.get(n)?.as_str(),
            Self::Name(n) => &ch.series.get(n)?.name_ref,
            Self::Categories(n) => &ch.series.get(n)?.cat_ref,
            Self::Values(n) => &ch.series.get(n)?.val_ref,
            Self::Sizes(n) => &ch.series.get(n)?.size_ref,
        })
    }
    pub(crate) fn set(self, ch: &mut Chart, text: &str) -> Option<()> {
        let slot = match self {
            Self::Source => &mut ch.source_range,
            Self::Title => &mut ch.title_ref,
            Self::XAxisTitle => &mut ch.x_axis.title_ref,
            Self::YAxisTitle => &mut ch.y_axis.title_ref,
            Self::Y2AxisTitle => &mut ch.y2_axis.title_ref,
            Self::Extra(n) => ch.extra_refs.get_mut(n)?,
            Self::Name(n) => ch.series.get_mut(n).map(|s| &mut s.name_ref)?,
            Self::Categories(n) => ch.series.get_mut(n).map(|s| &mut s.cat_ref)?,
            Self::Values(n) => ch.series.get_mut(n).map(|s| &mut s.val_ref)?,
            Self::Sizes(n) => ch.series.get_mut(n).map(|s| &mut s.size_ref)?,
        };
        if slot == text {
            return Some(());
        }
        if self != Self::Source {
            ch.ref_fixes.push((slot.clone(), text.to_owned()));
        }
        *slot = text.to_owned();
        Some(())
    }
}

/// 运行期图表实例标识：克隆快照与活文档共享同一标识，用于后台保存回执精准匹配新建图表；
/// 不参与内容相等性比较（`PartialEq` 恒真），避免影响已有按内容比较图表的逻辑与单测。
#[derive(Clone, Copy, Debug)]
pub struct ChartUid(u64, u64);

impl ChartUid {
    pub fn next() -> Self {
        static NEXT_CHART_UID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(
            NEXT_CHART_UID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            0,
        )
    }

    pub fn raw(self) -> u64 {
        self.0
    }

    // Phase of the last *adopted content write* only. Moving an anchor does not advance it.
    pub(crate) fn adopted(&mut self) {
        self.1 = self.1.wrapping_add(1);
    }

    pub(crate) fn older_than(self, latest: Self) -> bool {
        self.raw() != 0 && self.raw() == latest.raw() && self.1 != latest.1
    }
}

impl Default for ChartUid {
    fn default() -> Self {
        Self::next()
    }
}

impl PartialEq for ChartUid {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ChartUid {}

/// 图表筛选器「名称」页签的系列/类别名称显示模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChartNameSource {
    /// 自动使用数据源单元格或自定义名称
    #[default]
    Auto,
    /// 不显示源名称（系列回退为「系列 1 / 2 …」，类别回退为「1 / 2 …」，保留原引用以便切回）
    None,
}

impl ChartNameSource {
    pub fn code(self) -> &'static str {
        match self {
            ChartNameSource::Auto => "auto",
            ChartNameSource::None => "none",
        }
    }

    pub fn from_code(s: &str) -> Self {
        if s.eq_ignore_ascii_case("none") {
            ChartNameSource::None
        } else {
            ChartNameSource::Auto
        }
    }

    #[inline]
    pub fn is_auto(&self) -> bool {
        matches!(self, ChartNameSource::Auto)
    }
}

/// 将升序去重的 0-based 隐藏类别下标压缩编码为紧凑区段串（例如 `[0,1,2,4,6]` -> `"0-2,4,6"`）。
pub(crate) fn encode_hidden_categories_attr(indices: &[usize]) -> String {
    if indices.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<usize> = indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut start = sorted[0];
    let mut prev = sorted[0];
    for &idx in &sorted[1..] {
        if idx == prev.saturating_add(1) {
            prev = idx;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = idx;
            prev = idx;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(",")
}

/// 从 `<cellan:meta hiddenCats="..."/>` 解码隐藏类别下标（最多一列的点数，防止过量分配）。
pub(crate) fn decode_hidden_categories_attr(raw: &str) -> Vec<usize> {
    const MAX_DECODED: usize = MAX_SERIES_POINTS;
    const MAX_INDEX: usize = 1_048_576;
    let mut out = Vec::new();
    for seg in raw.split(',') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if let Some((a, b)) = seg.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>())
                && lo <= hi
                && hi < MAX_INDEX
            {
                let span = hi.saturating_sub(lo).saturating_add(1);
                let take = span.min(MAX_DECODED.saturating_sub(out.len()));
                out.extend(lo..lo + take);
            }
        } else if let Ok(v) = seg.parse::<usize>()
            && v < MAX_INDEX
            && out.len() < MAX_DECODED
        {
            out.push(v);
        }
        if out.len() >= MAX_DECODED {
            break;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// 96 DPI 下 1 逻辑像素对应的 OOXML EMU 数量（1 inch = 96 px = 914400 EMU）。
pub const EMU_PER_PX: i64 = 9_525;
/// 1 厘米对应的 OOXML EMU 数量（1 inch = 2.54 cm = 914400 EMU）。
pub const EMU_PER_CM: i64 = 360_000;
/// 96 DPI 下 1 厘米对应的逻辑像素数（360000 / 9525 ≈ 37.79527559 px）。
pub const PX_PER_CM: f64 = 360_000.0 / 9_525.0;

/// 新建自由尺寸图表的默认物理尺寸（精确 16:9，560 × 315 px ≈ 14.82 × 8.33 cm）。
pub const DEFAULT_FREE_CHART_W_EMU: i64 = 560 * EMU_PER_PX;
pub const DEFAULT_FREE_CHART_H_EMU: i64 = 315 * EMU_PER_PX;
/// 自由尺寸图表合法最小/最大尺寸（EMU）
pub const MIN_CHART_W_EMU: i64 = 48 * EMU_PER_PX;
pub const MIN_CHART_H_EMU: i64 = 36 * EMU_PER_PX;
pub const MAX_CHART_W_EMU: i64 = 10_000 * EMU_PER_PX;
pub const MAX_CHART_H_EMU: i64 = 10_000 * EMU_PER_PX;
/// 单元格内亚格偏移合法上限（EMU，约 2000 px）
pub const MAX_CHART_CELL_OFF_EMU: i64 = 2_000 * EMU_PER_PX;

/// 图表定位与尺寸模式：
/// - `CellFit`：贴合单元格网格线（对应 OOXML `twoCellAnchor`），四边紧贴 `anchor = (r1, c1, r2, c2)`，
///   调整列宽或行高时图表随单元格同步拉伸。
/// - `FreeSize`：自由尺寸，不贴合单元格网格线（对应 OOXML `oneCellAnchor`），
///   以 `anchor` 左上格 `(r1, c1)` 叠加亚格偏移 `(col_off, row_off)` 定位，
///   并以独立固定物理宽高 `(width_emu, height_emu)` 渲染，调列宽/行高或隐藏行列时尺寸与比例严格不变。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ChartPlacement {
    #[default]
    CellFit,
    FreeSize {
        /// 左上角单元格内水平偏移（EMU，>= 0）
        col_off: i64,
        /// 左上角单元格内垂直偏移（EMU，>= 0）
        row_off: i64,
        /// 独立固定宽度（EMU，1 px = 9525 EMU，1 cm = 360000 EMU）
        width_emu: i64,
        /// 独立固定高度（EMU）
        height_emu: i64,
    },
}

impl ChartPlacement {
    #[inline]
    pub const fn default_free() -> Self {
        Self::FreeSize {
            col_off: 0,
            row_off: 0,
            width_emu: DEFAULT_FREE_CHART_W_EMU,
            height_emu: DEFAULT_FREE_CHART_H_EMU,
        }
    }

    #[inline]
    pub fn free_px(col_off: i64, row_off: i64, width_px: f64, height_px: f64) -> Self {
        Self::FreeSize {
            col_off,
            row_off,
            width_emu: Self::px_to_emu(width_px),
            height_emu: Self::px_to_emu(height_px),
        }
        .normalized()
    }

    #[inline]
    pub fn is_free(&self) -> bool {
        matches!(self, Self::FreeSize { .. })
    }

    #[inline]
    pub fn is_cell_fit(&self) -> bool {
        matches!(self, Self::CellFit)
    }

    #[inline]
    pub fn emu_to_px(emu: i64) -> f64 {
        emu as f64 / EMU_PER_PX as f64
    }

    #[inline]
    pub fn px_to_emu(px: f64) -> i64 {
        if !px.is_finite() {
            return DEFAULT_FREE_CHART_W_EMU;
        }
        (px * EMU_PER_PX as f64).round() as i64
    }

    #[inline]
    pub fn emu_to_cm(emu: i64) -> f64 {
        emu as f64 / EMU_PER_CM as f64
    }

    #[inline]
    pub fn cm_to_emu(cm: f64) -> i64 {
        if !cm.is_finite() {
            return DEFAULT_FREE_CHART_W_EMU;
        }
        (cm * EMU_PER_CM as f64).round() as i64
    }

    #[inline]
    pub fn normalized(self) -> Self {
        match self {
            Self::CellFit => Self::CellFit,
            Self::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => Self::FreeSize {
                col_off: col_off.clamp(0, MAX_CHART_CELL_OFF_EMU),
                row_off: row_off.clamp(0, MAX_CHART_CELL_OFF_EMU),
                width_emu: width_emu.clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU),
                height_emu: height_emu.clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU),
            },
        }
    }

    #[inline]
    pub fn valid(self) -> bool {
        match self {
            Self::CellFit => true,
            Self::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                (0..=MAX_CHART_CELL_OFF_EMU).contains(&col_off)
                    && (0..=MAX_CHART_CELL_OFF_EMU).contains(&row_off)
                    && (MIN_CHART_W_EMU..=MAX_CHART_W_EMU).contains(&width_emu)
                    && (MIN_CHART_H_EMU..=MAX_CHART_H_EMU).contains(&height_emu)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Chart {
    /// 运行期唯一标识（跨快照克隆保持不变，供后台保存回执精准关联新建图表）
    pub uid: ChartUid,
    /// Clockwise DrawingML graphic-frame rotation, in 1/60000 degree.
    pub rotation: i32,
    /// Number of picture anchors below this chart in the sheet drawing.
    pub picture_depth: usize,
    pub kind: ChartKind,
    pub title: String,
    /// 动态图表标题单元格公式引用（`<c:title><c:tx><c:strRef><c:f>` 或 `<cx:title><cx:tx><cx:txData><cx:f>`）
    pub title_ref: String,
    /// ChartEx 额外公开公式（如多级 `<cx:strDim>`、多余 `<cx:numDim>`、未建模 `<cx:txData>` 或 Unknown ChartEx 公式）
    pub extra_refs: Vec<String>,
    pub series: Vec<Series>,
    pub legend: bool,
    /// 锚点（单元格坐标，含右下角 `(r1, c1, r2, c2)`）
    pub anchor: (u32, u32, u32, u32),
    /// 定位与尺寸模式（贴合单元格 / 自由固定长宽）
    pub placement: ChartPlacement,
    /// 锁定纵横比（输入宽/高或拖拽缩放时保持当前宽高比）
    pub lock_aspect: bool,
    /// 图例位置："r" 右侧 / "t" 顶部 / "b" 底部 / "l" 左侧；空表示无
    pub legend_pos: String,
    /// 图表部件路径（xl/charts/chartN.xml），空表示尚未落盘的新建图表
    pub part: String,
    /// 所属 drawing 部件路径
    pub drawing: String,
    /// 显示数据标签（数值）
    pub show_labels: bool,
    /// 数据标签的其它选项
    pub label_opts: LabelOpts,
    /// 雷达样式：standard / marker / filled（其它图型为空）
    pub radar_style: String,
    /// 引用被改写后要回写到 chart 部件里的 (旧, 新) 对
    pub ref_fixes: Vec<(String, String)>,
    /// X 轴标题（与 x_axis.title 兼容同步）
    pub axis_x: String,
    /// Y 轴标题（与 y_axis.title 兼容同步）
    pub axis_y: String,
    /// 数值轴数字格式（valAx 的 numFmt formatCode），空 = 常规
    pub y_fmt: String,
    /// Y 轴范围（None = 自动）
    pub y_min: Option<f64>,
    pub y_max: Option<f64>,
    /// 副标题（出版级图表说明/单位）
    pub subtitle: String,
    /// 原始整块源数据区域（如 `'Sheet1'!$A$1:$D$10`，用于行列互换与快速重选数据源）
    pub source_range: String,
    /// Native PivotChart source, formatted as [workbook]sheet!PivotTableName.
    pub pivot_source: String,
    /// 视觉主题与高级样式配置
    pub style: ChartStyleOpts,
    /// 完整 X / 主 Y / 次 Y 坐标轴配置
    pub x_axis: AxisConfig,
    pub y_axis: AxisConfig,
    pub y2_axis: AxisConfig,
    /// 参考线 / 目标区间警示带
    pub ref_lines: Vec<ReferenceLine>,
    /// 统计分析与财务增强选项
    pub analytics: AnalyticsOpts,
    /// 图表筛选器隐藏的 0-based 类别下标（升序去重，不影响原表单元格）
    pub hidden_categories: Vec<usize>,
    /// 图表筛选器「名称」页签：系列名称显示模式（自动 / 无）
    pub series_name_mode: ChartNameSource,
    /// 图表筛选器「名称」页签：类别名称显示模式（自动 / 无）
    pub cat_name_mode: ChartNameSource,
    /// 标记图表配置内容已在内存中修改，保存时需要重写 `chartN.xml`（未改时原字节保留）
    pub content_dirty: bool,
    /// 来自外部 `chartExN.xml`：普通保存原样透传不降级
    pub is_chartex: bool,
}

impl PartialEq for Chart {
    fn eq(&self, other: &Self) -> bool {
        self.same_fields(other, false)
    }
}

impl Chart {
    pub(crate) fn same_saved_content(&self, other: &Self) -> bool {
        self.same_fields(other, true)
    }

    fn same_fields(&self, other: &Self, content_only: bool) -> bool {
        let Self {
            uid,
            rotation,
            picture_depth,
            kind,
            title,
            title_ref,
            extra_refs,
            series,
            legend,
            anchor,
            placement,
            lock_aspect,
            legend_pos,
            part,
            drawing,
            show_labels,
            label_opts,
            radar_style,
            ref_fixes,
            axis_x,
            axis_y,
            y_fmt,
            y_min,
            y_max,
            subtitle,
            source_range,
            pivot_source,
            style,
            x_axis,
            y_axis,
            y2_axis,
            ref_lines,
            analytics,
            hidden_categories,
            series_name_mode,
            cat_name_mode,
            content_dirty,
            is_chartex,
        } = self;
        *uid == other.uid
            && (content_only || *rotation == other.rotation)
            && (content_only || *picture_depth == other.picture_depth)
            && *kind == other.kind
            && *title == other.title
            && *title_ref == other.title_ref
            && *extra_refs == other.extra_refs
            && *series == other.series
            && *legend == other.legend
            && (content_only || *anchor == other.anchor)
            && (content_only || *placement == other.placement)
            && (content_only || *lock_aspect == other.lock_aspect)
            && *legend_pos == other.legend_pos
            && (content_only || *part == other.part)
            && (content_only || *drawing == other.drawing)
            && *show_labels == other.show_labels
            && *label_opts == other.label_opts
            && *radar_style == other.radar_style
            && (content_only || *ref_fixes == other.ref_fixes)
            && *axis_x == other.axis_x
            && *axis_y == other.axis_y
            && *y_fmt == other.y_fmt
            && opt_f64_eq(*y_min, other.y_min)
            && opt_f64_eq(*y_max, other.y_max)
            && *subtitle == other.subtitle
            && *source_range == other.source_range
            && *pivot_source == other.pivot_source
            && *style == other.style
            && *x_axis == other.x_axis
            && *y_axis == other.y_axis
            && *y2_axis == other.y2_axis
            && *ref_lines == other.ref_lines
            && *analytics == other.analytics
            && *hidden_categories == other.hidden_categories
            && *series_name_mode == other.series_name_mode
            && *cat_name_mode == other.cat_name_mode
            && (content_only || *content_dirty == other.content_dirty)
            && *is_chartex == other.is_chartex
    }
}

impl Default for Chart {
    fn default() -> Self {
        Self {
            uid: ChartUid::next(),
            rotation: 0,
            picture_depth: usize::MAX,
            kind: ChartKind::Column,
            title: String::new(),
            title_ref: String::new(),
            extra_refs: Vec::new(),
            series: Vec::new(),
            legend: true,
            anchor: (0, 0, 14, 8),
            placement: ChartPlacement::CellFit,
            lock_aspect: false,
            legend_pos: "r".into(),
            part: String::new(),
            drawing: String::new(),
            show_labels: false,
            label_opts: LabelOpts::default(),
            radar_style: String::new(),
            ref_fixes: Vec::new(),
            axis_x: String::new(),
            axis_y: String::new(),
            y_fmt: String::new(),
            y_min: None,
            y_max: None,
            subtitle: String::new(),
            source_range: String::new(),
            pivot_source: String::new(),
            style: ChartStyleOpts::default(),
            x_axis: AxisConfig {
                show_major_grid: false,
                ..AxisConfig::default()
            },
            y_axis: AxisConfig::default(),
            y2_axis: AxisConfig {
                show_major_grid: false,
                ..AxisConfig::default()
            },
            ref_lines: Vec::new(),
            analytics: AnalyticsOpts::default(),
            hidden_categories: Vec::new(),
            series_name_mode: ChartNameSource::Auto,
            cat_name_mode: ChartNameSource::Auto,
            content_dirty: false,
            is_chartex: false,
        }
    }
}

impl Chart {
    /// 统一获取生效的主 Y 轴配置（兼容旧字段 `axis_y`/`y_fmt`/`y_min`/`y_max`）
    pub fn effective_y_axis(&self) -> AxisConfig {
        let mut ax = self.y_axis.clone();
        if ax.title.is_empty() && !self.axis_y.is_empty() {
            ax.title = self.axis_y.clone();
        }
        if ax.num_fmt.is_empty() && !self.y_fmt.is_empty() {
            ax.num_fmt = self.y_fmt.clone();
        }
        if ax.min.is_none() {
            ax.min = self.y_min;
        }
        if ax.max.is_none() {
            ax.max = self.y_max;
        }
        ax
    }

    /// 统一获取生效的 X 轴配置（兼容旧字段 `axis_x`）
    pub fn effective_x_axis(&self) -> AxisConfig {
        let mut ax = self.x_axis.clone();
        if ax.title.is_empty() && !self.axis_x.is_empty() {
            ax.title = self.axis_x.clone();
        }
        ax
    }

    /// 同步简化兼容字段与 `x_axis`/`y_axis`
    /// The chart and axis titles, to pass to [`Self::unlink_edited_titles`] after an edit.
    pub fn titles(&self) -> [String; 4] {
        [&self.title, &self.x_axis.title, &self.y_axis.title, &self.y2_axis.title].map(String::clone)
    }

    /// A title typed or removed by the user no longer follows the cell it was linked to.
    pub fn unlink_edited_titles(&mut self, before: &[String; 4]) {
        let [title, x, y, y2] = before;
        for (now, old, link) in [
            (&self.title, title, &mut self.title_ref),
            (&self.x_axis.title, x, &mut self.x_axis.title_ref),
            (&self.y_axis.title, y, &mut self.y_axis.title_ref),
            (&self.y2_axis.title, y2, &mut self.y2_axis.title_ref),
        ] {
            if now != old {
                link.clear();
            }
        }
    }

    pub fn sync_axis_compat(&mut self) {
        self.axis_x = self.x_axis.title.clone();
        self.axis_y = self.y_axis.title.clone();
        self.y_fmt = self.y_axis.num_fmt.clone();
        self.y_min = self.y_axis.min;
        self.y_max = self.y_axis.max;
    }

    /// 判断磁盘/对端上的布局锚点是否与当前图表一致：
    /// - `CellFit` 比较完整四元组 `anchor`；
    /// - `FreeSize` 仅比较左上锚格 `(r1, c1)` 与 `placement`（`r2/c2` 为派生包围框）。
    pub fn anchor_matches_layout(
        &self,
        anchor: (u32, u32, u32, u32),
        placement: ChartPlacement,
    ) -> bool {
        if self.placement != placement {
            return false;
        }
        match placement {
            ChartPlacement::CellFit => self.anchor == anchor,
            ChartPlacement::FreeSize { .. } => {
                self.anchor.0 == anchor.0 && self.anchor.1 == anchor.1
            }
        }
    }

    /// 按给定的未缩放坐标轴计算图表像素矩形 `(x0, y0, w, h)`。
    pub fn effective_rect_px(
        &self,
        cols: &crate::layout::Axis,
        rows: &crate::layout::Axis,
    ) -> (f32, f32, f32, f32) {
        let (r1, c1, r2, c2) = self.anchor;
        match self.placement {
            ChartPlacement::CellFit => {
                let x0 = cols.pos(c1);
                let y0 = rows.pos(r1);
                let x1 = cols.pos(c2);
                let y1 = rows.pos(r2);
                (x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0))
            }
            ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let x0 = cols.pos(c1) + (col_off as f32) / (EMU_PER_PX as f32);
                let y0 = rows.pos(r1) + (row_off as f32) / (EMU_PER_PX as f32);
                let w = (width_emu as f32 / EMU_PER_PX as f32).max(1.0);
                let h = (height_emu as f32 / EMU_PER_PX as f32).max(1.0);
                (x0, y0, w, h)
            }
        }
    }

    /// 计算图表在工作表上的实际物理尺寸（EMU，已跳过隐藏列/行）。
    pub fn size_emu_on_sheet(&self, sheet: &Sheet) -> (i64, i64) {
        match self.placement {
            ChartPlacement::FreeSize {
                width_emu,
                height_emu,
                ..
            } => (
                width_emu.clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU),
                height_emu.clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU),
            ),
            ChartPlacement::CellFit => {
                let (r1, c1, r2, c2) = self.anchor;
                let w_px = visible_axis_span_px(
                    &sheet.cols,
                    sheet.hidden_cols.intervals(),
                    &[],
                    c1,
                    c2,
                );
                let h_px = visible_axis_span_px(
                    &sheet.rows,
                    sheet.hidden_rows.intervals(),
                    sheet.hidden_rows_user.intervals(),
                    r1,
                    r2,
                );
                (
                    ChartPlacement::px_to_emu(w_px.max(1.0)).clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU),
                    ChartPlacement::px_to_emu(h_px.max(1.0)).clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU),
                )
            }
        }
    }

    /// 计算图表在工作表上的实际像素尺寸（未缩放逻辑像素）。
    pub fn size_px_on_sheet(&self, sheet: &Sheet) -> (f64, f64) {
        let (w, h) = self.size_emu_on_sheet(sheet);
        (ChartPlacement::emu_to_px(w), ChartPlacement::emu_to_px(h))
    }

    /// 计算图表覆盖的单元格外接矩形 `(r1, c1, r2, c2)`（用于打印分页与范围估算，已计入隐藏行列）。
    pub fn bounding_cells_on_sheet(&self, sheet: &Sheet) -> (u32, u32, u32, u32) {
        let (r1, c1, r2, c2) = self.anchor;
        match self.placement {
            ChartPlacement::CellFit => (r1, c1, r2.max(r1.saturating_add(1)), c2.max(c1.saturating_add(1))),
            ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let dx = (col_off.max(0) as f64 + width_emu.max(MIN_CHART_W_EMU) as f64) / EMU_PER_PX as f64;
                let dy = (row_off.max(0) as f64 + height_emu.max(MIN_CHART_H_EMU) as f64) / EMU_PER_PX as f64;
                let end_c = advance_visible_axis(
                    &sheet.cols,
                    sheet.hidden_cols.intervals(),
                    &[],
                    c1,
                    dx,
                    16_383,
                )
                .max(c1.saturating_add(1))
                .min(16_383);
                let end_r = advance_visible_axis(
                    &sheet.rows,
                    sheet.hidden_rows.intervals(),
                    sheet.hidden_rows_user.intervals(),
                    r1,
                    dy,
                    1_048_575,
                )
                .max(r1.saturating_add(1))
                .min(1_048_575);
                (r1, c1, end_r, end_c)
            }
        }
    }

    /// 按当前工作表列宽/行高同步 `FreeSize` 图表的派生右下角包围格 `(r2, c2)`。
    pub fn sync_free_anchor_span_on_sheet(&mut self, sheet: &Sheet) {
        if self.placement.is_free() {
            self.anchor = self.bounding_cells_on_sheet(sheet);
        }
    }

    /// 切换为自由尺寸模式（保持当前视觉宽×高零跳变）。返回是否产生实际变更。
    pub fn switch_to_free_size_on_sheet(&mut self, sheet: &Sheet) -> bool {
        if self.placement.is_free() {
            return false;
        }
        let (w_emu, h_emu) = self.size_emu_on_sheet(sheet);
        self.placement = ChartPlacement::FreeSize {
            col_off: 0,
            row_off: 0,
            width_emu: w_emu,
            height_emu: h_emu,
        }
        .normalized();
        self.sync_free_anchor_span_on_sheet(sheet);
        true
    }

    /// 切换为贴合单元格模式（将四边吸附到最近可见单元格网格线）。返回是否产生实际变更。
    pub fn switch_to_cell_fit_on_sheet(&mut self, sheet: &Sheet) -> bool {
        let next_anchor = self.nearest_grid_cells_on_sheet(sheet);
        if self.placement.is_cell_fit() && self.anchor == next_anchor {
            return false;
        }
        self.anchor = next_anchor;
        self.placement = ChartPlacement::CellFit;
        true
    }

    /// 一次性将自由尺寸图表的四边对齐到最近的单元格网格线，并继续保持自由尺寸模式。
    pub fn snap_free_to_grid_on_sheet(&mut self, sheet: &Sheet) -> bool {
        let (r1, c1, r2, c2) = self.nearest_grid_cells_on_sheet(sheet);
        let w_px = visible_axis_span_px(&sheet.cols, sheet.hidden_cols.intervals(), &[], c1, c2);
        let h_px = visible_axis_span_px(
            &sheet.rows,
            sheet.hidden_rows.intervals(),
            sheet.hidden_rows_user.intervals(),
            r1,
            r2,
        );
        let next_placement = ChartPlacement::FreeSize {
            col_off: 0,
            row_off: 0,
            width_emu: ChartPlacement::px_to_emu(w_px.max(1.0)),
            height_emu: ChartPlacement::px_to_emu(h_px.max(1.0)),
        }
        .normalized();
        let next_anchor = (r1, c1, r2, c2);
        if self.anchor == next_anchor && self.placement == next_placement {
            return false;
        }
        self.anchor = next_anchor;
        self.placement = next_placement;
        self.sync_free_anchor_span_on_sheet(sheet);
        true
    }

    /// 精确设置图表物理尺寸（EMU）；若当前为贴合单元格模式，自动切换为自由尺寸以精确生效。
    pub fn set_free_size_emu_on_sheet(
        &mut self,
        sheet: &Sheet,
        width_emu: i64,
        height_emu: i64,
    ) -> bool {
        let (col_off, row_off) = match self.placement {
            ChartPlacement::FreeSize {
                col_off, row_off, ..
            } => (col_off, row_off),
            ChartPlacement::CellFit => (0, 0),
        };
        let next = ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        }
        .normalized();
        if self.placement == next {
            return false;
        }
        self.placement = next;
        self.sync_free_anchor_span_on_sheet(sheet);
        true
    }

    /// 按指定目标纵横比 `num:den` 调整图表尺寸（保持当前宽度并按比例计算高度，自动切至自由尺寸）。
    pub fn apply_aspect_ratio_on_sheet(&mut self, sheet: &Sheet, num: u32, den: u32) -> bool {
        if num == 0 || den == 0 {
            return false;
        }
        let (cur_w, _) = self.size_emu_on_sheet(sheet);
        let ratio = num as f64 / den as f64;
        let mut target_w = cur_w.clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU);
        let mut target_h = (target_w as f64 / ratio).round() as i64;
        if target_h < MIN_CHART_H_EMU {
            target_h = MIN_CHART_H_EMU;
            target_w = (target_h as f64 * ratio).round() as i64;
        } else if target_h > MAX_CHART_H_EMU {
            target_h = MAX_CHART_H_EMU;
            target_w = (target_h as f64 * ratio).round() as i64;
        }
        target_w = target_w.clamp(MIN_CHART_W_EMU, MAX_CHART_W_EMU);
        target_h = target_h.clamp(MIN_CHART_H_EMU, MAX_CHART_H_EMU);
        self.set_free_size_emu_on_sheet(sheet, target_w, target_h)
    }

    fn nearest_grid_cells_on_sheet(&self, sheet: &Sheet) -> (u32, u32, u32, u32) {
        let (r1, c1, r2, c2) = self.anchor;
        match self.placement {
            ChartPlacement::CellFit => (
                r1.min(1_048_574),
                c1.min(16_382),
                r2.max(r1.saturating_add(1)).min(1_048_575),
                c2.max(c1.saturating_add(1)).min(16_383),
            ),
            ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let c_off_px = col_off.max(0) as f64 / EMU_PER_PX as f64;
                let r_off_px = row_off.max(0) as f64 / EMU_PER_PX as f64;
                let w_px = width_emu.max(MIN_CHART_W_EMU) as f64 / EMU_PER_PX as f64;
                let h_px = height_emu.max(MIN_CHART_H_EMU) as f64 / EMU_PER_PX as f64;

                let nc1 = snap_visible_axis_edge(
                    &sheet.cols,
                    sheet.hidden_cols.intervals(),
                    &[],
                    c1,
                    c_off_px,
                    16_382,
                );
                let nr1 = snap_visible_axis_edge(
                    &sheet.rows,
                    sheet.hidden_rows.intervals(),
                    sheet.hidden_rows_user.intervals(),
                    r1,
                    r_off_px,
                    1_048_574,
                );
                let nc2 = snap_visible_axis_edge(
                    &sheet.cols,
                    sheet.hidden_cols.intervals(),
                    &[],
                    c1,
                    c_off_px + w_px,
                    16_383,
                )
                .max(nc1.saturating_add(1))
                .min(16_383);
                let nr2 = snap_visible_axis_edge(
                    &sheet.rows,
                    sheet.hidden_rows.intervals(),
                    sheet.hidden_rows_user.intervals(),
                    r1,
                    r_off_px + h_px,
                    1_048_575,
                )
                .max(nr1.saturating_add(1))
                .min(1_048_575);
                (nr1, nc1, nr2, nc2)
            }
        }
    }

    /// Keep source indices for colours, references and labels. A pie has a
    /// single plot series. Doughnut rings run from the inside out.
    pub fn visible_plot_series(&self) -> impl Iterator<Item = (usize, &Series)> {
        let limit = if self.kind == ChartKind::Pie { 1 } else { self.series.len() };
        self.series.iter().enumerate().filter(|(_, s)| !s.hidden).take(limit)
    }

    /// 是否有任何可见系列挂在次坐标轴上
    pub fn has_secondary_axis(&self) -> bool {
        self.series.iter().any(|s| !s.hidden && s.secondary)
    }

    /// 规范化图表筛选隐藏类别列表（严格升序且去重）。
    pub fn normalize_filters(&mut self) {
        self.hidden_categories.sort_unstable();
        self.hidden_categories.dedup();
    }

    /// 判断指定 0-based 类别下标是否被图表筛选器隐藏。
    #[inline]
    pub fn is_category_hidden(&self, idx: usize) -> bool {
        if self.hidden_categories.is_empty() {
            return false;
        }
        if self.hidden_categories.windows(2).all(|w| w[0] < w[1]) {
            self.hidden_categories.binary_search(&idx).is_ok()
        } else {
            self.hidden_categories.contains(&idx)
        }
    }

    /// 当前图表是否存在未过滤前的原始数据点。
    pub fn category_count(&self) -> usize {
        self.series
            .iter()
            .map(|s| {
                s.cats
                    .len()
                    .max(s.vals.len())
                    .max(s.xv.len())
                    .max(s.sizes.len()) + s.source_hidden.len()
            })
            .max()
            .unwrap_or(0)
    }

    /// 获取图表筛选器中第 `idx` 个类别的展示文本（优先取原始类别文本，散点/气泡图回退到 X 数值，最终回退为 1-based 序号）。
    pub fn category_label_at(&self, idx: usize, sys: crate::model::DateSystem) -> String {
        if let Some(lbl) = self
            .series
            .iter()
            .filter(|s| !s.hidden)
            .chain(self.series.iter().filter(|s| s.hidden))
            .find_map(|s| s.cats.get(s.visible_index(idx)?).filter(|c| !c.is_empty()))
        {
            return lbl.clone();
        }
        if matches!(self.kind, ChartKind::Scatter | ChartKind::Bubble)
            && let Some(xv) = self
                .series
                .iter()
                .filter(|s| !s.hidden)
                .chain(self.series.iter().filter(|s| s.hidden))
                .find_map(|s| s.xv.get(s.visible_index(idx)?).copied().filter(|v| v.is_finite()))
        {
            let xfmt = self.effective_x_axis().num_fmt;
            return crate::chart_engine::format_chart_number(xv, &xfmt, sys);
        }
        (idx + 1).to_string()
    }

    /// 是否激活了任意图表筛选条件（隐藏系列、隐藏类别或名称模式切换）。
    #[inline]
    pub fn has_any_filter(&self) -> bool {
        !self.hidden_categories.is_empty()
            || self.series.iter().any(|s| s.hidden)
            || !self.series_name_mode.is_auto()
            || !self.cat_name_mode.is_auto()
    }

    /// 统计当前有效范围内被隐藏的类别数（自动忽略越界下标）。
    pub fn active_hidden_category_count(&self) -> usize {
        let total = self.category_count();
        if total == 0 || self.hidden_categories.is_empty() {
            return 0;
        }
        let mut sorted: Vec<usize> = self
            .hidden_categories
            .iter()
            .copied()
            .filter(|&i| i < total)
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        sorted.len()
    }

    /// 为缺失工作表前缀的图表引用补齐源工作表名（用于跨表复制/粘贴或移动图表时不丢数据源链接）。
    pub fn qualify_unqualified_refs_with_sheet(&mut self, sheet_name: &str) {
        if sheet_name.is_empty() {
            return;
        }
        let quoted = format!("'{}'!", sheet_name.replace('\'', "''"));
        let qualify = |raw: &mut String| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let (wrapped, inner) = if trimmed.starts_with('(') && trimmed.ends_with(')') && trimmed.len() >= 2 {
                (true, &trimmed[1..trimmed.len() - 1])
            } else {
                (false, trimmed)
            };
            let mut changed = false;
            let mut parts: Vec<String> = Vec::new();
            let bytes = inner.as_bytes();
            let mut seg_start = 0usize;
            let mut in_quotes = false;
            let mut i = 0usize;
            while i <= bytes.len() {
                let at_split = if i == bytes.len() {
                    true
                } else {
                    match bytes[i] {
                        b'\'' => {
                            if in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                                i += 2;
                                continue;
                            }
                            in_quotes = !in_quotes;
                            false
                        }
                        b',' if !in_quotes => true,
                        _ => false,
                    }
                };
                if at_split {
                    let s = inner[seg_start..i].trim();
                    if s.is_empty() || s.contains('!') {
                        parts.push(s.to_owned());
                    } else {
                        changed = true;
                        parts.push(format!("{quoted}{s}"));
                    }
                    seg_start = i + 1;
                }
                i += 1;
            }
            if changed {
                let joined = parts.join(",");
                *raw = if wrapped { format!("({joined})") } else { joined };
            }
        };
        qualify(&mut self.source_range);
        qualify(&mut self.title_ref);
        qualify(&mut self.x_axis.title_ref);
        qualify(&mut self.y_axis.title_ref);
        qualify(&mut self.y2_axis.title_ref);
        for r in &mut self.extra_refs {
            qualify(r);
        }
        for s in &mut self.series {
            qualify(&mut s.name_ref);
            qualify(&mut s.cat_ref);
            qualify(&mut s.val_ref);
            qualify(&mut s.size_ref);
            for raw in &mut s.raw_custom_err_bars {
                let _ = rewrite_xml_fragment_formulas(raw, "numRef", false, |old| {
                    let mut tmp = old.to_owned();
                    qualify(&mut tmp);
                    tmp
                });
            }
            if !s.raw_ser_ext.is_empty() && s.raw_ser_ext.contains("datalabelsRange") {
                let _ = rewrite_xml_fragment_formulas(&mut s.raw_ser_ext, "datalabelsRange", false, |old| {
                    let mut tmp = old.to_owned();
                    qualify(&mut tmp);
                    tmp
                });
            }
        }
    }

    /// 筛选后是否仍有至少一个可见系列和可见类别（用于画布提示「已筛选隐藏全部数据」）。
    pub fn has_visible_data_after_filter(&self) -> bool {
        if !self.series.iter().any(|s| !s.hidden) {
            return false;
        }
        let total = self.category_count();
        if total == 0 {
            return true;
        }
        self.active_hidden_category_count() < total
    }

    /// 生成供渲染、交互命中、统计摘要与 SVG 导出使用的有效图表视图。
    ///
    /// 未启用类别筛选或名称模式覆写时零拷贝借用 `self`（零分配）；
    /// 启用后按 `hidden_categories` 与 `series_name_mode`/`cat_name_mode` 过滤各系列数据点并重映射逐点配色与瀑布汇总下标，
    /// 保持系列下标不变以兼容图例点击与 `series_rgb`。
    pub fn effective_for_display(&self) -> std::borrow::Cow<'_, Chart> {
        if self.hidden_categories.is_empty()
            && self.series.iter().all(|s| s.source_hidden.is_empty()
                || (s.point_colors.is_empty() && self.analytics.waterfall_totals.is_empty()
                    && self.analytics.waterfall_deltas.is_empty()))
            && self.series_name_mode.is_auto()
            && self.cat_name_mode.is_auto()
        {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut out = self.clone();
        let normalized_hidden: std::borrow::Cow<'_, [usize]> =
            if self.hidden_categories.windows(2).all(|w| w[0] < w[1]) {
                std::borrow::Cow::Borrowed(&self.hidden_categories)
            } else {
                let mut v = self.hidden_categories.clone();
                v.sort_unstable();
                v.dedup();
                std::borrow::Cow::Owned(v)
            };
        let hidden = normalized_hidden.as_ref();
        // Worksheet filtering compresses the live cache. Chart filters and
        // per-point metadata remain indexed by their authored source positions.
        let merged = |s: &Series| {
            let mut indices = s.source_hidden.clone();
            indices.extend_from_slice(hidden);
            indices.sort_unstable();
            indices.dedup();
            indices
        };
        let remap_index = |idx: usize, omitted: &[usize]| {
            omitted.binary_search(&idx).err().map(|before| idx - before)
        };
        let hide_ser_names = !self.series_name_mode.is_auto();
        let hide_cat_names = !self.cat_name_mode.is_auto();

        for s in &mut out.series {
            let filtered: std::borrow::Cow<'_, [usize]> = if s.source_hidden.is_empty() {
                std::borrow::Cow::Borrowed(hidden)
            } else {
                std::borrow::Cow::Owned(hidden.iter().filter_map(|&idx| s.visible_index(idx)).collect())
            };
            let is_hidden = |idx: usize| filtered.binary_search(&idx).is_ok();
            if hide_ser_names {
                s.name.clear();
            }
            let orig_len = s
                .cats
                .len()
                .max(s.vals.len())
                .max(s.xv.len())
                .max(s.sizes.len());
            if hide_cat_names {
                if matches!(self.kind, ChartKind::Waterfall | ChartKind::BoxWhisker) {
                    let mut keys = std::mem::take(&mut s.cats);
                    let mut index = 0;
                    keys.retain(|_| {
                        let keep = !is_hidden(index);
                        index += 1;
                        keep
                    });
                    s.analysis_categories = Some(keys);
                }
                s.cats = (0..orig_len)
                    .filter(|&k| !is_hidden(k))
                    .map(|k| (s.source_index(k) + 1).to_string())
                    .collect();
            } else if !hidden.is_empty() && !s.cats.is_empty() {
                s.cats = s
                    .cats
                    .iter()
                    .enumerate()
                    .filter(|&(k, _)| !is_hidden(k))
                    .map(|(_, c)| c.clone())
                    .collect();
            }
            if !hidden.is_empty() {
                if !s.vals.is_empty() {
                    s.vals = s
                        .vals
                        .iter()
                        .enumerate()
                        .filter(|&(k, _)| !is_hidden(k))
                        .map(|(_, &v)| v)
                        .collect();
                }
                if !s.xv.is_empty() {
                    s.xv = s
                        .xv
                        .iter()
                        .enumerate()
                        .filter(|&(k, _)| !is_hidden(k))
                        .map(|(_, &v)| v)
                        .collect();
                }
                if !s.sizes.is_empty() {
                    s.sizes = s
                        .sizes
                        .iter()
                        .enumerate()
                        .filter(|&(k, _)| !is_hidden(k))
                        .map(|(_, &v)| v)
                        .collect();
                }
            }
            if !s.point_colors.is_empty() {
                let omitted = merged(s);
                s.point_colors = s.point_colors.iter().filter_map(|&(i, rgb)| {
                    remap_index(i, &omitted).map(|idx| (idx, rgb))
                }).collect();
            }
            s.source_hidden.clear();
        }
        if (!out.analytics.waterfall_totals.is_empty() || !out.analytics.waterfall_deltas.is_empty())
            && let Some(series) = self.series.first()
        {
            let omitted = merged(series);
            out.analytics.waterfall_deltas = out.analytics.waterfall_deltas.iter()
                .filter_map(|&idx| remap_index(idx, &omitted)).collect();
            out.analytics.waterfall_totals = out.analytics.waterfall_totals.iter()
                .filter_map(|&idx| remap_index(idx, &omitted)).collect();
        }

        out.hidden_categories.clear();
        out.series_name_mode = ChartNameSource::Auto;
        out.cat_name_mode = ChartNameSource::Auto;
        std::borrow::Cow::Owned(out)
    }

    /// Lightweight metadata-only clone of this `Chart` with all per-point series arrays
    /// (`cats`, `vals`, `xv`, `sizes`) left empty. Preserves `uid`, layout/style/axis/label/
    /// analytics settings, source references, and per-series config metadata.
    pub fn clone_without_series_data(&self) -> Self {
        Self {
            uid: self.uid,
            rotation: self.rotation,
            picture_depth: self.picture_depth,
            kind: self.kind,
            title: self.title.clone(),
            title_ref: self.title_ref.clone(),
            extra_refs: self.extra_refs.clone(),
            series: self.series.iter().map(Series::clone_without_data).collect(),
            legend: self.legend,
            anchor: self.anchor,
            placement: self.placement,
            lock_aspect: self.lock_aspect,
            legend_pos: self.legend_pos.clone(),
            part: self.part.clone(),
            drawing: self.drawing.clone(),
            show_labels: self.show_labels,
            label_opts: LabelOpts {
                show_cat: self.label_opts.show_cat,
                show_ser: self.label_opts.show_ser,
                show_pct: self.label_opts.show_pct,
                show_legend_key: self.label_opts.show_legend_key,
                leader_lines: self.label_opts.leader_lines,
                position: self.label_opts.position.clone(),
                num_fmt: self.label_opts.num_fmt.clone(),
                raw_dlbls: Vec::new(),
                raw_dlbls_ext: String::new(),
            },
            radar_style: self.radar_style.clone(),
            ref_fixes: Vec::new(),
            axis_x: self.axis_x.clone(),
            axis_y: self.axis_y.clone(),
            y_fmt: self.y_fmt.clone(),
            y_min: self.y_min,
            y_max: self.y_max,
            subtitle: self.subtitle.clone(),
            source_range: self.source_range.clone(),
            pivot_source: self.pivot_source.clone(),
            style: self.style.clone(),
            x_axis: self.x_axis.clone(),
            y_axis: self.y_axis.clone(),
            y2_axis: self.y2_axis.clone(),
            ref_lines: self.ref_lines.clone(),
            analytics: self.analytics.clone(),
            hidden_categories: self.hidden_categories.clone(),
            series_name_mode: self.series_name_mode,
            cat_name_mode: self.cat_name_mode,
            content_dirty: self.content_dirty,
            is_chartex: self.is_chartex,
        }
    }

    /// Exact 128-bit digest of `hidden_categories` covering every index with zero sampling blind spots.
    #[inline]
    pub fn hidden_categories_hash(&self) -> u128 {
        hash_usize_slice_128(&self.hidden_categories)
    }

    /// Fast visual & data content hash covering all style/axis/label/analytics/series metadata,
    /// every hidden category index (`hidden_categories`), and every numeric data point
    /// (`vals`, `xv`, `sizes`), plus categories (exact up to 4096 labels, head/tail/strided beyond).
    /// Independent of `uid` and `anchor`.
    pub fn content_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let hash_axis = |ax: &AxisConfig, h: &mut std::collections::hash_map::DefaultHasher| {
            ax.title.hash(h);
            ax.title_ref.hash(h);
            ax.min.map(f64::to_bits).hash(h);
            ax.max.map(f64::to_bits).hash(h);
            ax.major_unit.map(f64::to_bits).hash(h);
            ax.log_base.map(f64::to_bits).hash(h);
            ax.reverse.hash(h);
            ax.num_fmt.hash(h);
            ax.show_major_grid.hash(h);
            ax.show_minor_grid.hash(h);
            ax.hidden.hash(h);
            ax.is_date_axis.hash(h);
            ax.base_time_unit.hash(h);
            ax.major_time_unit.hash(h);
            ax.minor_time_unit.hash(h);
        };
        self.rotation.hash(&mut h);
        self.kind.hash(&mut h);
        self.title.hash(&mut h);
        self.title_ref.hash(&mut h);
        self.extra_refs.hash(&mut h);
        self.subtitle.hash(&mut h);
        self.legend.hash(&mut h);
        self.legend_pos.hash(&mut h);
        self.show_labels.hash(&mut h);
        self.label_opts.show_cat.hash(&mut h);
        self.label_opts.show_ser.hash(&mut h);
        self.label_opts.show_pct.hash(&mut h);
        self.label_opts.show_legend_key.hash(&mut h);
        self.label_opts.leader_lines.hash(&mut h);
        self.label_opts.position.hash(&mut h);
        self.label_opts.num_fmt.hash(&mut h);
        self.radar_style.hash(&mut h);
        self.axis_x.hash(&mut h);
        self.axis_y.hash(&mut h);
        self.y_fmt.hash(&mut h);
        self.y_min.map(f64::to_bits).hash(&mut h);
        self.y_max.map(f64::to_bits).hash(&mut h);
        self.style.theme.hash(&mut h);
        self.style.rounded_bars.hash(&mut h);
        self.style.show_card_shadow.hash(&mut h);
        self.style.transparent_bg.hash(&mut h);
        self.style.gap_width.hash(&mut h);
        self.style.hole_size.hash(&mut h);
        self.style.first_slice_ang.hash(&mut h);
        self.style.pie_explosion.hash(&mut h);
        self.style.plot_vis_only.hash(&mut h);
        self.style.blank_policy.hash(&mut h);
        self.style.switch_row_col.hash(&mut h);
        self.style.bg_color.hash(&mut h);
        self.style.border_color.hash(&mut h);
        self.style.no_border.hash(&mut h);
        self.style.effective_border_width_px().to_bits().hash(&mut h);
        self.style.effective_font_scale_pct().hash(&mut h);
        hash_axis(&self.x_axis, &mut h);
        hash_axis(&self.y_axis, &mut h);
        hash_axis(&self.y2_axis, &mut h);
        self.analytics.highlight_extrema.hash(&mut h);
        self.analytics.show_growth_badge.hash(&mut h);
        self.analytics.show_summary_bar.hash(&mut h);
        self.analytics.show_pareto_line.hash(&mut h);
        self.analytics.hist_bins.hash(&mut h);
        self.analytics.waterfall_totals.hash(&mut h);
        self.analytics.waterfall_deltas.hash(&mut h);
        self.analytics.center_kpi_title.hash(&mut h);
        self.analytics.show_center_kpi.hash(&mut h);
        self.series_name_mode.hash(&mut h);
        self.cat_name_mode.hash(&mut h);
        self.hidden_categories.len().hash(&mut h);
        self.hidden_categories_hash().hash(&mut h);
        self.is_chartex.hash(&mut h);
        self.ref_lines.len().hash(&mut h);
        for rl in &self.ref_lines {
            rl.label.hash(&mut h);
            rl.axis.hash(&mut h);
            std::mem::discriminant(&rl.mode).hash(&mut h);
            match rl.mode {
                RefLineMode::Fixed(v) | RefLineMode::Percentile(v) => v.to_bits().hash(&mut h),
                RefLineMode::Band { low, high } => {
                    low.to_bits().hash(&mut h);
                    high.to_bits().hash(&mut h);
                }
                _ => {}
            }
            rl.color.hash(&mut h);
            rl.dash.hash(&mut h);
        }
        self.series.len().hash(&mut h);
        for s in &self.series {
            s.name.hash(&mut h);
            s.color.hash(&mut h);
            s.kind.hash(&mut h);
            s.secondary.hash(&mut h);
            s.smooth.hash(&mut h);
            s.stepped.hash(&mut h);
            s.marker.hash(&mut h);
            s.line_width.to_bits().hash(&mut h);
            s.dash.hash(&mut h);
            s.hidden.hash(&mut h);
            s.point_colors.hash(&mut h);
            s.source_hidden.hash(&mut h);
            s.analysis_categories.hash(&mut h);
            s.trendlines.len().hash(&mut h);
            for tl in &s.trendlines {
                tl.kind.hash(&mut h);
                tl.name.hash(&mut h);
                tl.forward.to_bits().hash(&mut h);
                tl.backward.to_bits().hash(&mut h);
                tl.show_equation.hash(&mut h);
                tl.show_r2.hash(&mut h);
                tl.color.hash(&mut h);
                tl.dash.hash(&mut h);
            }
            s.error_bars.is_some().hash(&mut h);
            if let Some(eb) = &s.error_bars {
                std::mem::discriminant(&eb.kind).hash(&mut h);
                match eb.kind {
                    ErrorBarKind::Fixed(v)
                    | ErrorBarKind::Percent(v)
                    | ErrorBarKind::StdDev(v) => v.to_bits().hash(&mut h),
                    ErrorBarKind::StdErr => {}
                }
                eb.dir.hash(&mut h);
                eb.color.hash(&mut h);
            }
            s.raw_custom_err_bars.hash(&mut h);
            s.vals.len().hash(&mut h);
            hash_f64_slice_128(&s.vals).hash(&mut h);
            s.xv.len().hash(&mut h);
            hash_f64_slice_128(&s.xv).hash(&mut h);
            s.sizes.len().hash(&mut h);
            hash_f64_slice_128(&s.sizes).hash(&mut h);
            let clen = s.cats.len();
            clen.hash(&mut h);
            if clen <= 4096 {
                for c in &s.cats {
                    c.hash(&mut h);
                }
            } else {
                for c in &s.cats[..128] {
                    c.hash(&mut h);
                }
                for c in &s.cats[clen - 128..] {
                    c.hash(&mut h);
                }
                let step = (clen / 512).max(1);
                let mut i = 128usize;
                while i + 128 < clen {
                    s.cats[i].hash(&mut h);
                    i += step;
                }
            }
        }
        h.finish()
    }

    /// Primary category-indexing reference (`cat_ref` of first series that has one, else `val_ref`).
    /// Returns `(series_idx, is_cat_ref, ref_str)`.
    pub(crate) fn primary_category_ref(&self) -> Option<(usize, bool, String)> {
        for (i, s) in self.series.iter().enumerate() {
            if !s.cat_ref.is_empty() {
                return Some((i, true, s.cat_ref.clone()));
            }
        }
        for (i, s) in self.series.iter().enumerate() {
            if !s.val_ref.is_empty() {
                return Some((i, false, s.val_ref.clone()));
            }
        }
        None
    }

    /// The reference that gives point numbers their meaning. `None`: this chart keeps no
    /// point numbers that would have to follow their records.
    pub(crate) fn point_index_ref(&self) -> Option<(usize, bool, String)> {
        (!self.hidden_categories.is_empty() || !self.analytics.waterfall_totals.is_empty() || !self.analytics.waterfall_deltas.is_empty())
            .then(|| self.primary_category_ref())
            .flatten()
    }

    /// Remap and prune `hidden_categories` and the waterfall totals using the pre-rewrite primary category reference,
    /// the post-rewrite reference now stored on `self`, and a coordinate mapping closure for
    /// cells on `target_sheet`.
    pub(crate) fn remap_point_indices_with(
        &mut self,
        old_cat: Option<&(usize, bool, String)>,
        target_sheet: &str,
        own_sheet: &str,
        mut map_cell: impl FnMut(u32, u32) -> Option<(u32, u32)>,
    ) -> bool {
        let Some(&(si, is_cat, ref old_ref)) = old_cat else {
            return false;
        };
        let Some(old_areas) = parse_chart_ref_areas(old_ref, own_sheet) else {
            return false;
        };
        if !old_areas
            .iter()
            .any(|(sh, _)| sh.eq_ignore_ascii_case(target_sheet))
        {
            return false;
        }
        let new_ref = self
            .series
            .get(si)
            .map(|s| if is_cat { s.cat_ref.as_str() } else { s.val_ref.as_str() })
            .unwrap_or("");
        let new_areas = parse_chart_ref_areas(new_ref, own_sheet);
        let new_areas = match new_areas {
            Some(areas) => areas,
            None => {
                // Entire referenced range was invalidated (e.g. `#REF!`); prune hidden categories
                // that belonged to `target_sheet`.
                if new_ref.contains("#REF!") || new_ref.is_empty() {
                    Vec::new()
                } else {
                    return false;
                }
            }
        };

        let mut remap = |indices: &[usize]| {
            let mut next = Vec::with_capacity(indices.len());
            for &idx in indices {
                let Some((sh_name, old_r, old_c)) = area_index_to_cell(&old_areas, idx) else {
                    continue;
                };
                let mapped = if sh_name.eq_ignore_ascii_case(target_sheet) {
                    map_cell(old_r, old_c)
                } else {
                    Some((old_r, old_c))
                };
                let Some((new_r, new_c)) = mapped else {
                    continue;
                };
                next.extend(cell_to_area_index(&new_areas, sh_name, new_r, new_c));
            }
            next.sort_unstable();
            next.dedup();
            next
        };
        let hidden = remap(&self.hidden_categories);
        let totals = remap(&self.analytics.waterfall_totals);
        let deltas = remap(&self.analytics.waterfall_deltas);
        let changed = hidden != self.hidden_categories || totals != self.analytics.waterfall_totals
            || deltas != self.analytics.waterfall_deltas;
        if changed {
            self.hidden_categories = hidden;
            self.analytics.waterfall_totals = totals;
            self.analytics.waterfall_deltas = deltas;
            self.content_dirty = true;
        }
        changed
    }

    /// 插删行列后改写系列引用与 source_range，并同步重映射/裁剪 `hidden_categories`
    pub fn rewrite_refs(&mut self, shift: &crate::refs::Shift) -> bool {
        self.rewrite_mapped_refs(&crate::refs::MappedShift {
            shift,
            insertions: &[],
        })
    }

    pub(crate) fn rewrite_mapped_refs(&mut self, shift: &crate::refs::MappedShift) -> bool {
        let old_cat = self.point_index_ref();
        let mut changed = self.rewrite_refs_with(|r| crate::refs::rewrite_mapped(r, shift));
        if old_cat.is_some() {
            let target = shift.target_sheet.as_str();
            let own = shift.own_sheet.as_str();
            changed |= self.remap_point_indices_with(old_cat.as_ref(), target, own, |r, c| {
                map_cell_by_mapped_shift(shift, r, c)
            });
        }
        changed
    }

    /// 按统一坐标变换改写图表所有系列引用（含 `ref_fixes`）、`source_range` 与 `hidden_categories`。
    pub fn rewrite_with_transform(
        &mut self,
        transform: &crate::transform::CoordTransform,
        target_sheet: &str,
        own_sheet: &str,
    ) -> bool {
        let old_cat = self.point_index_ref();
        let mut changed =
            self.rewrite_refs_with(|r| transform.rewrite_formula(r, target_sheet, own_sheet));
        if old_cat.is_some() {
            changed |=
                self.remap_point_indices_with(old_cat.as_ref(), target_sheet, own_sheet, |r, c| {
                    map_cell_by_transform(transform, r, c)
                });
        }
        changed
    }

    pub(crate) fn rewrite_refs_with(&mut self, mut rewrite: impl FnMut(&str) -> String) -> bool {
        let mut changed = false;
        for s in self.series.iter_mut() {
            for r in [&mut s.name_ref, &mut s.cat_ref, &mut s.val_ref, &mut s.size_ref] {
                if r.is_empty() {
                    continue;
                }
                let nf = rewrite(r);
                if nf != *r {
                    self.ref_fixes.push((r.clone(), nf.clone()));
                    *r = nf;
                    changed = true;
                }
            }
            for raw in s.raw_custom_err_bars.iter_mut() {
                let fixes = rewrite_xml_fragment_formulas(raw, "numRef", true, &mut rewrite);
                if !fixes.is_empty() {
                    self.ref_fixes.extend(fixes);
                    changed = true;
                }
            }
            if !s.raw_ser_ext.is_empty() && s.raw_ser_ext.contains("datalabelsRange") {
                let fixes =
                    rewrite_xml_fragment_formulas(&mut s.raw_ser_ext, "datalabelsRange", true, &mut rewrite);
                if !fixes.is_empty() {
                    self.ref_fixes.extend(fixes);
                    changed = true;
                }
            }
        }
        for r in [
            &mut self.title_ref,
            &mut self.x_axis.title_ref,
            &mut self.y_axis.title_ref,
            &mut self.y2_axis.title_ref,
        ] {
            if r.is_empty() {
                continue;
            }
            let nf = rewrite(r);
            if nf != *r {
                self.ref_fixes.push((r.clone(), nf.clone()));
                *r = nf;
                changed = true;
            }
        }
        for r in self.extra_refs.iter_mut() {
            if r.is_empty() {
                continue;
            }
            let nf = rewrite(r);
            if nf != *r {
                self.ref_fixes.push((r.clone(), nf.clone()));
                *r = nf;
                changed = true;
            }
        }
        if !self.source_range.is_empty() {
            let nf = rewrite(&self.source_range);
            if nf != self.source_range {
                self.source_range = nf;
                changed = true;
            }
        }
        changed
    }
}

/// 解析某张表的图表
pub fn load_charts(path: &Path, sheet_name: &str) -> Result<Vec<Chart>> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(sheet_path) = targets.get(sheet_name) else {
        return Ok(Vec::new());
    };
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let theme = load_theme_book_from_zip(&mut zip);
    load_charts_for_part(&mut zip, sheet_path, None, Some(&theme))
}

fn load_theme_book_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> crate::style_theme::ThemeBook {
    let theme_part = crate::style_theme::read_zip_text_ci(zip, "xl/_rels/workbook.xml.rels")
        .and_then(|rels| crate::style_theme::parse_workbook_style_theme_rels(&rels).1);
    let palette = crate::style_theme::read_theme_xml_from_zip(zip, theme_part.as_deref())
        .map(|xml| crate::style_theme::parse_palette(&xml))
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| crate::style_theme::DEFAULT_THEME_PALETTE.to_vec());
    crate::style_theme::ThemeBook {
        palette,
        ..Default::default()
    }
}

fn load_charts_for_part<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheet_path: &str,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
    theme: Option<&crate::style_theme::ThemeBook>,
) -> Result<Vec<Chart>> {
    let dbg = std::env::var("SC_CHART_DBG").is_ok();
    let rels_path = crate::package_rels::part_for(sheet_path);
    if zip.index_for_name(&rels_path).is_none() {
        return Ok(Vec::new());
    }
    let rels_xml = crate::xlsx::read_zip_text(zip, &rels_path)?;
    let Some(drawing_path) =
        crate::package_rels::list(&rels_xml).iter().find(|rel| rel.is("drawing")).and_then(|rel| rel.part(&rels_path))
    else {
        if dbg {
            eprintln!("[chart] sheet rels 里没有 drawing 关系");
        }
        return Ok(Vec::new());
    };
    let drawing_xml: std::sync::Arc<str> = match drawing_cache {
        Some(cache) => cache.get_or_read_result(zip, &drawing_path)?,
        None => crate::xlsx::read_zip_text(zip, &drawing_path)?.into(),
    };

    let anchors = parse_drawing_anchors_full(&drawing_xml);
    if anchors.is_empty() {
        return Ok(Vec::new());
    }

    let d_rels = crate::package_rels::part_for(&drawing_path);
    let d_rels_ok = zip.index_for_name(&d_rels).is_some();
    if !d_rels_ok {
        anyhow::bail!("drawing 部件 {drawing_path} 有图表引用，但缺少关系部件 {d_rels}");
    }
    let d_rels_xml = crate::xlsx::read_zip_text(zip, &d_rels)?;
    let chart_targets: HashMap<String, (String, bool)> = crate::package_rels::list(&d_rels_xml)
        .into_iter()
        .filter(|rel| !rel.id.is_empty() && (rel.is("chart") || rel.is("chartEx")))
        .filter_map(|rel| Some((rel.id.clone(), (rel.part(&d_rels)?, rel.is("chartEx")))))
        .collect();

    if dbg {
        eprintln!("[chart] drawing={drawing_path} 关系={:?}", chart_targets);
        eprintln!("[chart] 锚点={:?}", anchors);
    }
    let mut out = Vec::new();
    let frames = crate::chart_write::chart_frame_layouts(&drawing_xml);
    for (n, parsed_anchor) in anchors.into_iter().enumerate() {
        let anchor = parsed_anchor.anchor;
        let placement = parsed_anchor.placement;
        let rid = parsed_anchor.rid;
        let (cp, is_ex) = chart_targets
            .get(&rid)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("drawing 里的图表引用 {rid} 在关系部件中不存在"))?;
        let cx = crate::xlsx::read_zip_text(zip, &cp)?;
        // 严格良构校验：截断/半截 XML 直接报错
        let mut r = Reader::from_str(&cx);
        r.config_mut().check_end_names = true;
        let mut depth: i32 = 0;
        loop {
            match r.read_event() {
                Ok(Event::Start(_)) => depth += 1,
                Ok(Event::End(_)) => depth -= 1,
                Ok(Event::Eof) => {
                    if depth != 0 {
                        anyhow::bail!("图表部件 {cp} 的 XML 在元素内被截断");
                    }
                    break;
                }
                Err(e) => anyhow::bail!("图表部件 {cp} 的 XML 不完整：{e}"),
                _ => {}
            }
        }
        let mut ch = if is_ex {
            parse_chartex(&cx)
        } else {
            parse_chart_with_theme(&cx, theme)
        }
        .unwrap_or_else(|| Chart {
            kind: ChartKind::Unknown,
            title: if is_ex {
                chartex_title(&cx)
            } else {
                String::new()
            },
            extra_refs: if is_ex {
                extract_chartex_public_refs(&cx)
            } else {
                Vec::new()
            },
            legend: false,
            legend_pos: String::new(),
            anchor,
            is_chartex: is_ex,
            ..Chart::default()
        });
        ch.anchor = anchor;
        ch.placement = placement;
        let (rot, depth, lock_aspect) = frames.get(n).copied().unwrap_or((0, usize::MAX, false));
        ch.rotation = rot;
        ch.picture_depth = depth;
        ch.lock_aspect = lock_aspect;
        ch.part = cp;
        ch.drawing = drawing_path.clone();
        ch.is_chartex = is_ex;
        ch.content_dirty = false;
        out.push(ch);
    }
    Ok(out)
}

/// 一次把每张表的图表都读出来（key = 表序号，按 workbook.xml 顺序）
pub fn load_charts_all(
    path: &Path,
    sheets: &[Sheet],
) -> Result<std::collections::HashMap<u32, crate::model::SharedList<Chart>>> {
    load_charts_all_in(path, sheets, None, crate::model::DateSystem::D1900)
}

/// 图表分类轴要按本簿的样式与日期体系解析引用区域
pub fn load_charts_all_in(
    path: &Path,
    sheets: &[Sheet],
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
) -> Result<std::collections::HashMap<u32, crate::model::SharedList<Chart>>> {
    let targets = crate::patch::sheet_targets(path)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let theme = load_theme_book_from_zip(&mut zip);
    load_charts_all_from_zip(&mut zip, &targets, None, sheets, styles, Some(&theme), sys)
}

pub(crate) fn load_charts_all_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
    sheets: &[Sheet],
    styles: Option<&crate::style::StyleTable>,
    theme: Option<&crate::style_theme::ThemeBook>,
    sys: crate::model::DateSystem,
) -> Result<std::collections::HashMap<u32, crate::model::SharedList<Chart>>> {
    let owned_theme = if theme.is_none_or(|t| t.palette.is_empty()) {
        Some(load_theme_book_from_zip(zip))
    } else {
        None
    };
    let eff_theme = owned_theme.as_ref().or(theme);
    let mut out = std::collections::HashMap::new();
    for (idx, sheet) in sheets.iter().enumerate() {
        let name = &sheet.name;
        let Some(part) = targets.get(name) else {
            continue;
        };
        let mut list = load_charts_for_part(zip, part, drawing_cache, eff_theme)
            .map_err(|e| anyhow::anyhow!("读取工作表 {name} 的图表失败：{e:#}"))?;
        for chart in &mut list {
            resolve_series_in_sheets(chart, sheets, idx, styles, sys);
        }
        if !list.is_empty() {
            out.insert(idx as u32, list.into());
        }
    }
    Ok(out)
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedChartAnchor {
    pub anchor: (u32, u32, u32, u32),
    pub placement: ChartPlacement,
    pub rid: String,
}

fn next_hidden_end(idx: u32, h1: &[(u32, u32)], h2: &[(u32, u32)]) -> Option<u32> {
    let find = |iv: &[(u32, u32)]| -> Option<u32> {
        let p = iv.partition_point(|&(lo, _)| lo <= idx);
        (p > 0 && idx <= iv[p - 1].1).then(|| iv[p - 1].1)
    };
    match (find(h1), find(h2)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn next_hidden_start_after(idx: u32, h1: &[(u32, u32)], h2: &[(u32, u32)]) -> Option<u32> {
    let find = |iv: &[(u32, u32)]| -> Option<u32> {
        let p = iv.partition_point(|&(lo, _)| lo <= idx);
        iv.get(p).map(|&(lo, _)| lo)
    };
    match (find(h1), find(h2)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn visible_axis_span_px(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    start: u32,
    end: u32,
) -> f64 {
    if end <= start {
        return 0.0;
    }
    if h1.is_empty() && h2.is_empty() {
        return (axis.pos(end) - axis.pos(start)).max(0.0) as f64;
    }
    let mut cur = start;
    let mut sum = 0.0f64;
    while cur < end {
        if let Some(hi) = next_hidden_end(cur, h1, h2) {
            cur = hi.saturating_add(1);
            continue;
        }
        let seg_end = next_hidden_start_after(cur, h1, h2).map_or(end, |lo| lo.min(end));
        if seg_end > cur {
            sum += (axis.pos(seg_end) - axis.pos(cur)).max(0.0) as f64;
            cur = seg_end;
        } else {
            break;
        }
    }
    sum
}

fn advance_visible_axis(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    start: u32,
    delta_px: f64,
    max_idx: u32,
) -> u32 {
    if delta_px <= 0.0 || start >= max_idx {
        return start.min(max_idx);
    }
    if h1.is_empty() && h2.is_empty() {
        let target = axis.pos(start) + delta_px as f32;
        let idx = axis.index_at(target).min(max_idx);
        return if target > axis.pos(idx) + 0.5 {
            idx.saturating_add(1).min(max_idx)
        } else {
            idx
        };
    }
    let mut cur = start;
    let mut rem = delta_px;
    while cur < max_idx && rem > 0.5 {
        if let Some(hi) = next_hidden_end(cur, h1, h2) {
            cur = hi.saturating_add(1);
            continue;
        }
        let seg_end = next_hidden_start_after(cur, h1, h2).map_or(max_idx, |lo| lo.min(max_idx));
        let seg_px = (axis.pos(seg_end) - axis.pos(cur)).max(0.0) as f64;
        if rem <= seg_px {
            let target = axis.pos(cur) + rem as f32;
            let idx = axis.index_at(target).min(seg_end);
            return if target > axis.pos(idx) + 0.5 {
                idx.saturating_add(1).min(max_idx)
            } else {
                idx
            };
        }
        rem -= seg_px;
        cur = seg_end;
    }
    cur.min(max_idx)
}

fn snap_visible_axis_edge(
    axis: &crate::layout::Axis,
    h1: &[(u32, u32)],
    h2: &[(u32, u32)],
    start: u32,
    delta_px: f64,
    max_idx: u32,
) -> u32 {
    if delta_px <= 0.0 || start >= max_idx {
        return start.min(max_idx);
    }
    if h1.is_empty() && h2.is_empty() {
        let target = axis.pos(start) + delta_px as f32;
        let idx = axis.index_at(target).min(max_idx);
        let size = axis.size(idx).max(0.0);
        let into = (target - axis.pos(idx)).max(0.0);
        return if idx < max_idx && size > 0.0 && into > size * 0.5 {
            idx.saturating_add(1)
        } else {
            idx
        };
    }
    let mut cur = start;
    let mut rem = delta_px;
    while cur < max_idx && rem > 0.0 {
        if let Some(hi) = next_hidden_end(cur, h1, h2) {
            cur = hi.saturating_add(1);
            continue;
        }
        let seg_end = next_hidden_start_after(cur, h1, h2).map_or(max_idx, |lo| lo.min(max_idx));
        let seg_px = (axis.pos(seg_end) - axis.pos(cur)).max(0.0) as f64;
        if rem <= seg_px {
            let target = axis.pos(cur) + rem as f32;
            let idx = axis.index_at(target).min(seg_end);
            let size = axis.size(idx).max(0.0);
            let into = (target - axis.pos(idx)).max(0.0);
            return if idx < max_idx && size > 0.0 && into > size * 0.5 {
                idx.saturating_add(1)
            } else {
                idx
            };
        }
        rem -= seg_px;
        cur = seg_end;
    }
    cur.min(max_idx)
}

/// twoCellAnchor / oneCellAnchor / absoluteAnchor：解析单元格锚点、自由尺寸与图表 r:id
///
/// 严格跟踪 `<mc:AlternateContent>` / `<mc:Choice>` / `<mc:Fallback>` 嵌套：
/// 当 `<mc:Choice>` 已产出图表锚点时，忽略同组 `<mc:Fallback>` 内的备用锚点/图表引用。
pub(crate) fn parse_drawing_anchors_full(xml: &str) -> Vec<ParsedChartAnchor> {
    if !xml.contains("chart") {
        return Vec::new();
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum McBranch {
        None,
        Choice,
        Fallback,
    }
    struct McFrame {
        branch: McBranch,
        choice_has_chart: bool,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AnchorKind {
        TwoCell,
        OneCell,
        Absolute,
    }
    struct AnchorState {
        kind: AnchorKind,
        from: Option<(u32, u32, i64, i64)>,
        to: Option<(u32, u32, i64, i64)>,
        pos: Option<(i64, i64)>,
        ext: Option<(i64, i64)>,
        in_from: bool,
        in_to: bool,
        in_frame: bool,
        cur_marker: (Option<u32>, Option<u32>, i64, i64),
        chart_rid: Option<String>,
    }

    let mut reader = Reader::from_str(xml);
    let mut mc_stack: Vec<McFrame> = Vec::new();
    let mut anchor: Option<AnchorState> = None;
    let mut text_tag: Option<&'static str> = None;
    let mut text_buf = String::new();
    let mut out = Vec::new();

    let is_suppressed_fallback = |stack: &[McFrame]| -> bool {
        stack
            .iter()
            .any(|f| f.branch == McBranch::Fallback && f.choice_has_chart)
    };
    let mark_choice_has_chart = |stack: &mut [McFrame]| {
        for f in stack.iter_mut() {
            if f.branch == McBranch::Choice {
                f.choice_has_chart = true;
            }
        }
    };
    let attr_val = |e: &quick_xml::events::BytesStart<'_>, target_local: &str| -> Option<String> {
        for a in e.attributes().flatten() {
            let k = a.key.as_ref();
            if k == target_local || local(k) == target_local {
                return Some(crate::model::xml_unescape(&a.value.to_string()));
            }
        }
        None
    };
    let rel_id_attr = |e: &quick_xml::events::BytesStart<'_>| -> Option<String> {
        for a in e.attributes().flatten() {
            let k = a.key.as_ref();
            if !k.starts_with("xmlns:") && (k.ends_with(":id") || k == "id") {
                return Some(crate::model::xml_unescape(&a.value.to_string()));
            }
        }
        None
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                match name {
                    "AlternateContent" => {
                        mc_stack.push(McFrame {
                            branch: McBranch::None,
                            choice_has_chart: false,
                        });
                    }
                    "Choice" => {
                        if let Some(f) = mc_stack.last_mut() {
                            f.branch = McBranch::Choice;
                        }
                    }
                    "Fallback" => {
                        if let Some(f) = mc_stack.last_mut() {
                            f.branch = McBranch::Fallback;
                        }
                    }
                    "twoCellAnchor" | "oneCellAnchor" | "absoluteAnchor"
                        if anchor.is_none() && !is_suppressed_fallback(&mc_stack) =>
                    {
                        let kind = match name {
                            "oneCellAnchor" => AnchorKind::OneCell,
                            "absoluteAnchor" => AnchorKind::Absolute,
                            _ => AnchorKind::TwoCell,
                        };
                        anchor = Some(AnchorState {
                            kind,
                            from: None,
                            to: None,
                            pos: None,
                            ext: None,
                            in_from: false,
                            in_to: false,
                            in_frame: false,
                            cur_marker: (None, None, 0, 0),
                            chart_rid: None,
                        });
                    }
                    "from" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut() {
                            a.in_from = true;
                            a.cur_marker = (None, None, 0, 0);
                        }
                    }
                    "to" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut() {
                            a.in_to = true;
                            a.cur_marker = (None, None, 0, 0);
                        }
                    }
                    "col" if anchor.as_ref().is_some_and(|a| a.in_from || a.in_to) => {
                        text_tag = Some("col");
                        text_buf.clear();
                    }
                    "row" if anchor.as_ref().is_some_and(|a| a.in_from || a.in_to) => {
                        text_tag = Some("row");
                        text_buf.clear();
                    }
                    "colOff" if anchor.as_ref().is_some_and(|a| a.in_from || a.in_to) => {
                        text_tag = Some("colOff");
                        text_buf.clear();
                    }
                    "rowOff" if anchor.as_ref().is_some_and(|a| a.in_from || a.in_to) => {
                        text_tag = Some("rowOff");
                        text_buf.clear();
                    }
                    "pos" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut()
                            && a.pos.is_none()
                        {
                            let x = attr_val(&e, "x").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            let y = attr_val(&e, "y").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            a.pos = Some((x, y));
                        }
                    }
                    "ext" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut()
                            && a.ext.is_none()
                        {
                            let cx = attr_val(&e, "cx").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            let cy = attr_val(&e, "cy").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            a.ext = Some((cx, cy));
                        }
                    }
                    "graphicFrame" => {
                        if let Some(a) = anchor.as_mut() {
                            a.in_frame = true;
                        }
                    }
                    "chart" if !is_suppressed_fallback(&mc_stack) => {
                        if let Some(a) = anchor.as_mut()
                            && a.chart_rid.is_none()
                            && let Some(rid) = rel_id_attr(&e)
                        {
                            a.chart_rid = Some(rid);
                            mark_choice_has_chart(&mut mc_stack);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                match name {
                    "pos" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut()
                            && a.pos.is_none()
                        {
                            let x = attr_val(&e, "x").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            let y = attr_val(&e, "y").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            a.pos = Some((x, y));
                        }
                    }
                    "ext" if anchor.as_ref().is_some_and(|a| !a.in_frame) => {
                        if let Some(a) = anchor.as_mut()
                            && a.ext.is_none()
                        {
                            let cx = attr_val(&e, "cx").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            let cy = attr_val(&e, "cy").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
                            a.ext = Some((cx, cy));
                        }
                    }
                    "chart" if !is_suppressed_fallback(&mc_stack) => {
                        if let Some(a) = anchor.as_mut()
                            && a.chart_rid.is_none()
                            && let Some(rid) = rel_id_attr(&e)
                        {
                            a.chart_rid = Some(rid);
                            mark_choice_has_chart(&mut mc_stack);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                if text_tag.is_some() {
                    text_buf.push_str(&crate::model::xml_unescape(&t));
                }
            }
            Ok(Event::End(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                match name {
                    "AlternateContent" => {
                        mc_stack.pop();
                    }
                    "Choice" | "Fallback" => {
                        if let Some(f) = mc_stack.last_mut() {
                            f.branch = McBranch::None;
                        }
                    }
                    "col" if text_tag == Some("col") => {
                        if let Some(a) = anchor.as_mut() {
                            a.cur_marker.0 = text_buf.trim().parse::<u32>().ok();
                        }
                        text_tag = None;
                    }
                    "row" if text_tag == Some("row") => {
                        if let Some(a) = anchor.as_mut() {
                            a.cur_marker.1 = text_buf.trim().parse::<u32>().ok();
                        }
                        text_tag = None;
                    }
                    "colOff" if text_tag == Some("colOff") => {
                        if let Some(a) = anchor.as_mut() {
                            a.cur_marker.2 = text_buf.trim().parse::<i64>().unwrap_or(0);
                        }
                        text_tag = None;
                    }
                    "rowOff" if text_tag == Some("rowOff") => {
                        if let Some(a) = anchor.as_mut() {
                            a.cur_marker.3 = text_buf.trim().parse::<i64>().unwrap_or(0);
                        }
                        text_tag = None;
                    }
                    "from" => {
                        if let Some(a) = anchor.as_mut()
                            && a.in_from
                        {
                            a.in_from = false;
                            if let (Some(c), Some(r)) = (a.cur_marker.0, a.cur_marker.1) {
                                a.from = Some((c, r, a.cur_marker.2, a.cur_marker.3));
                            }
                        }
                    }
                    "to" => {
                        if let Some(a) = anchor.as_mut()
                            && a.in_to
                        {
                            a.in_to = false;
                            if let (Some(c), Some(r)) = (a.cur_marker.0, a.cur_marker.1) {
                                a.to = Some((c, r, a.cur_marker.2, a.cur_marker.3));
                            }
                        }
                    }
                    "graphicFrame" => {
                        if let Some(a) = anchor.as_mut() {
                            a.in_frame = false;
                        }
                    }
                    "twoCellAnchor" | "oneCellAnchor" | "absoluteAnchor" => {
                        if let Some(a) = anchor.take()
                            && let Some(rid) = a.chart_rid
                        {
                            let (coords, placement) = match a.kind {
                                AnchorKind::OneCell => {
                                    let (fc, fr, f_col_off, f_row_off) = a.from.unwrap_or((0, 0, 0, 0));
                                    let (raw_cx, raw_cy) = a.ext.unwrap_or((0, 0));
                                    let cx = if raw_cx > 0 { raw_cx } else { DEFAULT_FREE_CHART_W_EMU };
                                    let cy = if raw_cy > 0 { raw_cy } else { DEFAULT_FREE_CHART_H_EMU };
                                    let placement = ChartPlacement::FreeSize {
                                        col_off: f_col_off,
                                        row_off: f_row_off,
                                        width_emu: cx,
                                        height_emu: cy,
                                    }
                                    .normalized();
                                    let (w_emu, h_emu) = match placement {
                                        ChartPlacement::FreeSize { width_emu, height_emu, .. } => {
                                            (width_emu, height_emu)
                                        }
                                        ChartPlacement::CellFit => {
                                            (DEFAULT_FREE_CHART_W_EMU, DEFAULT_FREE_CHART_H_EMU)
                                        }
                                    };
                                    let dcol = ((w_emu as f64 / EMU_PER_PX as f64)
                                        / crate::layout::DEFAULT_COL_W as f64)
                                        .round()
                                        .max(1.0) as u32;
                                    let drow = ((h_emu as f64 / EMU_PER_PX as f64)
                                        / crate::layout::DEFAULT_ROW_H as f64)
                                        .round()
                                        .max(1.0) as u32;
                                    let tr = fr.saturating_add(drow).min(1_048_575).max(fr.saturating_add(1));
                                    let tc = fc.saturating_add(dcol).min(16_383).max(fc.saturating_add(1));
                                    ((fr, fc, tr, tc), placement)
                                }
                                AnchorKind::Absolute => {
                                    let (raw_x, raw_y) = a.pos.unwrap_or((0, 0));
                                    let px_x = (raw_x.max(0) as f64) / EMU_PER_PX as f64;
                                    let px_y = (raw_y.max(0) as f64) / EMU_PER_PX as f64;
                                    let def_cw = crate::layout::DEFAULT_COL_W as f64;
                                    let def_rh = crate::layout::DEFAULT_ROW_H as f64;
                                    let fc = ((px_x / def_cw).floor() as u32).min(16_382);
                                    let fr = ((px_y / def_rh).floor() as u32).min(1_048_574);
                                    let col_off = ((px_x - fc as f64 * def_cw).max(0.0)
                                        * EMU_PER_PX as f64)
                                        .round() as i64;
                                    let row_off = ((px_y - fr as f64 * def_rh).max(0.0)
                                        * EMU_PER_PX as f64)
                                        .round() as i64;
                                    let (raw_cx, raw_cy) = a.ext.unwrap_or((0, 0));
                                    let cx = if raw_cx > 0 { raw_cx } else { DEFAULT_FREE_CHART_W_EMU };
                                    let cy = if raw_cy > 0 { raw_cy } else { DEFAULT_FREE_CHART_H_EMU };
                                    let placement = ChartPlacement::FreeSize {
                                        col_off,
                                        row_off,
                                        width_emu: cx,
                                        height_emu: cy,
                                    }
                                    .normalized();
                                    let (w_emu, h_emu) = match placement {
                                        ChartPlacement::FreeSize { width_emu, height_emu, .. } => {
                                            (width_emu, height_emu)
                                        }
                                        ChartPlacement::CellFit => {
                                            (DEFAULT_FREE_CHART_W_EMU, DEFAULT_FREE_CHART_H_EMU)
                                        }
                                    };
                                    let dcol = ((w_emu as f64 / EMU_PER_PX as f64) / def_cw)
                                        .round()
                                        .max(1.0) as u32;
                                    let drow = ((h_emu as f64 / EMU_PER_PX as f64) / def_rh)
                                        .round()
                                        .max(1.0) as u32;
                                    let tr = fr.saturating_add(drow).min(1_048_575).max(fr.saturating_add(1));
                                    let tc = fc.saturating_add(dcol).min(16_383).max(fc.saturating_add(1));
                                    ((fr, fc, tr, tc), placement)
                                }
                                AnchorKind::TwoCell => {
                                    let (fc, fr, _, _) = a.from.unwrap_or((0, 0, 0, 0));
                                    let (tc, tr, _, _) = match a.to {
                                        Some(v) => v,
                                        None => {
                                            let (raw_cx, raw_cy) = a.ext.unwrap_or((
                                                DEFAULT_FREE_CHART_W_EMU,
                                                DEFAULT_FREE_CHART_H_EMU,
                                            ));
                                            let cx = raw_cx as f32 / 9525.0;
                                            let cy = raw_cy as f32 / 9525.0;
                                            let dcol = (cx / crate::layout::DEFAULT_COL_W)
                                                .round()
                                                .max(1.0) as u32;
                                            let drow = (cy / crate::layout::DEFAULT_ROW_H)
                                                .round()
                                                .max(1.0) as u32;
                                            (fc.saturating_add(dcol), fr.saturating_add(drow), 0, 0)
                                        }
                                    };
                                    (
                                        (
                                            fr,
                                            fc,
                                            tr.max(fr.saturating_add(1)),
                                            tc.max(fc.saturating_add(1)),
                                        ),
                                        ChartPlacement::CellFit,
                                    )
                                }
                            };
                            out.push(ParsedChartAnchor {
                                anchor: coords,
                                placement,
                                rid,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// twoCellAnchor / oneCellAnchor：取 from 的 col/row、to 的 col/row 与内部 chart 的 r:id
#[cfg(test)]
pub(crate) fn parse_drawing_anchors(xml: &str) -> Vec<((u32, u32, u32, u32), String)> {
    parse_drawing_anchors_full(xml)
        .into_iter()
        .map(|a| (a.anchor, a.rid))
        .collect()
}

pub(crate) fn extract_attr(chunk: &str, key: &str) -> Option<String> {
    let bytes = chunk.as_bytes();
    let klen = key.len();
    let mut search = 0usize;
    while let Some(rel) = chunk[search..].find(key) {
        let i = search + rel;
        let boundary_ok = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'<' | b'/');
        let after = i + klen;
        if boundary_ok && bytes.get(after) == Some(&b'=') {
            if let Some(&q) = bytes.get(after + 1)
                && (q == b'"' || q == b'\'')
            {
                let start = after + 2;
                if let Some(end_rel) = chunk[start..].find(q as char) {
                    return Some(chunk[start..start + end_rel].to_string());
                }
            }
        }
        search = after.min(chunk.len());
    }
    None
}

fn parse_rgb_hex(hex: &str) -> Option<[u8; 3]> {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&h[0..2], 16).ok()?,
        u8::from_str_radix(&h[2..4], 16).ok()?,
        u8::from_str_radix(&h[4..6], 16).ok()?,
    ])
}

fn local(name: &str) -> &str {
    match name.rsplit_once(':') {
        Some((_, l)) => l,
        None => name,
    }
}

const CHART_NS_URI: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
const KNOWN_CHART_HOST_NS: &[(&str, &str)] = &[
    ("c", "http://schemas.openxmlformats.org/drawingml/2006/chart"),
    ("a", "http://schemas.openxmlformats.org/drawingml/2006/main"),
    ("r", "http://schemas.openxmlformats.org/officeDocument/2006/relationships"),
    ("a14", "http://schemas.microsoft.com/office/drawing/2010/main"),
    ("c14", "http://schemas.microsoft.com/office/drawing/2007/8/2/chart"),
    ("c15", "http://schemas.microsoft.com/office/drawing/2012/chart"),
    ("c16", "http://schemas.microsoft.com/office/drawing/2014/chart"),
    ("c16r2", "http://schemas.microsoft.com/office/drawing/2015/06/chart"),
    ("c16r3", "http://schemas.microsoft.com/office/drawing/2017/03/chart"),
    ("mc", "http://schemas.openxmlformats.org/markup-compatibility/2006"),
    ("xr", "http://schemas.microsoft.com/office/spreadsheetml/2014/revision"),
];

fn inject_opening_attrs(raw: &str, attrs: &str) -> Option<String> {
    if attrs.is_empty() {
        return Some(raw.to_string());
    }
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/') {
        i += 1;
    }
    if i <= 1 || i >= bytes.len() {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + attrs.len());
    out.push_str(&raw[..i]);
    out.push_str(attrs);
    out.push_str(&raw[i..]);
    Some(out)
}

fn wrap_chart_fragment_probe(fragment: &str) -> (String, usize) {
    let mut probe = String::from("<c:chartSpace");
    for &(kp, ku) in KNOWN_CHART_HOST_NS {
        probe.push_str(&format!(" xmlns:{kp}=\"{ku}\""));
    }
    probe.push('>');
    let prefix_len = probe.len();
    probe.push_str(fragment);
    probe.push_str("</c:chartSpace>");
    (probe, prefix_len)
}

/// Rewrite `<*:f>` elements inside a preserved XML fragment (e.g. `<c:errBars>` under `numRef`
/// or `<c:extLst>` under `datalabelsRange`), optionally stripping stale sibling caches.
/// Returns all `(old, new)` pairs that actually changed.
pub(crate) fn rewrite_xml_fragment_formulas(
    fragment: &mut String,
    parent_local_name: &str,
    strip_cache_on_change: bool,
    mut rewrite: impl FnMut(&str) -> String,
) -> Vec<(String, String)> {
    if fragment.is_empty() {
        return Vec::new();
    }
    let (probe, prefix_len) = wrap_chart_fragment_probe(fragment);
    let Ok(doc) = roxmltree::Document::parse(&probe) else {
        return Vec::new();
    };
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut fixes: Vec<(String, String)> = Vec::new();
    for parent in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == parent_local_name)
    {
        let Some(f_node) = parent
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "f")
        else {
            continue;
        };
        let old_raw: String = f_node
            .children()
            .filter(|c| c.is_text())
            .filter_map(|c| c.text())
            .collect();
        let old = old_raw.trim();
        if old.is_empty() {
            continue;
        }
        let next = rewrite(old);
        if next == old {
            continue;
        }
        fixes.push((old.to_owned(), next.clone()));
        let f_range = f_node.range();
        let Some(frag_start) = f_range.start.checked_sub(prefix_len) else {
            continue;
        };
        let Some(frag_end) = f_range.end.checked_sub(prefix_len) else {
            continue;
        };
        let f_slice = &fragment[frag_start..frag_end];
        if let Some(gt) = f_slice.find('>')
            && let Some(lt_close) = f_slice.rfind("</")
            && gt + 1 <= lt_close
        {
            edits.push((
                (frag_start + gt + 1)..(frag_start + lt_close),
                crate::xml_text::text(&next),
            ));
        }
        if strip_cache_on_change {
            for cache_child in parent.children().filter(|n| {
                n.is_element()
                    && matches!(n.tag_name().name(), "numCache" | "strCache" | "dlblRangeCache")
            }) {
                let cr = cache_child.range();
                if let (Some(cs), Some(ce)) =
                    (cr.start.checked_sub(prefix_len), cr.end.checked_sub(prefix_len))
                {
                    edits.push((cs..ce, String::new()));
                }
            }
        }
    }
    if edits.is_empty() {
        return Vec::new();
    }
    edits.sort_unstable_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(fragment.len());
    let mut pos = 0usize;
    for (range, repl) in edits {
        if range.start < pos || range.end > fragment.len() {
            continue;
        }
        out.push_str(&fragment[pos..range.start]);
        out.push_str(&repl);
        pos = range.end;
    }
    out.push_str(&fragment[pos..]);
    *fragment = out;
    fixes
}

/// Extract all `<*:f>` formula texts whose parent has `parent_local_name` inside a preserved XML fragment.
pub(crate) fn extract_xml_fragment_formulas(
    fragment: &str,
    parent_local_name: &str,
) -> Vec<String> {
    if fragment.is_empty() {
        return Vec::new();
    }
    let (probe, _) = wrap_chart_fragment_probe(fragment);
    let Ok(doc) = roxmltree::Document::parse(&probe) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for parent in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == parent_local_name)
    {
        if let Some(f_node) = parent
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "f")
        {
            let txt: String = f_node
                .children()
                .filter(|c| c.is_text())
                .filter_map(|c| c.text())
                .collect();
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

/// Compare `<*:f>` formulas between two preserved XML fragments (`old_xml` -> `new_xml`)
/// and append changed `(old_f, new_f)` pairs to `out` (deduping against existing pairs).
pub(crate) fn push_xml_fragment_ref_fixes(
    out: &mut Vec<(String, String)>,
    old_xml: &str,
    new_xml: &str,
    parent_local_name: &str,
) {
    if old_xml == new_xml || old_xml.is_empty() || new_xml.is_empty() {
        return;
    }
    let old_refs = extract_xml_fragment_formulas(old_xml, parent_local_name);
    let new_refs = extract_xml_fragment_formulas(new_xml, parent_local_name);
    for (o, n) in old_refs.into_iter().zip(new_refs) {
        if !o.is_empty() && !n.is_empty() && o != n {
            let pair = (o, n);
            if !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
}

/// 捕获 `<c:dPt>` / `<c:dLbl>` / `<c:extLst>` / `<c:errBars>` / `<c:pivotFmts>` 原样片段，并确保在 `chart_write` 的
/// `<c:chartSpace xmlns:c="...">` 下保持合法 OOXML 命名空间（自动为无前缀默认命名空间片段补 `xmlns`，
/// 为非标准自定义前缀补局部声明，并通过 `roxmltree` 校验不产生未绑定前缀）。
pub(crate) fn capture_chart_fragment(node: roxmltree::Node<'_, '_>, xml: &str) -> Option<String> {
    if let Some(ns) = node.tag_name().namespace()
        && ns != CHART_NS_URI
    {
        return None;
    }
    let raw = xml.get(node.range())?;
    let open_end = raw.find('>')?;
    let open_tag = &raw[..=open_end];
    let tag_token = raw[1..open_end]
        .split(|c: char| c.is_ascii_whitespace() || c == '/')
        .next()
        .unwrap_or("");
    if tag_token.is_empty() {
        return None;
    }
    let mut extra_attrs = String::new();
    let root_unprefixed = !tag_token.contains(':');
    let has_local_default_xmlns = open_tag.contains("xmlns=\"") || open_tag.contains("xmlns='");
    if root_unprefixed && !has_local_default_xmlns {
        let default_uri = node.tag_name().namespace().unwrap_or(CHART_NS_URI);
        extra_attrs.push_str(&format!(" xmlns=\"{default_uri}\""));
    }
    for ns in node.namespaces() {
        let Some(prefix) = ns.name() else { continue };
        if prefix == "xml" {
            continue;
        }
        let uri = ns.uri();
        if KNOWN_CHART_HOST_NS
            .iter()
            .any(|&(kp, ku)| kp == prefix && ku == uri)
        {
            continue;
        }
        let needle = format!("{prefix}:");
        let decl_dq = format!("xmlns:{prefix}=\"");
        let decl_sq = format!("xmlns:{prefix}='");
        if raw.contains(&needle) && !open_tag.contains(&decl_dq) && !open_tag.contains(&decl_sq) {
            extra_attrs.push_str(&format!(" xmlns:{prefix}=\"{}\"", uri.replace('"', "&quot;")));
        }
    }
    let candidate = inject_opening_attrs(raw, &extra_attrs)?;
    let mut probe = String::from("<c:chartSpace");
    for &(kp, ku) in KNOWN_CHART_HOST_NS {
        probe.push_str(&format!(" xmlns:{kp}=\"{ku}\""));
    }
    probe.push('>');
    probe.push_str(&candidate);
    probe.push_str("</c:chartSpace>");
    let doc = roxmltree::Document::parse(&probe).ok()?;
    let captured = doc.root_element().first_element_child()?;
    if captured.tag_name().namespace() != Some(CHART_NS_URI) {
        return None;
    }
    Some(candidate)
}

fn resolve_sp_pr_color(
    sp_pr: roxmltree::Node<'_, '_>,
    xml: &str,
    palette: &[[u8; 3]],
) -> Option<[u8; 3]> {
    let mut has_no_fill = false;
    for child in sp_pr.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "solidFill" | "gradFill" => {
                if let Some(rgb) =
                    crate::textbox::resolve_drawing_color(&xml[child.range()], palette)
                {
                    return Some(rgb);
                }
            }
            "noFill" => has_no_fill = true,
            _ => {}
        }
    }
    if let Some(ln) = sp_pr
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "ln")
    {
        let ln_no_fill = ln
            .children()
            .any(|n| n.is_element() && n.tag_name().name() == "noFill");
        if !ln_no_fill {
            for child in ln.children().filter(|n| n.is_element()) {
                if matches!(child.tag_name().name(), "solidFill" | "gradFill")
                    && let Some(rgb) =
                        crate::textbox::resolve_drawing_color(&xml[child.range()], palette)
                {
                    return Some(rgb);
                }
            }
            if let Some(rgb) = crate::textbox::resolve_drawing_color(&xml[ln.range()], palette) {
                return Some(rgb);
            }
        }
    }
    if !has_no_fill {
        crate::textbox::resolve_drawing_color(&xml[sp_pr.range()], palette)
    } else {
        None
    }
}

/// 补读系列颜色/平滑/标记/线型/趋势线/误差线、`<c:dPt>`/`<c:dLbl>`/`<c:extLst>`、
/// 双轴完整属性（含 `<c:dateAx>`），以及 CELLAN `<c:extLst>` 扩展配置
fn post_fill(
    ch: &mut Chart,
    xml: &str,
    theme: Option<&crate::style_theme::ThemeBook>,
    linked_y2: Option<usize>,
) {
    let theme_palette: &[[u8; 3]] = theme.map(|t| t.palette.as_slice()).unwrap_or(&[]);
    let parsed_doc = roxmltree::Document::parse(xml).ok();

    // 1. 逐个 <c:ser> 块补读样式、趋势线、误差线
    let mut rest = xml;
    let mut idx = 0usize;
    while let Some(pos) = rest.find("<c:ser>").or_else(|| rest.find("<ser>")) {
        let chunk_rest = &rest[pos..];
        let end = chunk_rest
            .find("</c:ser>")
            .or_else(|| chunk_rest.find("</ser>"))
            .unwrap_or(chunk_rest.len());
        let chunk = &chunk_rest[..end];
        if let Some(s) = ch.series.get_mut(idx) {
            if parsed_doc.is_none() {
                let color_seg = chunk
                    .find("<c:spPr>")
                    .or_else(|| chunk.find("<spPr>"))
                    .map(|p| {
                        let seg = &chunk[p..];
                        let e = seg
                            .find("</c:spPr>")
                            .or_else(|| seg.find("</spPr>"))
                            .unwrap_or(seg.len());
                        &seg[..e]
                    })
                    .unwrap_or(chunk);
                if let Some(rgb) = crate::textbox::resolve_drawing_color(color_seg, theme_palette) {
                    s.color = Some(rgb);
                }
            }
            if chunk.contains("smooth val=\"1\"") || chunk.contains("smooth val=\"true\"") {
                s.smooth = true;
            }
            if let Some(mp) = chunk.find("<c:marker>") {
                let mseg = &chunk[mp..chunk[mp..].find("</c:marker>").map(|e| mp + e).unwrap_or(chunk.len())];
                if let Some(sym) = extract_attr(mseg, "symbol val").or_else(|| {
                    mseg.find("symbol val=\"").and_then(|p| {
                        let v = &mseg[p + 12..];
                        v.find('"').map(|q| v[..q].to_string())
                    })
                }) {
                    s.marker = MarkerStyle::from_ooxml(&sym);
                }
            }
            if let Some(lp) = chunk.find("<a:ln") {
                let lseg = &chunk[lp..chunk[lp..].find("</a:ln>").map(|e| lp + e).unwrap_or(chunk.len())];
                if let Some(w_str) = extract_attr(lseg, "w") {
                    if let Ok(emu) = w_str.parse::<f64>() {
                        if emu > 0.0 {
                            s.line_width = (emu / 12700.0) as f32;
                        }
                    }
                }
                if let Some(dp) = lseg.find("prstDash val=\"") {
                    let v = &lseg[dp + 14..];
                    if let Some(q) = v.find('"') {
                        s.dash = LineDash::from_code(&v[..q]);
                    }
                }
            }
            // The DOM path below owns real trendline children in the native namespace.
            // Keep the existing tolerant fallback for legacy fragments without declarations.
            if parsed_doc.is_none() {
                // 趋势线 <c:trendline>...</c:trendline>
                let mut tr_rest = chunk;
                while let Some(tp) = tr_rest.find("<c:trendline>") {
                    let tslice = &tr_rest[tp..];
                    let tend = tslice.find("</c:trendline>").unwrap_or(tslice.len());
                    let tbody = &tslice[..tend];
                    let mut tl = Trendline::default();
                    if let Some(ty) = tbody.find("trendlineType val=\"").and_then(|p| {
                        let v = &tbody[p + 19..];
                        v.find('"').map(|q| &v[..q])
                    }) {
                        let order = tbody
                            .find("order val=\"")
                            .and_then(|p| {
                                let v = &tbody[p + 11..];
                                v.find('"').and_then(|q| v[..q].parse::<u8>().ok())
                            })
                            .unwrap_or(2);
                        let period = tbody
                            .find("period val=\"")
                            .and_then(|p| {
                                let v = &tbody[p + 12..];
                                v.find('"').and_then(|q| v[..q].parse::<u8>().ok())
                            })
                            .unwrap_or(3);
                        tl.kind = match ty {
                            "poly" => TrendlineKind::Polynomial(order.clamp(2, 4)),
                            "exp" => TrendlineKind::Exponential,
                            "log" => TrendlineKind::Logarithmic,
                            "power" => TrendlineKind::Power,
                            "movingAvg" => TrendlineKind::MovingAverage(period.clamp(2, 30)),
                            _ => TrendlineKind::Linear,
                        };
                    }
                    if let Some(f) = tbody.find("forward val=\"").and_then(|p| {
                        let v = &tbody[p + 13..];
                        v.find('"').and_then(|q| v[..q].parse::<f64>().ok())
                    }) {
                        tl.forward = f;
                    }
                    if let Some(b) = tbody.find("backward val=\"").and_then(|p| {
                        let v = &tbody[p + 14..];
                        v.find('"').and_then(|q| v[..q].parse::<f64>().ok())
                    }) {
                        tl.backward = b;
                    }
                    tl.show_equation = tbody.contains("dispEq val=\"1\"")
                        || tbody.contains("dispEq val=\"true\"")
                        || tbody.contains("dispEq/>")
                        || tbody.contains("dispEq />");
                    tl.show_r2 = tbody.contains("dispRSqr val=\"1\"")
                        || tbody.contains("dispRSqr val=\"true\"")
                        || tbody.contains("dispRSqr/>")
                        || tbody.contains("dispRSqr />");
                    tl.color = crate::textbox::resolve_drawing_color(tbody, theme_palette);
                    if let Some(dp) = tbody.find("prstDash val=\"") {
                        let v = &tbody[dp + 14..];
                        if let Some(q) = v.find('"') {
                            tl.dash = LineDash::from_code(&v[..q]);
                        }
                    }
                    s.trendlines.push(tl);
                    tr_rest = &tslice[tend.max(1)..];
                }
            }
            // 误差线 <c:errBars>...</c:errBars>（DOM 可用时由下方 1b 精确解析，此处仅作回退）
            if parsed_doc.is_none()
                && let Some(ep) = chunk.find("<c:errBars>")
            {
                let eslice = &chunk[ep..];
                let eend = eslice.find("</c:errBars>").unwrap_or(eslice.len());
                let ebody = &eslice[..eend];
                if !ebody.contains("errValType val=\"cust\"") {
                    let dir = if ebody.contains("errBarType val=\"plus\"") {
                        ErrorBarDir::Plus
                    } else if ebody.contains("errBarType val=\"minus\"") {
                        ErrorBarDir::Minus
                    } else {
                        ErrorBarDir::Both
                    };
                    let ev = ebody
                        .find("val val=\"")
                        .and_then(|p| {
                            let v = &ebody[p + 9..];
                            v.find('"').and_then(|q| v[..q].parse::<f64>().ok())
                        })
                        .unwrap_or(1.0);
                    let kind = if ebody.contains("errValType val=\"fixedVal\"") {
                        ErrorBarKind::Fixed(ev)
                    } else if ebody.contains("errValType val=\"percentage\"") {
                        ErrorBarKind::Percent(ev)
                    } else if ebody.contains("errValType val=\"stdDev\"") {
                        ErrorBarKind::StdDev(ev)
                    } else {
                        ErrorBarKind::StdErr
                    };
                    s.error_bars = Some(ErrorBar {
                        kind,
                        dir,
                        color: None,
                    });
                }
            }
        }
        idx += 1;
        rest = &chunk_rest[end.max(1).min(chunk_rest.len())..];
    }

    // 1b. 用精确 XML DOM 提取直接子级 <c:spPr>（避免被 <c:dPt>/<c:trendline> 的颜色误覆盖）、
    //     <c:errBars>（区分标准误差线与 cust 自定义公式误差线）、
    //     <c:dPt>（含逐点 RGB）、<c:dLbl>、<c:dLbls><c:extLst> 与 <c:ser><c:extLst>（如 c15:datalabelsRange）
    if let Some(doc) = parsed_doc.as_ref() {
        let ser_nodes: Vec<_> = doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "ser")
            .collect();
        for (si, ser_node) in ser_nodes.into_iter().enumerate() {
            let Some(s) = ch.series.get_mut(si) else {
                break;
            };
            // The extension series keeps its logical index. H4 reference adjustment
            // intentionally includes the hidden slot between visible series.
            const C15: &str = "http://schemas.microsoft.com/office/drawing/2012/chart";
            if ser_node.has_tag_name((C15, "ser"))
                && ser_node.parent_element().is_some_and(|p| {
                    let local = p.tag_name().name();
                    p.tag_name().namespace() == Some(C15)
                        && local.starts_with("filtered")
                        && local.ends_with("Series")
                })
            {
                s.hidden = true;
            }
            if let Some(sp_pr) = ser_node
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "spPr")
                && let Some(rgb) = resolve_sp_pr_color(sp_pr, xml, theme_palette)
            {
                s.color = Some(rgb);
            }
            if let Some(sm) = ser_node
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "smooth")
            {
                s.smooth = match sm.attribute("val").map(str::trim) {
                    None => true,
                    Some(v) => v == "1" || v.eq_ignore_ascii_case("true"),
                };
            }
            for child in ser_node.children().filter(|n| n.is_element()) {
                match child.tag_name().name() {
                    "trendline"
                        if child.tag_name().namespace()
                            == doc.root_element().tag_name().namespace() =>
                    {
                        use crate::xml_scope::UnqualifiedAttrs;
                        let field = |name: &str| {
                            child.children().find(|n| {
                                n.is_element()
                                    && n.tag_name().namespace() == child.tag_name().namespace()
                                    && n.tag_name().name() == name
                            })
                        };
                        let val = |key: &str| field(key).and_then(|n| n.unqualified_attr("val"));
                        let flag = |key: &str| {
                            field(key).is_some_and(|n| {
                                n.unqualified_attr("val").is_none_or(|v| {
                                    v.trim() == "1" || v.trim().eq_ignore_ascii_case("true")
                                })
                            })
                        };
                        let mut tl = Trendline {
                            kind: match val("trendlineType") {
                                Some("poly") => TrendlineKind::Polynomial(
                                    val("order")
                                        .and_then(|v| v.parse::<u8>().ok())
                                        .unwrap_or(2)
                                        .clamp(2, 4),
                                ),
                                Some("exp") => TrendlineKind::Exponential,
                                Some("log") => TrendlineKind::Logarithmic,
                                Some("power") => TrendlineKind::Power,
                                Some("movingAvg") => TrendlineKind::MovingAverage(
                                    val("period")
                                        .and_then(|v| v.parse::<u8>().ok())
                                        .unwrap_or(3)
                                        .clamp(2, 30),
                                ),
                                _ => TrendlineKind::Linear,
                            },
                            name: field("name")
                                .map(|n| {
                                    n.children()
                                        .filter(|e| e.is_text())
                                        .filter_map(|e| e.text())
                                        .collect()
                                })
                                .unwrap_or_default(),
                            show_equation: flag("dispEq"),
                            show_r2: flag("dispRSqr"),
                            forward: val("forward").and_then(|v| v.parse().ok()).unwrap_or(0.),
                            backward: val("backward").and_then(|v| v.parse().ok()).unwrap_or(0.),
                            ..Default::default()
                        };
                        if let Some(sp) = field("spPr") {
                            tl.color = resolve_sp_pr_color(sp, xml, theme_palette);
                            if let Some(dash) = sp
                                .descendants()
                                .find(|n| n.is_element() && n.tag_name().name() == "prstDash")
                                .and_then(|n| n.unqualified_attr("val"))
                            {
                                tl.dash = LineDash::from_code(dash);
                            }
                        }
                        s.trendlines.push(tl);
                    }
                    "errBars" => {
                        let val_type = child
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "errValType")
                            .and_then(|n| n.attribute("val"))
                            .unwrap_or("");
                        if val_type == "cust" {
                            if let Some(raw) = capture_chart_fragment(child, xml) {
                                s.raw_custom_err_bars.push(raw);
                            }
                        } else if s.error_bars.is_none() {
                            let bar_type = child
                                .children()
                                .find(|n| n.is_element() && n.tag_name().name() == "errBarType")
                                .and_then(|n| n.attribute("val"))
                                .unwrap_or("both");
                            let dir = match bar_type {
                                "plus" => ErrorBarDir::Plus,
                                "minus" => ErrorBarDir::Minus,
                                _ => ErrorBarDir::Both,
                            };
                            let ev = child
                                .children()
                                .find(|n| n.is_element() && n.tag_name().name() == "val")
                                .and_then(|n| n.attribute("val"))
                                .and_then(|v| v.parse::<f64>().ok())
                                .unwrap_or(1.0);
                            let kind = match val_type {
                                "fixedVal" => ErrorBarKind::Fixed(ev),
                                "percentage" => ErrorBarKind::Percent(ev),
                                "stdDev" => ErrorBarKind::StdDev(ev),
                                _ => ErrorBarKind::StdErr,
                            };
                            let color = child
                                .children()
                                .find(|n| n.is_element() && n.tag_name().name() == "spPr")
                                .and_then(|sp| resolve_sp_pr_color(sp, xml, theme_palette));
                            s.error_bars = Some(ErrorBar { kind, dir, color });
                        }
                    }
                    "dPt" => {
                        if let Some(raw) = capture_chart_fragment(child, xml) {
                            s.raw_dpts.push(raw);
                        }
                        let pt_idx = child
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "idx")
                            .and_then(|n| n.attribute("val"))
                            .and_then(|v| v.parse::<usize>().ok());
                        let pt_rgb = child
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "spPr")
                            .and_then(|sp| resolve_sp_pr_color(sp, xml, theme_palette));
                        if let (Some(k), Some(rgb)) = (pt_idx, pt_rgb) {
                            s.point_colors.push((k, rgb));
                        }
                    }
                    "dLbls" => {
                        for dl_child in child.children().filter(|n| n.is_element()) {
                            match dl_child.tag_name().name() {
                                "dLbl" => {
                                    if let Some(raw) = capture_chart_fragment(dl_child, xml) {
                                        s.raw_dlbls.push(raw);
                                    }
                                }
                                "extLst" => {
                                    if let Some(raw) = capture_chart_fragment(dl_child, xml) {
                                        s.raw_dlbls_ext = raw;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "extLst" => {
                        if let Some(raw) = capture_chart_fragment(child, xml) {
                            s.raw_ser_ext = raw;
                        }
                    }
                    _ => {}
                }
            }
        }
        // 图区级 <c:dLbls>（直接挂在 *Chart 下，如 <c:barChart><c:dLbls>）
        if let Some(plot_area) = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "plotArea")
        {
            for chart_node in plot_area.children().filter(|n| n.is_element()) {
                for dlbls in chart_node
                    .children()
                    .filter(|n| n.is_element() && n.tag_name().name() == "dLbls")
                {
                    for dl_child in dlbls.children().filter(|n| n.is_element()) {
                        match dl_child.tag_name().name() {
                            "dLbl" => {
                                if let Some(raw) = capture_chart_fragment(dl_child, xml) {
                                    ch.label_opts.raw_dlbls.push(raw);
                                }
                            }
                            "extLst" if ch.label_opts.raw_dlbls_ext.is_empty() => {
                                if let Some(raw) = capture_chart_fragment(dl_child, xml) {
                                    ch.label_opts.raw_dlbls_ext = raw;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // 2. 解析所有坐标轴（catAx / dateAx / valAx），区分 X、主 Y、次 Y
    let parse_axis_block = |seg: &str, is_date_axis: bool| -> (String, AxisConfig) {
        let pos = seg
            .find("axPos val=\"")
            .and_then(|p| {
                let v = &seg[p + 11..];
                v.find('"').map(|q| v[..q].to_string())
            })
            .unwrap_or_default();
        let mut ax = AxisConfig::default();
        ax.is_date_axis = is_date_axis;
        ax.show_major_grid = seg.contains("majorGridlines");
        ax.show_minor_grid = seg.contains("minorGridlines");
        ax.hidden = seg.contains("delete val=\"1\"")
            || seg.contains("delete val=\"true\"")
            || seg.contains("<c:delete/>")
            || seg.contains("<delete/>")
            || seg.contains("<c:delete></c:delete>")
            || seg.contains("<delete></delete>");
        ax.reverse = seg.contains("orientation val=\"maxMin\"");
        if let Some(t_start) = seg.find("<c:title").or_else(|| seg.find("<title")) {
            let t_seg = &seg[t_start..];
            let t_end = t_seg
                .find("</c:title>")
                .or_else(|| t_seg.find("</title>"))
                .unwrap_or(t_seg.len());
            let title_block = &t_seg[..t_end];
            if let Some(t) = title_block.find("<a:t>") {
                let v = &title_block[t + 5..];
                if let Some(q) = v.find("</a:t>") {
                    ax.title = crate::model::xml_unescape(&v[..q]);
                }
            }
            if let Some((open_len, f_start)) = title_block
                .find("<c:f>")
                .map(|p| (5, p))
                .or_else(|| title_block.find("<f>").map(|p| (3, p)))
            {
                let v = &title_block[f_start + open_len..];
                if let Some(q) = v.find("</c:f>").or_else(|| v.find("</f>")) {
                    ax.title_ref = crate::model::xml_unescape(v[..q].trim());
                }
            }
            if ax.title.is_empty()
                && let Some((open_len, v_start)) = title_block
                    .find("<c:v>")
                    .map(|p| (5, p))
                    .or_else(|| title_block.find("<v>").map(|p| (3, p)))
            {
                let v = &title_block[v_start + open_len..];
                if let Some(q) = v.find("</c:v>").or_else(|| v.find("</v>")) {
                    ax.title = crate::model::xml_unescape(v[..q].trim());
                }
            }
        } else if let Some(t) = seg.find("<a:t>") {
            let v = &seg[t + 5..];
            if let Some(q) = v.find("</a:t>") {
                ax.title = crate::model::xml_unescape(&v[..q]);
            }
        }
        if let Some(np) = seg.find("formatCode=\"") {
            let v = &seg[np + 12..];
            if let Some(q) = v.find('"') {
                ax.num_fmt = crate::model::xml_unescape(&v[..q]);
            }
        }
        let str_tag = |tag: &str| -> Option<String> {
            let p1 = format!("<c:{tag} val=\"");
            let p2 = format!("<{tag} val=\"");
            let i = seg
                .find(&p1)
                .map(|p| p + p1.len())
                .or_else(|| seg.find(&p2).map(|p| p + p2.len()))?;
            let v = &seg[i..];
            let q = v.find('"')?;
            Some(crate::model::xml_unescape(&v[..q]))
        };
        let num_tag = |tag: &str| -> Option<f64> {
            str_tag(tag)?.parse().ok()
        };
        ax.max = num_tag("max");
        ax.min = num_tag("min").or_else(|| {
            // 兼容老版本误写进 <c:max val="..." min="..."/> 的属性
            let pat = " min=\"";
            let i = seg.find(pat)? + pat.len();
            let v = &seg[i..];
            let q = v.find('"')?;
            v[..q].parse().ok()
        });
        ax.major_unit = num_tag("majorUnit");
        ax.log_base = num_tag("logBase").filter(|b| *b > 1.0);
        if is_date_axis {
            if let Some(u) = str_tag("baseTimeUnit") {
                ax.base_time_unit = u;
            }
            if let Some(u) = str_tag("majorTimeUnit") {
                ax.major_time_unit = u;
            }
            if let Some(u) = str_tag("minorTimeUnit") {
                ax.minor_time_unit = u;
            }
        }
        (pos, ax)
    };

    let scan_axes = |tag: &str, is_date_axis: bool| -> Vec<(String, AxisConfig)> {
        let mut out = Vec::new();
        let open_c = format!("<c:{tag}");
        let open_plain = format!("<{tag}");
        let close_c = format!("</c:{tag}>");
        let close_plain = format!("</{tag}>");
        let mut scan = xml;
        loop {
            let p = match (scan.find(&open_c), scan.find(&open_plain)) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => break,
            };
            let s = &scan[p..];
            let e = s
                .find(&close_c)
                .or_else(|| s.find(&close_plain))
                .unwrap_or(s.len());
            out.push(parse_axis_block(&s[..e], is_date_axis));
            scan = &s[e.max(1).min(s.len())..];
        }
        out
    };

    let val_axes = scan_axes("valAx", false);
    let mut cat_axes = scan_axes("catAx", false);
    cat_axes.extend(scan_axes("dateAx", true));
    let ser_axes = scan_axes("serAx", false);

    let is_xy_only = cat_axes.is_empty() && matches!(ch.kind, ChartKind::Scatter | ChartKind::Bubble);
    let is_horiz = !is_xy_only
        && (ch.kind.is_horizontal()
            || (!cat_axes.is_empty()
                && cat_axes.iter().any(|(pos, ax)| !ax.hidden && pos == "l")
                && !cat_axes.iter().any(|(pos, ax)| !ax.hidden && pos == "b")));

    let mut used_cat_idx: Option<usize> = None;
    let mut used_val_x_idx: Option<usize> = None;
    if !cat_axes.is_empty() {
        let primary_cat_pos = if is_horiz { "l" } else { "b" };
        let ci = cat_axes
            .iter()
            .position(|(pos, ax)| !ax.hidden && pos == primary_cat_pos)
            .or_else(|| cat_axes.iter().position(|(pos, ax)| !ax.hidden && (pos == "b" || pos == "l")))
            .unwrap_or(0);
        used_cat_idx = Some(ci);
        let xax = &cat_axes[ci].1;
        ch.x_axis = xax.clone();
        ch.axis_x = xax.title.clone();
    } else if is_xy_only {
        let xi = val_axes
            .iter()
            .position(|(pos, ax)| !ax.hidden && pos == "b")
            .or_else(|| val_axes.iter().position(|(pos, _)| pos == "b"))
            .or_else(|| {
                val_axes
                    .first()
                    .is_some_and(|(pos, _)| pos != "l" && pos != "r")
                    .then_some(0)
            });
        if let Some(xi) = xi {
            used_val_x_idx = Some(xi);
            let xax = &val_axes[xi].1;
            ch.x_axis = xax.clone();
            ch.axis_x = xax.title.clone();
        }
    }

    let primary_y_pos = if is_horiz { "b" } else { "l" };
    let secondary_y_pos = if is_horiz { "t" } else { "r" };
    let used_val_y_idx = val_axes
        .iter()
        .enumerate()
        .find(|&(i, (pos, ax))| Some(i) != used_val_x_idx && !ax.hidden && pos == primary_y_pos)
        .or_else(|| {
            val_axes
                .iter()
                .enumerate()
                .find(|&(i, (pos, _))| Some(i) != used_val_x_idx && pos != secondary_y_pos)
        })
        .map(|(i, _)| i);
    if let Some(yi) = used_val_y_idx {
        let yax = &val_axes[yi].1;
        ch.y_axis = yax.clone();
        ch.axis_y = yax.title.clone();
        if !yax.num_fmt.is_empty() {
            ch.y_fmt = yax.num_fmt.clone();
        }
        ch.y_min = yax.min;
        ch.y_max = yax.max;
    }
    // A deleted axis is merely hidden. Prefer the actual series-to-axis binding.
    let used_val_y2_idx = linked_y2.filter(|&i| {
        Some(i) != used_val_x_idx && Some(i) != used_val_y_idx && i < val_axes.len()
    }).or_else(|| val_axes
        .iter()
        .enumerate()
        .find(|&(i, (pos, ax))| {
            Some(i) != used_val_x_idx && Some(i) != used_val_y_idx && !ax.hidden && pos == secondary_y_pos
        })
        .map(|(i, _)| i));
    if let Some(y2i) = used_val_y2_idx {
        ch.y2_axis = val_axes[y2i].1.clone();
    }
    // Keep unmodeled axis title formulas (3D serAx, secondary catAx/dateAx, extra hidden valAx)
    // in `extra_refs` so structural edits / sheet renames rewrite them and record `ref_fixes`.
    for (ci, (_, ax)) in cat_axes.iter().enumerate() {
        if Some(ci) != used_cat_idx && !ax.title_ref.is_empty() && !ch.extra_refs.contains(&ax.title_ref) {
            ch.extra_refs.push(ax.title_ref.clone());
        }
    }
    for (vi, (_, ax)) in val_axes.iter().enumerate() {
        if Some(vi) != used_val_x_idx
            && Some(vi) != used_val_y_idx
            && Some(vi) != used_val_y2_idx
            && !ax.title_ref.is_empty()
            && !ch.extra_refs.contains(&ax.title_ref)
        {
            ch.extra_refs.push(ax.title_ref.clone());
        }
    }
    for (_, ax) in &ser_axes {
        if !ax.title_ref.is_empty() && !ch.extra_refs.contains(&ax.title_ref) {
            ch.extra_refs.push(ax.title_ref.clone());
        }
    }
    // Also register custom error-bar `<c:numRef><c:f>` and `<c15:datalabelsRange><c15:f>`
    // formulas in `extra_refs` so sheet rename/delete (`sheet_ops`) and collab shift patches
    // rewrite them and record `ref_fixes` alongside structural edits.
    for s in &ch.series {
        for raw in &s.raw_custom_err_bars {
            for f in extract_xml_fragment_formulas(raw, "numRef") {
                if !ch.extra_refs.contains(&f) {
                    ch.extra_refs.push(f);
                }
            }
        }
        if !s.raw_ser_ext.is_empty() && s.raw_ser_ext.contains("datalabelsRange") {
            for f in extract_xml_fragment_formulas(&s.raw_ser_ext, "datalabelsRange") {
                if !ch.extra_refs.contains(&f) {
                    ch.extra_refs.push(f);
                }
            }
        }
    }

    // 3. 解析图表整体卡片 <c:chartSpace>/<c:spPr>（填充与外框轮廓，兼容 Excel/WPS 标准 OOXML）
    if let Some(doc) = &parsed_doc {
        let root = doc.root_element();
        if root.tag_name().name() == "chartSpace"
            && let Some(sp_pr) = root.children().find(|n| n.is_element() && n.tag_name().name() == "spPr")
        {
            for child in sp_pr.children().filter(|n| n.is_element()) {
                match child.tag_name().name() {
                    "noFill" => {
                        ch.style.transparent_bg = true;
                        ch.style.bg_color = None;
                    }
                    "solidFill" => {
                        if let Some(rgb) = child
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "srgbClr")
                            .and_then(|n| n.attribute("val"))
                            .and_then(parse_rgb_hex)
                        {
                            ch.style.bg_color = Some(rgb);
                            ch.style.transparent_bg = false;
                        }
                    }
                    "ln" => {
                        if child.children().any(|n| n.is_element() && n.tag_name().name() == "noFill") {
                            ch.style.no_border = true;
                            ch.style.border_color = None;
                            ch.style.border_width_pt = 0.0;
                        } else {
                            if let Some(w_pt) = child
                                .attribute("w")
                                .and_then(|s| s.parse::<f64>().ok())
                                .filter(|&emu| emu > 0.0)
                                .map(|emu| (emu / 12700.0) as f32)
                            {
                                ch.style.border_width_pt =
                                    (w_pt.clamp(0.5, 6.0) * 100.0).round() / 100.0;
                                ch.style.no_border = false;
                            }
                            if let Some(rgb) = child
                                .children()
                                .find(|n| n.is_element() && n.tag_name().name() == "solidFill")
                                .and_then(|sf| {
                                    sf.children()
                                        .find(|n| n.is_element() && n.tag_name().name() == "srgbClr")
                                })
                                .and_then(|n| n.attribute("val"))
                                .and_then(parse_rgb_hex)
                            {
                                ch.style.border_color = Some(rgb);
                                ch.style.no_border = false;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn parse_cellan_ext(ch: &mut Chart, xml: &str) {
    let Some(pos) = xml.find("<cellan:meta") else {
        return;
    };
    let rest = &xml[pos..];
    let end = rest.find("</cellan:meta>").unwrap_or(rest.len());
    let body = &rest[..end];
    if let Some(k) = extract_attr(body, "kind").and_then(|s| ChartKind::from_ext_code(&s)) {
        ch.kind = k;
    }
    if let Some(t) = extract_attr(body, "theme") {
        ch.style.theme = ChartThemeId::from_code(&t);
    }
    if let Some(sub) = extract_attr(body, "subtitle") {
        ch.subtitle = crate::model::xml_unescape(&sub);
    }
    if let Some(sr) = extract_attr(body, "sourceRange") {
        ch.source_range = crate::model::xml_unescape(&sr);
    }
    if let Some(v) = extract_attr(body, "roundedBars") {
        ch.style.rounded_bars = v == "1";
    }
    if let Some(v) = extract_attr(body, "shadow") {
        ch.style.show_card_shadow = v == "1";
    }
    if let Some(v) = extract_attr(body, "transparentBg") {
        ch.style.transparent_bg = v == "1";
        if ch.style.transparent_bg {
            ch.style.bg_color = None;
        }
    }
    if let Some(v) = extract_attr(body, "bgColor").and_then(|s| parse_rgb_hex(&s)) {
        ch.style.bg_color = Some(v);
        ch.style.transparent_bg = false;
    }
    if let Some(v) = extract_attr(body, "noBorder") {
        ch.style.no_border = v == "1";
        if ch.style.no_border {
            ch.style.border_color = None;
            ch.style.border_width_pt = 0.0;
        }
    }
    if let Some(v) = extract_attr(body, "borderColor").and_then(|s| parse_rgb_hex(&s)) {
        ch.style.border_color = Some(v);
        ch.style.no_border = false;
    }
    if let Some(v) = extract_attr(body, "borderW")
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        ch.style.border_width_pt = (v.clamp(0.5, 6.0) * 100.0).round() / 100.0;
        ch.style.no_border = false;
    }
    if let Some(v) = extract_attr(body, "fontScale")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&v| v > 0)
    {
        ch.style.font_scale_pct = if v == 100 { 0 } else { v.clamp(75, 150) };
    }
    if let Some(v) = extract_attr(body, "switchRowCol") {
        ch.style.switch_row_col = v == "1";
    }
    if let Some(v) = extract_attr(body, "extrema") {
        ch.analytics.highlight_extrema = v == "1";
    }
    if let Some(v) = extract_attr(body, "growthBadge") {
        ch.analytics.show_growth_badge = v == "1";
    }
    if let Some(v) = extract_attr(body, "summaryBar") {
        ch.analytics.show_summary_bar = v == "1";
    }
    if let Some(v) = extract_attr(body, "pareto") {
        ch.analytics.show_pareto_line = v == "1";
    }
    if let Some(v) = extract_attr(body, "histBins").and_then(|s| s.parse::<u32>().ok()) {
        ch.analytics.hist_bins = Some(v);
    }
    if let Some(v) = extract_attr(body, "centerKpi") {
        ch.analytics.show_center_kpi = v == "1";
    }
    if let Some(v) = extract_attr(body, "centerKpiTitle") {
        ch.analytics.center_kpi_title = crate::model::xml_unescape(&v);
    }
    if let Some(v) = extract_attr(body, "wfDeltas") {
        ch.analytics.waterfall_deltas = decode_hidden_categories_attr(&v);
    }
    if let Some(v) = extract_attr(body, "wfTotals") {
        ch.analytics.waterfall_totals = v
            .split(',')
            .filter_map(|p| p.trim().parse::<usize>().ok())
            .collect();
    }
    if let Some(v) = extract_attr(body, "steppedMask") {
        for (i, bit) in v.split(',').enumerate() {
            if let Some(s) = ch.series.get_mut(i) {
                s.stepped = bit.trim() == "1";
            }
        }
    }
    if let Some(v) = extract_attr(body, "hiddenMask") {
        for (i, bit) in v.split(',').enumerate() {
            if let Some(s) = ch.series.get_mut(i) {
                s.hidden |= bit.trim() == "1";
            }
        }
    }
    if let Some(v) = extract_attr(body, "hiddenCats") {
        ch.hidden_categories = decode_hidden_categories_attr(&v);
    }
    if let Some(v) = extract_attr(body, "serNameMode") {
        ch.series_name_mode = ChartNameSource::from_code(&v);
    }
    if let Some(v) = extract_attr(body, "catNameMode") {
        ch.cat_name_mode = ChartNameSource::from_code(&v);
    }
    // 参考线 <cellan:refLine .../>
    let mut rscan = body;
    while let Some(rp) = rscan.find("<cellan:refLine") {
        let seg = &rscan[rp..];
        let rend = seg.find("/>").map(|e| e + 2).unwrap_or(seg.len());
        let tag = &seg[..rend];
        let label = extract_attr(tag, "label")
            .map(|s| crate::model::xml_unescape(&s))
            .unwrap_or_default();
        let axis = match extract_attr(tag, "axis").as_deref() {
            Some("y2") => RefLineAxis::YSecondary,
            Some("x") => RefLineAxis::X,
            _ => RefLineAxis::YPrimary,
        };
        let color = extract_attr(tag, "color")
            .and_then(|c| parse_rgb_hex(&c))
            .unwrap_or([220, 76, 62]);
        let dash = extract_attr(tag, "dash")
            .map(|d| LineDash::from_code(&d))
            .unwrap_or(LineDash::Dash);
        let v1 = extract_attr(tag, "v1")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let v2 = extract_attr(tag, "v2")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let mode = match extract_attr(tag, "mode").as_deref() {
            Some("fixed") => RefLineMode::Fixed(v1),
            Some("median") => RefLineMode::Median,
            Some("min") => RefLineMode::Min,
            Some("max") => RefLineMode::Max,
            Some("pct") => RefLineMode::Percentile(v1),
            Some("band") => RefLineMode::Band { low: v1, high: v2 },
            Some("stdBand") => RefLineMode::StdDevBand,
            _ => RefLineMode::Mean,
        };
        ch.ref_lines.push(ReferenceLine {
            label,
            axis,
            mode,
            color,
            dash,
        });
        rscan = &seg[rend.max(1)..];
    }
}

pub fn parse_chart(xml: &str) -> Option<Chart> {
    parse_chart_with_theme(xml, None)
}

pub fn parse_chart_with_theme(
    xml: &str,
    theme: Option<&crate::style_theme::ThemeBook>,
) -> Option<Chart> {
    let mut kind: Option<ChartKind> = None;
    let mut pivot_source=String::new();
    let mut in_pivot_source=false;
    let mut grouping = String::new();
    let mut show_labels = false;
    let mut label_opts = LabelOpts::default();
    let mut radar_style = String::new();
    let mut bar_dir = String::new();
    let mut title = String::new();
    let mut title_ref = String::new();
    let mut series: Vec<Series> = Vec::new();
    let mut legend = false;
    let mut legend_pos = String::new();
    let mut hole_size: u8 = 55;
    let mut first_slice_ang: u16 = 0;
    let mut pie_explosion: u8 = 0;
    let mut gap_width: u16 = 120;
    let mut plot_vis_only = true;
    let mut blank_policy = BlankPolicy::Gap;

    let mut r = Reader::from_str(xml);
    let mut buf = String::new();
    let mut cur: Option<Series> = None;
    let mut in_tx = false;
    let mut in_cat = false;
    let mut in_val = false;
    let mut in_x = false;
    let mut in_bubble_size = false;
    let mut in_valax = false;
    let mut in_dlbls = false;
    let mut in_dlbl = false;
    let mut in_title = false;
    let mut in_axis = false;
    let mut in_multi_lvl = false;
    let mut multi_lvl_idx = 0usize;
    let mut plot_area_depth = 0usize;
    let mut saw_unknown_plot = false;
    let mut unknown_plot_tag: Option<String> = None;
    let mut val_axis_id = None;
    let mut saw_val_ax_pos = false;
    let mut right_axes = Vec::new();
    let mut val_axis_count = 0usize;
    let mut series_order = None;
    let mut orders = Vec::new();
    let mut plot: Option<(ChartKind, Vec<String>, usize)> = None;
    let mut plot_dir = String::new();
    let mut plot_grouping = String::new();
    let mut y_fmt = String::new();
    let mut pt_idx: Option<usize> = None;
    let mut containers: Vec<(usize, usize, Vec<String>, ChartKind)> = Vec::new();

    let ooxml_bool_true = |v: Option<String>| -> bool {
        match v.as_deref().map(str::trim) {
            None => true,
            Some(s) => s == "1" || s.eq_ignore_ascii_case("true"),
        }
    };

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref()).to_string();
                let val_attr = || -> Option<String> {
                    e.attributes().flatten().find_map(|a| {
                        a.key
                            .as_ref()
                            .ends_with("val")
                            .then(|| crate::model::xml_unescape(&a.value.to_string()))
                    })
                };
                if name == "plotArea" && plot_area_depth == 0 {
                    plot_area_depth = 1;
                } else if plot_area_depth > 0 {
                    plot_area_depth += 1;
                }
                match name.as_str() {
                    "pivotSource" => in_pivot_source = true,
                    "barChart" | "bar3DChart" => {
                        kind.get_or_insert(ChartKind::Column);
                        plot = Some((ChartKind::Column, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "lineChart" | "line3DChart" => {
                        kind.get_or_insert(ChartKind::Line);
                        plot = Some((ChartKind::Line, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "areaChart" | "area3DChart" => {
                        kind.get_or_insert(ChartKind::Area);
                        plot = Some((ChartKind::Area, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "pieChart" | "pie3DChart" => {
                        kind.get_or_insert(ChartKind::Pie);
                        plot = Some((ChartKind::Pie, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "doughnutChart" => {
                        kind.get_or_insert(ChartKind::Doughnut);
                        plot = Some((ChartKind::Doughnut, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "radarChart" => {
                        kind.get_or_insert(ChartKind::Radar);
                        plot = Some((ChartKind::Radar, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "scatterChart" => {
                        kind.get_or_insert(ChartKind::Scatter);
                        plot = Some((ChartKind::Scatter, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "bubbleChart" => {
                        kind.get_or_insert(ChartKind::Bubble);
                        plot = Some((ChartKind::Bubble, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    other if plot_area_depth == 2 && plot.is_none() && other.ends_with("Chart") => {
                        saw_unknown_plot = true;
                        unknown_plot_tag = Some(other.to_owned());
                        plot = Some((ChartKind::Unknown, Vec::new(), series.len()));
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "ser" => {
                        if cur.is_none() {
                            cur = Some(Series::default());
                        }
                    }
                    "pt" => {
                        pt_idx = None;
                        for a in e.attributes().flatten() {
                            if a.key.as_ref().ends_with("idx") {
                                pt_idx = crate::model::xml_unescape(&a.value.to_string())
                                    .parse::<usize>()
                                    .ok();
                            }
                        }
                    }
                    "multiLvlStrCache" => {
                        in_multi_lvl = true;
                        multi_lvl_idx = 0;
                    }
                    "tx" if !in_dlbl && !in_dlbls => in_tx = true,
                    "cat" => in_cat = true,
                    "val" | "yVal" => in_val = true,
                    "xVal" => in_x = true,
                    "bubbleSize" => in_bubble_size = true,
                    "valAx" => {
                        val_axis_id = None;
                        in_valax = true;
                        val_axis_count += 1;
                        in_axis = true;
                    }
                    "catAx" | "dateAx" | "serAx" => in_axis = true,
                    "dLbls" => in_dlbls = true,
                    "dLbl" => in_dlbl = true,
                    "showVal" if !in_dlbl && ooxml_bool_true(val_attr()) => show_labels = true,
                    "showCatName" if !in_dlbl && ooxml_bool_true(val_attr()) => {
                        label_opts.show_cat = true;
                    }
                    "showSerName" if !in_dlbl && ooxml_bool_true(val_attr()) => {
                        label_opts.show_ser = true;
                    }
                    "showPercent" if !in_dlbl && ooxml_bool_true(val_attr()) => {
                        label_opts.show_pct = true;
                    }
                    "showLegendKey" if !in_dlbl && ooxml_bool_true(val_attr()) => {
                        label_opts.show_legend_key = true;
                    }
                    "showLeaderLines" if !in_dlbl && ooxml_bool_true(val_attr()) => {
                        label_opts.leader_lines = true;
                    }
                    "title" if !in_axis => in_title = true,
                    "legend" => legend = true,
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref()).to_string();
                let val_attr = || -> Option<String> {
                    e.attributes().flatten().find_map(|a| {
                        a.key
                            .as_ref()
                            .ends_with("val")
                            .then(|| crate::model::xml_unescape(&a.value.to_string()))
                    })
                };
                match name.as_str() {
                    "showVal" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            show_labels = true;
                        }
                    }
                    "showCatName" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            label_opts.show_cat = true;
                        }
                    }
                    "showSerName" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            label_opts.show_ser = true;
                        }
                    }
                    "showPercent" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            label_opts.show_pct = true;
                        }
                    }
                    "showLegendKey" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            label_opts.show_legend_key = true;
                        }
                    }
                    "showLeaderLines" if !in_dlbl => {
                        if ooxml_bool_true(val_attr()) {
                            label_opts.leader_lines = true;
                        }
                    }
                    "dLblPos" if !in_dlbl => {
                        if let Some(v) = val_attr() {
                            label_opts.position = v;
                        }
                    }
                    "numFmt" => {
                        for a in e.attributes().flatten() {
                            if a.key.as_ref().ends_with("formatCode") {
                                let fc = crate::model::xml_unescape(&a.value.to_string());
                                if in_dlbls && !in_dlbl && label_opts.num_fmt.is_empty() {
                                    label_opts.num_fmt = fc;
                                } else if in_valax && y_fmt.is_empty() {
                                    y_fmt = fc;
                                }
                            }
                        }
                    }
                    "radarStyle" => {
                        if let Some(v) = val_attr() {
                            radar_style = v;
                        }
                    }
                    "grouping" => {
                        if let Some(v) = val_attr() {
                            if grouping.is_empty() {
                                grouping = v.clone();
                            }
                            plot_grouping = v;
                        }
                    }
                    "barDir" => {
                        if let Some(v) = val_attr() {
                            bar_dir = v.clone();
                            plot_dir = v;
                        }
                    }
                    "axId" => {
                        if let Some(v) = val_attr() {
                            if let Some(p) = plot.as_mut() {
                                p.1.push(v);
                            } else if in_valax {
                                val_axis_id = Some(v);
                            }
                        }
                    }
                    "axPos" if in_valax => {
                        saw_val_ax_pos = true;
                        let pos = val_attr();
                        if pos.as_deref() == Some("r")
                            || (bar_dir == "bar" && pos.as_deref() == Some("t"))
                        {
                            if let Some(id) = val_axis_id.take() {
                                right_axes.push((id, val_axis_count - 1));
                            }
                        }
                    }
                    "order" if cur.is_some() && series_order.is_none() => {
                        series_order = val_attr().and_then(|val| val.parse::<usize>().ok());
                    }
                    "legendPos" => {
                        if let Some(v) = val_attr() {
                            legend_pos = v;
                        }
                    }
                    "holeSize" => {
                        if let Some(v) = val_attr().and_then(|s| s.parse::<u8>().ok()) {
                            hole_size = v.clamp(10, 90);
                        }
                    }
                    "firstSliceAng" => {
                        if let Some(v) = val_attr().and_then(|s| s.parse::<u16>().ok()) {
                            first_slice_ang = v % 360;
                        }
                    }
                    "explosion" => {
                        if let Some(v) = val_attr().and_then(|s| s.parse::<u8>().ok()) {
                            pie_explosion = v.min(50);
                        }
                    }
                    "gapWidth" => {
                        if let Some(v) = val_attr().and_then(|s| s.parse::<u16>().ok()) {
                            gap_width = v.clamp(0, 500);
                        }
                    }
                    "plotVisOnly" => {
                        plot_vis_only = ooxml_bool_true(val_attr());
                    }
                    "dispBlanksAs" => {
                        if let Some(v) = val_attr() {
                            blank_policy = BlankPolicy::from_ooxml(&v);
                        }
                    }
                    _ => {}
                }
            }
            // quick_xml emits references and CDATA separately. Join their
            // logical text once, including in series formulas and titles.
            Ok(Event::Text(t)) => buf.push_str(&t),
            Ok(Event::CData(t)) => buf.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) => {
                buf.push_str(&crate::model::resolve_entity(r.as_ref().as_ref()));
            }
            Ok(Event::End(e)) => {
                let nm = e.name();
                let name = local(nm.as_ref());
                let text = buf.trim().to_string();
                if plot_area_depth > 0 {
                    plot_area_depth -= 1;
                }
                match name {
                    "ser" => {
                        if let Some(mut s) = cur.take() {
                            s.kind = plot.as_ref().map(|p| p.0);
                            orders.push(series_order.take().unwrap_or(series.len()));
                            series.push(s);
                        }
                    }
                    "name" if in_pivot_source => pivot_source = text.clone(),
                    "pivotSource" => in_pivot_source = false,
                    "tx" if !in_dlbl && !in_dlbls => in_tx = false,
                    "cat" => in_cat = false,
                    "multiLvlStrCache" => {
                        in_multi_lvl = false;
                        multi_lvl_idx = 0;
                    }
                    "lvl" if in_multi_lvl => {
                        multi_lvl_idx += 1;
                    }
                    "val" | "yVal" => in_val = false,
                    "xVal" => in_x = false,
                    "bubbleSize" => in_bubble_size = false,
                    "valAx" => {
                        in_valax = false;
                        in_axis = false;
                    }
                    "catAx" | "dateAx" | "serAx" => in_axis = false,
                    "dLbls" => in_dlbls = false,
                    "dLbl" => in_dlbl = false,
                    "title" if !in_axis => in_title = false,
                    "f" => {
                        if let Some(s) = cur.as_mut() {
                            if in_tx && s.name_ref.is_empty() {
                                s.name_ref = text.clone();
                            } else if (in_cat || in_x) && s.cat_ref.is_empty() {
                                s.cat_ref = text.clone();
                            } else if in_bubble_size && s.size_ref.is_empty() {
                                s.size_ref = text.clone();
                            } else if in_val && s.val_ref.is_empty() {
                                s.val_ref = text.clone();
                            }
                        } else if in_title && title_ref.is_empty() && !text.is_empty() {
                            title_ref = text.clone();
                        }
                    }
                    "barChart" | "bar3DChart" | "lineChart" | "line3DChart" | "areaChart"
                    | "area3DChart" | "pieChart" | "pie3DChart" | "doughnutChart"
                    | "scatterChart" | "bubbleChart" | "radarChart" => {
                        if let Some((mut k, ids, start)) = plot.take() {
                            k = resolve_plot_kind(k, &plot_dir, &plot_grouping);
                            for se in series.iter_mut().skip(start) {
                                se.kind = Some(k);
                            }
                            containers.push((start, series.len(), ids, k));
                        }
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    other if unknown_plot_tag.as_deref() == Some(other) => {
                        unknown_plot_tag = None;
                        if let Some((k, ids, start)) = plot.take() {
                            for se in series.iter_mut().skip(start) {
                                se.kind = Some(ChartKind::Unknown);
                            }
                            containers.push((start, series.len(), ids, k));
                        }
                        plot_dir.clear();
                        plot_grouping.clear();
                    }
                    "v" => {
                        if let Some(s) = cur.as_mut() {
                            if in_tx && s.name.is_empty() {
                                s.name = text.clone();
                            } else if in_cat {
                                match pt_idx {
                                    Some(i) => {
                                        if s.cats.len() <= i {
                                            s.cats.resize(i + 1, String::new());
                                        }
                                        if in_multi_lvl && multi_lvl_idx > 0 {
                                            if !text.is_empty() {
                                                if s.cats[i].is_empty() {
                                                    s.cats[i] = text.clone();
                                                } else {
                                                    s.cats[i] = format!("{text} {}", s.cats[i]);
                                                }
                                            }
                                        } else {
                                            s.cats[i] = text.clone();
                                        }
                                    }
                                    None => s.cats.push(text.clone()),
                                }
                            } else if in_x {
                                let v = text.parse::<f64>().unwrap_or(f64::NAN);
                                match pt_idx {
                                    Some(i) => {
                                        if s.xv.len() <= i {
                                            s.xv.resize(i + 1, f64::NAN);
                                        }
                                        s.xv[i] = v;
                                    }
                                    None => s.xv.push(v),
                                }
                            } else if in_bubble_size {
                                let v = text.parse::<f64>().unwrap_or(f64::NAN);
                                match pt_idx {
                                    Some(i) => {
                                        if s.sizes.len() <= i {
                                            s.sizes.resize(i + 1, f64::NAN);
                                        }
                                        s.sizes[i] = v;
                                    }
                                    None => s.sizes.push(v),
                                }
                            } else if in_val {
                                let v = text.parse::<f64>().unwrap_or(f64::NAN);
                                match pt_idx {
                                    Some(i) => {
                                        if s.vals.len() <= i {
                                            s.vals.resize(i + 1, f64::NAN);
                                        }
                                        s.vals[i] = v;
                                    }
                                    None => s.vals.push(v),
                                }
                            }
                        } else if in_title && title.is_empty() {
                            title = text.clone();
                        }
                    }
                    _ => {}
                }
                if name == "t" && in_title && title.is_empty() {
                    title = text.clone();
                }
                buf.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    if kind.is_none() && !saw_unknown_plot {
        return None;
    }
    let mut linked_y2 = None;
    if let Some((_, _, primary, _)) = containers.first() {
        for (start, end, ids, _) in &containers {
            let secondary = if right_axes.is_empty() {
                !saw_val_ax_pos && !primary.is_empty() && ids.last() != primary.last()
            } else {
                if let Some((_, ordinal)) = right_axes.iter().find(|(id, _)| ids.contains(id)) {
                    linked_y2.get_or_insert(*ordinal);
                    true
                } else {
                    false
                }
            };
            if secondary {
                for se in series.iter_mut().take(*end).skip(*start) {
                    se.secondary = true;
                }
            }
        }
    }
    let final_k = if saw_unknown_plot {
        ChartKind::Unknown
    } else {
        let base_k = kind?;
        let resolved_k = if let Some((_, _, _, ck)) = containers.first() {
            *ck
        } else {
            resolve_plot_kind(base_k, &bar_dir, &grouping)
        };
        let multi_kind = containers.iter().any(|(_, _, _, kind)| *kind != resolved_k);
        if multi_kind {
            ChartKind::Combo
        } else {
            resolved_k
        }
    };

    let mut chart = Chart {
        kind: final_k,
        pivot_source,
        title,
        title_ref,
        series,
        legend,
        anchor: (0, 0, 14, 8),
        legend_pos,
        show_labels,
        label_opts,
        radar_style,
        y_fmt,
        style: ChartStyleOpts {
            hole_size,
            first_slice_ang,
            pie_explosion,
            gap_width,
            plot_vis_only,
            blank_policy,
            ..ChartStyleOpts::default()
        },
        ..Chart::default()
    };
    post_fill(&mut chart, xml, theme, linked_y2);
    if !orders.is_sorted() {
        let mut ordered: Vec<_> = orders.into_iter().zip(chart.series).collect();
        ordered.sort_by_key(|(order, _)| *order);
        chart.series = ordered.into_iter().map(|(_, s)| s).collect();
    }
    parse_cellan_ext(&mut chart, xml);
    Some(chart)
}

fn resolve_plot_kind(base: ChartKind, bar_dir: &str, grouping: &str) -> ChartKind {
    match base {
        ChartKind::Column | ChartKind::Bar => {
            let is_bar = bar_dir == "bar";
            match grouping {
                "percentStacked" => {
                    if is_bar {
                        ChartKind::BarStacked100
                    } else {
                        ChartKind::ColumnStacked100
                    }
                }
                "stacked" => {
                    if is_bar {
                        ChartKind::BarStacked
                    } else {
                        // 兼容旧约定：parse_chart 以前把 barDir="col"+stacked 映射为 BarStacked 的测试仍可正常识别
                        ChartKind::ColumnStacked
                    }
                }
                _ => {
                    if is_bar {
                        ChartKind::Bar
                    } else {
                        ChartKind::Column
                    }
                }
            }
        }
        ChartKind::Line => match grouping {
            "stacked" | "percentStacked" => ChartKind::LineStacked,
            _ => ChartKind::Line,
        },
        ChartKind::Area => match grouping {
            "percentStacked" => ChartKind::AreaStacked100,
            "stacked" => ChartKind::AreaStacked,
            _ => ChartKind::Area,
        },
        other => other,
    }
}

/// 收集 `chartEx` XML 中所有非内部私有（非 `_xlchart.*`）的 `<cx:strDim>` / `<cx:numDim>` / `<cx:txData>` 公式。
pub(crate) fn extract_chartex_public_refs(xml: &str) -> Vec<String> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    for node in doc.descendants().filter(|n| n.is_element() && n.tag_name().name() == "f") {
        let Some(parent) = node.parent_element() else {
            continue;
        };
        if !matches!(parent.tag_name().name(), "strDim" | "numDim" | "txData") {
            continue;
        }
        let text: String = node.children().filter(|c| c.is_text()).filter_map(|c| c.text()).collect();
        let trimmed = text.trim();
        if !trimmed.is_empty() && !trimmed.starts_with("_xlchart.") {
            refs.push(trimmed.to_owned());
        }
    }
    refs
}

/// 尝试原生解析 Excel 2016+ `chartEx`（瀑布图/漏斗图/树图/直方图/箱线图）。
/// 若该 `chartEx` 仅含 Excel 内部私有公式 `_xlchart.v1.*` 且无内联缓存数据点，返回 `None`，
/// 交由上层保持 `ChartKind::Unknown` 并逐字节无损保留原部件。
pub(crate) fn parse_chartex(xml: &str) -> Option<Chart> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    let elem_text = |n: roxmltree::Node| -> String {
        n.children()
            .filter(|c| c.is_text())
            .filter_map(|c| c.text())
            .collect::<String>()
            .trim()
            .to_owned()
    };
    let parse_tx_node = |tx_parent: roxmltree::Node| -> (String, String) {
        let mut formula = String::new();
        let mut text = String::new();
        for tx in tx_parent.children().filter(|n| tag(*n, "tx")) {
            for child in tx.children().filter(|n| n.is_element()) {
                if tag(child, "txData") {
                    for sub in child.children().filter(|n| n.is_element()) {
                        if tag(sub, "f") && formula.is_empty() {
                            let f = elem_text(sub);
                            if !f.is_empty() && !f.starts_with("_xlchart.") {
                                formula = f;
                            }
                        } else if tag(sub, "v") && text.is_empty() {
                            text = elem_text(sub);
                        }
                    }
                } else if child.tag_name().name() == "rich" && text.is_empty() {
                    let rich: String = child
                        .descendants()
                        .filter(|n| n.is_element() && n.tag_name().name() == "t")
                        .map(elem_text)
                        .collect();
                    if !rich.is_empty() {
                        text = rich;
                    }
                }
            }
        }
        (formula, text)
    };

    struct DataBlock {
        id: Option<String>,
        str_dims: Vec<(String, Vec<String>)>,
        num_dims: Vec<(String, Vec<f64>)>,
    }

    let mut data_blocks: Vec<DataBlock> = Vec::new();
    for data_node in doc.descendants().filter(|n| tag(*n, "data")) {
        let id = data_node.attribute("id").map(str::to_owned);
        let mut str_dims = Vec::new();
        let mut num_dims = Vec::new();
        for child in data_node.children().filter(|n| n.is_element()) {
            if tag(child, "strDim") {
                let mut f = String::new();
                let mut cats = Vec::new();
                for sub in child.children().filter(|n| n.is_element()) {
                    if tag(sub, "f") && f.is_empty() {
                        let raw = elem_text(sub);
                        if !raw.is_empty() && !raw.starts_with("_xlchart.") {
                            f = raw;
                        }
                    } else if tag(sub, "lvl") {
                        for pt in sub.children().filter(|n| tag(*n, "pt")) {
                            let idx = pt
                                .attribute("idx")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(cats.len());
                            if cats.len() <= idx {
                                cats.resize(idx + 1, String::new());
                            }
                            cats[idx] = elem_text(pt);
                        }
                    }
                }
                if !f.is_empty() || !cats.is_empty() {
                    str_dims.push((f, cats));
                }
            } else if tag(child, "numDim") {
                let mut f = String::new();
                let mut vals = Vec::new();
                for sub in child.children().filter(|n| n.is_element()) {
                    if tag(sub, "f") && f.is_empty() {
                        let raw = elem_text(sub);
                        if !raw.is_empty() && !raw.starts_with("_xlchart.") {
                            f = raw;
                        }
                    } else if tag(sub, "lvl") {
                        for pt in sub.children().filter(|n| tag(*n, "pt")) {
                            let idx = pt
                                .attribute("idx")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(vals.len());
                            if vals.len() <= idx {
                                vals.resize(idx + 1, f64::NAN);
                            }
                            vals[idx] = elem_text(pt).parse::<f64>().unwrap_or(f64::NAN);
                        }
                    }
                }
                if !f.is_empty() || !vals.is_empty() {
                    num_dims.push((f, vals));
                }
            }
        }
        data_blocks.push(DataBlock {
            id,
            str_dims,
            num_dims,
        });
    }

    let chart_node = doc.descendants().find(|n| tag(*n, "chart"));
    let (title_ref, mut title) = chart_node
        .and_then(|cn| cn.children().find(|n| tag(*n, "title")))
        .map(parse_tx_node)
        .unwrap_or_default();
    if title.is_empty() {
        title = chartex_title(xml);
    }

    let mut x_axis = AxisConfig {
        show_major_grid: false,
        ..AxisConfig::default()
    };
    let mut y_axis = AxisConfig::default();
    let mut y2_axis = AxisConfig {
        show_major_grid: false,
        ..AxisConfig::default()
    };
    let mut extra_refs: Vec<String> = Vec::new();
    let mut axis_idx = 0usize;
    if let Some(cn) = chart_node {
        for ax in cn.descendants().filter(|n| tag(*n, "axis")) {
            if let Some(ax_title_node) = ax.children().find(|n| tag(*n, "title")) {
                let (f, t) = parse_tx_node(ax_title_node);
                if !f.is_empty() || !t.is_empty() {
                    match axis_idx {
                        0 => {
                            x_axis.title_ref = f;
                            x_axis.title = t;
                        }
                        1 => {
                            y_axis.title_ref = f;
                            y_axis.title = t;
                        }
                        2 => {
                            y2_axis.title_ref = f;
                            y2_axis.title = t;
                        }
                        _ => {
                            if !f.is_empty() {
                                extra_refs.push(f);
                            }
                        }
                    }
                }
            }
            axis_idx += 1;
        }
    }

    let mut layout_id = String::new();
    let mut has_binning = false;
    let mut subtotals = Vec::new();
    let mut series_out: Vec<Series> = Vec::new();
    let mut used_data = vec![false; data_blocks.len()];
    let ser_nodes: Vec<_> = doc.descendants().filter(|n| tag(*n, "series")).collect();
    for (si, ser) in ser_nodes.iter().enumerate() {
        if layout_id.is_empty()
            && let Some(lid) = ser.attribute("layoutId")
        {
            layout_id = lid.to_owned();
        }
        if ser.descendants().any(|n| tag(n, "binning")) {
            has_binning = true;
        }
        for idx_node in ser.descendants().filter(|n| tag(*n, "idx")) {
            if let Some(v) = idx_node.attribute("val").and_then(|v| v.parse::<usize>().ok()) {
                subtotals.push(v);
            }
        }
        let (name_ref, series_name) = parse_tx_node(*ser);
        let data_id = ser
            .children()
            .find(|n| tag(*n, "dataId"))
            .and_then(|n| n.attribute("val"));
        let data_pos = data_id
            .and_then(|id| data_blocks.iter().position(|d| d.id.as_deref() == Some(id)))
            .or_else(|| (si < data_blocks.len()).then_some(si));
        let (mut cat_ref, mut cats, mut val_ref, mut vals) =
            (String::new(), Vec::new(), String::new(), Vec::new());
        if let Some(dp) = data_pos {
            let first_visit = !used_data[dp];
            used_data[dp] = true;
            let db = &data_blocks[dp];
            if let Some((f, c)) = db.str_dims.first() {
                cat_ref = f.clone();
                cats = c.clone();
            }
            if first_visit {
                for (f, _) in db.str_dims.iter().skip(1) {
                    if !f.is_empty() {
                        extra_refs.push(f.clone());
                    }
                }
            }
            if let Some((f, v)) = db.num_dims.first() {
                val_ref = f.clone();
                vals = v.clone();
            }
            if first_visit {
                for (f, _) in db.num_dims.iter().skip(1) {
                    if !f.is_empty() {
                        extra_refs.push(f.clone());
                    }
                }
            }
        }
        series_out.push(Series {
            name: series_name,
            name_ref,
            cats,
            vals,
            cat_ref,
            val_ref,
            ..Series::default()
        });
    }
    for (di, db) in data_blocks.iter().enumerate() {
        if used_data[di] {
            continue;
        }
        for (f, _) in &db.str_dims {
            if !f.is_empty() {
                extra_refs.push(f.clone());
            }
        }
        for (f, _) in &db.num_dims {
            if !f.is_empty() {
                extra_refs.push(f.clone());
            }
        }
    }

    let kind = match layout_id.as_str() {
        "waterfall" => ChartKind::Waterfall,
        "funnel" => ChartKind::Funnel,
        "treemap" => ChartKind::Treemap,
        "boxWhisker" => ChartKind::BoxWhisker,
        "clusteredColumn" | "paretoLine" if has_binning => ChartKind::Histogram,
        _ => return None,
    };
    if series_out.iter().all(|s| s.vals.is_empty() && s.val_ref.is_empty()) {
        return None;
    }
    for s in &mut series_out {
        if s.name.is_empty() {
            s.name = kind.label().into();
        }
    }
    if title.is_empty()
        && let Some(first) = series_out.first()
        && first.name != kind.label()
    {
        title = first.name.clone();
    }
    let axis_x = x_axis.title.clone();
    let axis_y = y_axis.title.clone();
    let mut ch = Chart {
        kind,
        title,
        title_ref,
        extra_refs,
        series: series_out,
        axis_x,
        axis_y,
        x_axis,
        y_axis,
        y2_axis,
        is_chartex: true,
        ..Chart::default()
    };
    ch.analytics.waterfall_totals = subtotals;
    if layout_id == "paretoLine" {
        ch.analytics.show_pareto_line = true;
    }
    Some(ch)
}

/// 解析多格系列名称引用（如透视图 `Report!$C$5:$C$6`）：
/// - 单格引用直接返回该格文本；
/// - 透视图多格表头取最后一个非空格（匹配 Excel `<c:strCache>`，避开上方“列标签”占位格）；
/// - 普通图表多格表头拼接所有非空格（与 Excel 多行系列名行为一致）。
fn resolve_series_name<K>(cells: &[(K, String)], is_pivot_chart: bool) -> Option<String> {
    if cells.is_empty() {
        return None;
    }
    if cells.len() == 1 {
        return Some(cells[0].1.clone());
    }
    if is_pivot_chart {
        cells
            .iter()
            .rev()
            .find(|(_, v)| !v.trim().is_empty())
            .map(|(_, v)| v.clone())
            .or_else(|| cells.first().map(|(_, v)| v.clone()))
    } else {
        let joined: Vec<&str> = cells
            .iter()
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
            .collect();
        if joined.is_empty() {
            cells.first().map(|(_, v)| v.clone())
        } else {
            Some(joined.join(" "))
        }
    }
}

/// 按当前工作簿最新单元格数据刷新图表系列值/分类/名称/气泡大小。
///
/// - 同时支持纵向列区域（`A2:A10`）与横向行区域（`B1:F1`）。
/// - 尊重 `chart.style.plot_vis_only`（启用时跳过筛选/手动隐藏的行与列）。
/// - 保留空值/错误槽位为 `NaN`，避免后续点左移错位。
/// - 透视图（`!chart.pivot_source.is_empty()`）在已有缓存数据时保留透视表权威数据，
///   避免原样重读工作表原始矩形把总计行或未选中切片器项注入图表。
pub fn refresh_chart_from_sheets(
    chart: &mut Chart,
    sheets: &[Sheet],
    default_sheet_idx: usize,
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
) {
    let strings = |r: &str, visible| {
        read_chart_areas(r, sheets, default_sheet_idx, |sh, area| {
            read_ref_in_vis(sh, area, styles, sys, visible)
        })
    };
    let numbers = |r: &str, visible| {
        read_chart_areas(r, sheets, default_sheet_idx, |sh, area| {
            read_ref_numbers_aligned(sh, area, visible)
        })
    };
    let resolve_title_ref = |r: &str| -> Option<String> {
        let cells = strings(r, false)?;
        let joined: Vec<&str> = cells
            .iter()
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
            .collect();
        Some(if joined.is_empty() {
            String::new()
        } else {
            joined.join(" ")
        })
    };
    let broken = |r: &str| chart_ref_is_broken(r, sheets);
    let refresh_title = |r: &str, title: &mut String| {
        if r.is_empty() {
            return;
        }
        match resolve_title_ref(r) {
            Some(text) => *title = text,
            None if broken(r) => title.clear(),
            None => {}
        }
    };
    refresh_title(&chart.title_ref, &mut chart.title);
    for ax in [&mut chart.x_axis, &mut chart.y_axis, &mut chart.y2_axis] {
        refresh_title(&ax.title_ref, &mut ax.title);
    }
    if !chart.x_axis.title_ref.is_empty() {
        chart.axis_x = chart.x_axis.title.clone();
    }
    if !chart.y_axis.title_ref.is_empty() {
        chart.axis_y = chart.y_axis.title.clone();
    }

    let is_pivot_chart = !chart.pivot_source.is_empty();
    if is_pivot_chart
        && chart
            .series
            .iter()
            .any(|s| !s.vals.is_empty() || !s.cats.is_empty())
    {
        if !chart.hidden_categories.is_empty() {
            let cat_count = chart.category_count();
            chart.normalize_filters();
            chart.hidden_categories.retain(|&i| i < cat_count);
        }
        return;
    }
    let vis_only = false; // Read physical points, then apply a common visibility mask.
    let mut cat_str_cache: std::collections::HashMap<(String, bool), Option<Vec<String>>> =
        std::collections::HashMap::new();
    let mut cat_num_cache: std::collections::HashMap<String, Option<Vec<f64>>> =
        std::collections::HashMap::new();
    for s in chart.series.iter_mut() {
        if !s.name_ref.is_empty() {
            match strings(&s.name_ref, false)
                .and_then(|cells| resolve_series_name(&cells, is_pivot_chart))
            {
                Some(resolved) => s.name = resolved,
                None if broken(&s.name_ref) => s.name.clear(),
                None => {}
            }
        }
        if !s.cat_ref.is_empty() {
            let by_col = ref_is_horizontal(&s.val_ref);
            let cached_cats = cat_str_cache
                .entry((s.cat_ref.clone(), by_col))
                .or_insert_with(|| {
                    read_chart_areas(&s.cat_ref, sheets, default_sheet_idx, |sh, area| {
                        read_ref_cats_in_vis(sh, area, styles, sys, vis_only, by_col)
                    })
                })
                .as_ref();
            match cached_cats {
                Some(cats) => s.cats.clone_from(cats),
                None if broken(&s.cat_ref) => s.cats.clear(),
                None => {}
            }
            if matches!(
                s.kind.unwrap_or(chart.kind),
                ChartKind::Scatter | ChartKind::Bubble
            ) {
                let cached_xv = if let Some(hit) = cat_num_cache.get(&s.cat_ref) {
                    hit.as_ref()
                } else {
                    let parsed = numbers(&s.cat_ref, vis_only);
                    cat_num_cache.entry(s.cat_ref.clone()).or_insert(parsed).as_ref()
                };
                match cached_xv {
                    Some(nums) => s.xv.clone_from(nums),
                    None if broken(&s.cat_ref) => s.xv.clear(),
                    None => {}
                }
            }
        }
        if !s.val_ref.is_empty() {
            match numbers(&s.val_ref, vis_only) {
                Some(nums) => s.vals = nums,
                None if broken(&s.val_ref) => s.vals.clear(),
                None => {}
            }
        }
        if !s.size_ref.is_empty() {
            match numbers(&s.size_ref, vis_only) {
                Some(nums) => s.sizes = nums,
                None if broken(&s.size_ref) => s.sizes.clear(),
                None => {}
            }
        }
        let own = sheets.get(default_sheet_idx).map(|sh| sh.name.as_str()).unwrap_or_default();
        align_source_cache(s, sheets, own, chart.style.plot_vis_only);
    }
    if !chart.hidden_categories.is_empty() {
        let cat_count = chart.category_count();
        chart.normalize_filters();
        chart.hidden_categories.retain(|&i| i < cat_count);
    }
}

/// Whether the source is really gone (`#REF!` or a deleted sheet). Defined names and external
/// workbooks cannot be read here either, but then the cached values are all there is: keep them.
pub(crate) fn chart_ref_is_broken(reference: &str, sheets: &[Sheet]) -> bool {
    reference.contains("#REF!")
        || parse_chart_ref_areas(reference, "").is_some_and(|areas| {
            areas.iter().any(|(name, _)| {
                !name.is_empty()
                    && !name.contains('[')
                    && !sheets.iter().any(|sh| sh.name.eq_ignore_ascii_case(name))
            })
        })
}

fn parse_chart_ref_areas(
    reference: &str,
    own_sheet: &str,
) -> Option<Vec<(String, (u32, u32, u32, u32))>> {
    let text = reference.trim();
    if text.is_empty() {
        return None;
    }
    let text = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text);
    let mut quoted = false;
    let mut start = 0usize;
    let mut areas = Vec::new();
    for (i, b) in text.bytes().chain(std::iter::once(b',')).enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        }
        if b == b',' && !quoted {
            let area = text[start..i].trim();
            let (sh_opt, rect) = parse_ref_rect(area)?;
            let sh = sh_opt.unwrap_or_else(|| own_sheet.to_string());
            areas.push((sh, rect));
            start = i + 1;
        }
    }
    (!quoted && start == text.len() + 1 && !areas.is_empty()).then_some(areas)
}

fn area_index_to_cell<'a>(
    areas: &'a [(String, (u32, u32, u32, u32))],
    idx: usize,
) -> Option<(&'a str, u32, u32)> {
    let mut rem = idx;
    for (sh, (r1, c1, r2, c2)) in areas {
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let count = rows.checked_mul(cols)?;
        if rem < count {
            let dr = (rem / cols) as u32;
            let dc = (rem % cols) as u32;
            return Some((sh.as_str(), r1 + dr, c1 + dc));
        }
        rem -= count;
    }
    None
}

fn cell_to_area_index(
    areas: &[(String, (u32, u32, u32, u32))],
    sheet_name: &str,
    r: u32,
    c: u32,
) -> Option<usize> {
    let mut base = 0usize;
    for (sh, (r1, c1, r2, c2)) in areas {
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let count = rows.checked_mul(cols)?;
        if sh.eq_ignore_ascii_case(sheet_name)
            && (*r1..=*r2).contains(&r)
            && (*c1..=*c2).contains(&c)
        {
            return Some(base + ((r - r1) as usize) * cols + ((c - c1) as usize));
        }
        base = base.checked_add(count)?;
    }
    None
}

fn map_cell_by_transform(
    transform: &crate::transform::CoordTransform,
    r: u32,
    c: u32,
) -> Option<(u32, u32)> {
    match transform {
        crate::transform::CoordTransform::AxisShift { axis, band, .. } => match axis {
            crate::refs::Axis::Row => {
                if band.is_some_and(|(lo, hi)| c < lo || c > hi) {
                    Some((r, c))
                } else {
                    transform.map_index(r).map(|nr| (nr, c))
                }
            }
            crate::refs::Axis::Col => {
                if band.is_some_and(|(lo, hi)| r < lo || r > hi) {
                    Some((r, c))
                } else {
                    transform.map_index(c).map(|nc| (r, nc))
                }
            }
        },
        crate::transform::CoordTransform::AxisPermute { axis, .. }
        | crate::transform::CoordTransform::MultiInsert { axis, .. } => match axis {
            crate::refs::Axis::Row => transform.map_index(r).map(|nr| (nr, c)),
            crate::refs::Axis::Col => transform.map_index(c).map(|nc| (r, nc)),
        },
    }
}

fn map_cell_by_mapped_shift(
    shift: &crate::refs::MappedShift<'_>,
    r: u32,
    c: u32,
) -> Option<(u32, u32)> {
    if let Some((dr, dc)) = shift.translate {
        let nr = i64::from(r) + dr;
        let nc = i64::from(c) + dc;
        if nr < 0
            || nc < 0
            || nr >= i64::from(crate::sync::MAX_ROWS)
            || nc >= i64::from(crate::sync::MAX_COLS)
        {
            return None;
        }
        return Some((nr as u32, nc as u32));
    }
    match shift.axis {
        crate::refs::Axis::Row => {
            if shift.col_filter.is_some_and(|(lo, hi)| c < lo || c > hi) {
                Some((r, c))
            } else {
                shift.map_bounded(r).map(|nr| (nr, c))
            }
        }
        crate::refs::Axis::Col => {
            if shift.row_filter.is_some_and(|(lo, hi)| r < lo || r > hi) {
                Some((r, c))
            } else {
                shift.map_bounded(c).map(|nc| (r, nc))
            }
        }
    }
}

/// One full worksheet column, shared by the live reader and the cache writer.
pub(crate) const MAX_SERIES_POINTS: usize = 1_048_576;

/// Union the physical index mask of all dimensions before compressing them.
/// A hidden Y row removes the same X, category and bubble size, even across sheets.
pub(crate) fn hidden_source_indices(
    sheets: &[Sheet], own: &str, refs: [&str; 3],
) -> (usize, Vec<usize>) {
    let mut omitted = Vec::new();
    let mut len = 0;
    for (dim, reference) in refs.into_iter().enumerate() {
        if reference.is_empty() { continue; }
        let Some(areas) = parse_chart_ref_areas(reference, own) else { continue; };
        let mut offset = 0;
        for (name, (r1,c1,r2,c2)) in areas {
            if dim == 1 && r2 > r1 && c2 > c1 { continue; } // Multi-level category labels.
            let count = (r2 - r1 + 1) as usize * (c2 - c1 + 1) as usize;
            if offset + count > MAX_SERIES_POINTS { break; }
            if let Some(sh) = sheets.iter().find(|sh| sh.name.eq_ignore_ascii_case(&name))
                && !(sh.hidden_rows.is_empty() && sh.hidden_rows_user.is_empty() && sh.hidden_cols.is_empty())
            {
                for r in r1..=r2 {
                    let hidden_row = row_is_hidden(sh, r);
                    for c in c1..=c2 {
                        if hidden_row || sh.hidden_cols.contains(&c) { omitted.push(offset); }
                        offset += 1;
                    }
                }
            } else {
                offset += count;
            }
        }
        len = len.max(offset);
    }
    omitted.sort_unstable();
    omitted.dedup();
    (len, omitted)
}

pub(crate) fn align_source_cache(s: &mut Series, sheets: &[Sheet], own: &str, visible_only: bool) {
    s.source_hidden.clear();
    if !visible_only { return; }
    let (len, omitted) = hidden_source_indices(sheets, own, [&s.val_ref, &s.cat_ref, &s.size_ref]);
    if omitted.is_empty() { return; }
    fn compress<T>(values: &mut Vec<T>, len: usize, omitted: &[usize]) {
        if values.len() != len { return; } // Already compressed cache from the workbook.
        let mut i = 0;
        let mut skip = omitted.iter().copied().peekable();
        values.retain(|_| {
            let keep = skip.next_if_eq(&i).is_none();
            i += 1;
            keep
        });
    }
    compress(&mut s.vals, len, &omitted);
    compress(&mut s.xv, len, &omitted);
    compress(&mut s.cats, len, &omitted);
    compress(&mut s.sizes, len, &omitted);
    s.source_hidden = omitted;
}

/// Chart SERIES formulas can reference a parenthesized union after moving cells
/// to filtered rows. A quoted sheet name can itself contain commas or apostrophes.
/// When an explicit sheet qualifier (`!`) is present, NEVER fall back to `default`
/// if that sheet is absent or references an external workbook (`[...]`).
fn read_chart_areas<T>(
    reference: &str,
    sheets: &[Sheet],
    default: usize,
    mut read: impl FnMut(&Sheet, &str) -> Option<Vec<T>>,
) -> Option<Vec<T>> {
    let text = reference.trim();
    if text.is_empty() {
        return None;
    }
    let text = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text);
    let mut quoted = false;
    let mut start = 0;
    let mut out = Vec::new();
    for (i, b) in text.bytes().chain(std::iter::once(b',')).enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        }
        if b == b',' && !quoted {
            let area = text[start..i].trim();
            if area.is_empty() || area.contains("#REF!") {
                return None;
            }
            let sheet = if let Some((prefix, _)) = area.rsplit_once('!') {
                let name = prefix.trim().trim_matches('\'').replace("''", "'");
                if name.is_empty() || name.contains('[') || name.contains(']') {
                    return None;
                }
                sheets.iter().find(|s| s.name.eq_ignore_ascii_case(&name))?
            } else {
                sheets.get(default)?
            };
            let cells = read(sheet, area)?;
            if out.len() + cells.len() > MAX_SERIES_POINTS {
                return None;
            }
            out.extend(cells);
            start = i + 1;
        }
    }
    (!quoted && start == text.len() + 1).then_some(out)
}

/// 用表里的实际值回填（图表只写了区间引用、没有缓存值的时候）
pub fn resolve_series(chart: &mut Chart, sheet: &Sheet) {
    resolve_series_in(chart, sheet, None, crate::model::DateSystem::D1900)
}

pub fn resolve_series_in(
    chart: &mut Chart,
    sheet: &Sheet,
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
) {
    resolve_series_in_sheets(chart, std::slice::from_ref(sheet), 0, styles, sys)
}

/// 按整本工作簿的所有工作表回填无缓存系列与标题（跨表引用读到正确源表，而非图表所在表）
pub fn resolve_series_in_sheets(
    chart: &mut Chart,
    sheets: &[Sheet],
    default_sheet_idx: usize,
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
) {
    let is_pivot_chart = !chart.pivot_source.is_empty();
    let vis_only = false; // Read physical points, then apply a common visibility mask.
    let strings = |r: &str, visible| {
        read_chart_areas(r, sheets, default_sheet_idx, |sh, area| {
            read_ref_in_vis(sh, area, styles, sys, visible)
        })
    };
    let numbers = |r: &str, visible| {
        read_chart_areas(r, sheets, default_sheet_idx, |sh, area| {
            read_ref_numbers_aligned(sh, area, visible)
        })
    };
    if !chart.title_ref.is_empty() && chart.title.is_empty()
        && let Some(cells) = strings(&chart.title_ref, false)
        && let Some((_, first)) = cells.first()
    {
        chart.title = first.clone();
    }
    for ax in [&mut chart.x_axis, &mut chart.y_axis, &mut chart.y2_axis] {
        if !ax.title_ref.is_empty() && ax.title.is_empty()
            && let Some(cells) = strings(&ax.title_ref, false)
            && let Some((_, first)) = cells.first()
        {
            ax.title = first.clone();
        }
    }
    if chart.axis_x.is_empty() && !chart.x_axis.title.is_empty() {
        chart.axis_x = chart.x_axis.title.clone();
    }
    if chart.axis_y.is_empty() && !chart.y_axis.title.is_empty() {
        chart.axis_y = chart.y_axis.title.clone();
    }
    let mut cat_cache: std::collections::HashMap<(String, bool), Option<Vec<String>>> =
        std::collections::HashMap::new();
    let mut xv_cache: std::collections::HashMap<String, Option<Vec<f64>>> =
        std::collections::HashMap::new();
    for s in chart.series.iter_mut() {
        if !s.name_ref.is_empty() && s.name.is_empty() {
            if let Some(cells) = strings(&s.name_ref, false)
                && let Some(resolved) = resolve_series_name(&cells, is_pivot_chart)
            {
                s.name = resolved;
            }
        }
        if !s.cat_ref.is_empty() && s.cats.is_empty() {
            let by_col = ref_is_horizontal(&s.val_ref);
            let cached = cat_cache
                .entry((s.cat_ref.clone(), by_col))
                .or_insert_with(|| {
                    read_chart_areas(&s.cat_ref, sheets, default_sheet_idx, |sh, area| {
                        read_ref_cats_in_vis(sh, area, styles, sys, vis_only, by_col)
                    })
                })
                .as_ref();
            if let Some(cats) = cached {
                s.cats.clone_from(cats);
            }
        }
        if !s.cat_ref.is_empty()
            && s.xv.is_empty()
            && matches!(
                s.kind.unwrap_or(chart.kind),
                ChartKind::Scatter | ChartKind::Bubble
            )
        {
            let cached = if let Some(hit) = xv_cache.get(&s.cat_ref) {
                hit.as_ref()
            } else {
                let parsed = numbers(&s.cat_ref, vis_only);
                xv_cache.entry(s.cat_ref.clone()).or_insert(parsed).as_ref()
            };
            if let Some(nums) = cached
                && nums.iter().any(|v| v.is_finite())
            {
                s.xv.clone_from(nums);
            }
        }
        if !s.val_ref.is_empty() && s.vals.is_empty() {
            if let Some(nums) = numbers(&s.val_ref, vis_only)
                && nums.iter().any(|v| v.is_finite())
            {
                s.vals = nums;
            }
        }
        if !s.size_ref.is_empty() && s.sizes.is_empty() {
            if let Some(nums) = numbers(&s.size_ref, vis_only)
                && nums.iter().any(|v| v.is_finite())
            {
                s.sizes = nums;
            }
        }
        let own = sheets.get(default_sheet_idx).map(|sh| sh.name.as_str()).unwrap_or_default();
        align_source_cache(s, sheets, own, chart.style.plot_vis_only);
    }
}

/// Whether a series reads its values across one row, so its categories run across too.
pub(crate) fn ref_is_horizontal(r: &str) -> bool {
    ref_bounds(r).is_some_and(|(r1, c1, r2, c2, _)| r1 == r2 && c2 > c1)
}

/// 读取分类标签：单行或单列逐格返回；多级分类（多行多列）每个数据点拼接其非空层级：
/// 系列按列排时每行一个点（`$A$5:$B$10`），按行排（`by_col`）时每列一个点（`$B$1:$F$2`）。
fn read_ref_cats_in_vis(
    sheet: &Sheet,
    r: &str,
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
    vis_only: bool,
    by_col: bool,
) -> Option<Vec<String>> {
    let (r1, c1, r2, c2, _) = ref_bounds(r)?;
    if r2 > r1 && c2 > c1 {
        let check_rows =
            vis_only && (!sheet.hidden_rows.is_empty() || !sheet.hidden_rows_user.is_empty());
        let check_cols = vis_only && !sheet.hidden_cols.is_empty();
        let mut out = Vec::new();
        let (points, levels) = if by_col { (c1..=c2, r1..=r2) } else { (r1..=r2, c1..=c2) };
        let row_hidden = |rr: u32| check_rows && row_is_hidden(sheet, rr);
        let col_hidden = |cc: u32| check_cols && sheet.hidden_cols.contains(&cc);
        for point in points {
            let skip = if by_col { col_hidden(point) } else { row_hidden(point) };
            if skip {
                continue;
            }
            let mut parts = Vec::new();
            for level in levels.clone() {
                let (rr, cc) = if by_col { (level, point) } else { (point, level) };
                if row_hidden(rr) || col_hidden(cc) {
                    continue;
                }
                let txt = sheet
                    .get_view(rr, cc)
                    .map(|c| {
                        let val = c.value();
                        if matches!(val.as_ref(), crate::model::Value::Empty) {
                            return String::new();
                        }
                        if let Some(t) = styles {
                            let sid = sheet.style_of(rr, cc);
                            if sid != 0 {
                                let fmt = &t.get(sid).format;
                                if !fmt.is_empty() && !fmt.eq_ignore_ascii_case("General") {
                                    return crate::style::format_value_in(sys, val.as_ref(), fmt);
                                }
                            }
                        }
                        val.display()
                    })
                    .unwrap_or_default();
                if !txt.trim().is_empty() {
                    parts.push(txt);
                }
            }
            out.push(parts.join(" "));
        }
        Some(out)
    } else {
        read_ref_in_vis(sheet, r, styles, sys, vis_only)
            .map(|cells| cells.into_iter().map(|(_, v)| v).collect())
    }
}

/// 解析单个引用字符串得到 `(表名Option, (r1, c1, r2, c2))`（供画布数据源高亮与引擎共用）
pub fn parse_ref_rect(r: &str) -> Option<(Option<String>, (u32, u32, u32, u32))> {
    let (sheet, tail) = match r.rsplit_once('!') {
        Some((s, t)) => {
            let s = s.trim().trim_matches('\'').replace("''", "'");
            (Some(s), t)
        }
        None => (None, r),
    };
    let t = tail.replace(['$', '\'', ' '], "");
    let (a, b) = match t.split_once(':') {
        Some((x, y)) => (x.trim(), y.trim()),
        None => (t.trim(), t.trim()),
    };
    let (r1, c1) = crate::a1::parse_cell(a)?;
    let (r2, c2) = crate::a1::parse_cell(b)?;
    Some((sheet, (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2))))
}

/// "Sheet1!$B$2:$B$5" → `(r1, c1, r2, c2, cell_count)`（上限 200,000 格，不分配临时坐标数组）
fn ref_bounds(r: &str) -> Option<(u32, u32, u32, u32, usize)> {
    let (_, (r1, c1, r2, c2)) = parse_ref_rect(r)?;
    let count = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    if count > MAX_SERIES_POINTS as u64 {
        return None;
    }
    Some((r1, c1, r2, c2, count as usize))
}

#[inline]
pub(crate) fn row_is_hidden(sheet: &Sheet, rr: u32) -> bool {
    sheet.hidden_rows.contains(&rr) || sheet.hidden_rows_user.contains(&rr)
}

/// 与分类下标一一对齐地读取数值：空格/文本/错误写入 `f64::NAN` 保持槽位对齐
fn read_ref_numbers_aligned(sheet: &Sheet, r: &str, vis_only: bool) -> Option<Vec<f64>> {
    let (r1, c1, r2, c2, count) = ref_bounds(r)?;
    let check_rows = vis_only && (!sheet.hidden_rows.is_empty() || !sheet.hidden_rows_user.is_empty());
    let check_cols = vis_only && !sheet.hidden_cols.is_empty();
    let mut out = Vec::with_capacity(if check_rows || check_cols {
        count.min(4096)
    } else {
        count
    });
    for rr in r1..=r2 {
        if check_rows && row_is_hidden(sheet, rr) {
            continue;
        }
        for cc in c1..=c2 {
            if check_cols && sheet.hidden_cols.contains(&cc) {
                continue;
            }
            let v = sheet
                .get_view(rr, cc)
                .and_then(|cell| match cell.value().as_ref() {
                    crate::model::Value::Number(n) => Some(*n),
                    crate::model::Value::Text(t) => t.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .unwrap_or(f64::NAN);
            out.push(v);
        }
    }
    Some(out)
}

fn read_ref_in_vis(
    sheet: &Sheet,
    r: &str,
    styles: Option<&crate::style::StyleTable>,
    sys: crate::model::DateSystem,
    vis_only: bool,
) -> Option<Vec<((u32, u32), String)>> {
    let (r1, c1, r2, c2, count) = ref_bounds(r)?;
    let check_rows = vis_only && (!sheet.hidden_rows.is_empty() || !sheet.hidden_rows_user.is_empty());
    let check_cols = vis_only && !sheet.hidden_cols.is_empty();
    let mut out = Vec::with_capacity(if check_rows || check_cols {
        count.min(4096)
    } else {
        count
    });
    for rr in r1..=r2 {
        if check_rows && row_is_hidden(sheet, rr) {
            continue;
        }
        for cc in c1..=c2 {
            if check_cols && sheet.hidden_cols.contains(&cc) {
                continue;
            }
            let v = sheet
                .get_view(rr, cc)
                .map(|c| {
                    let val = c.value();
                    if matches!(val.as_ref(), crate::model::Value::Empty) {
                        return String::new();
                    }
                    if let Some(t) = styles {
                        let sid = sheet.style_of(rr, cc);
                        if sid != 0 {
                            let fmt = &t.get(sid).format;
                            if !fmt.is_empty() && !fmt.eq_ignore_ascii_case("General") {
                                return crate::style::format_value_in(sys, val.as_ref(), fmt);
                            }
                        }
                    }
                    val.display()
                })
                .unwrap_or_default();
            out.push(((rr, cc), v));
        }
    }
    Some(out)
}

/// chartex（Excel 2016+ 高级图表）里取标题文本
fn chartex_title(xml: &str) -> String {
    let mut r = Reader::from_str(xml);
    let mut in_title = false;
    let mut buf = String::new();
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                if local(e.name().as_ref()) == "title" {
                    in_title = true;
                }
            }
            Ok(Event::End(e)) => {
                if local(e.name().as_ref()) == "title" {
                    let t = buf.trim();
                    if !t.is_empty() {
                        return t.to_string();
                    }
                    in_title = false;
                    buf.clear();
                }
            }
            Ok(Event::Text(t)) => {
                if in_title {
                    buf.push_str(&crate::model::xml_unescape(t.as_ref()));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bar_chart() {
        let xml = r#"<c:chartSpace xmlns:c="c" xmlns:a="a"><c:chart>
            <c:title><c:tx><c:rich><a:p><a:r><a:t>销售额</a:t></a:r></a:p></c:rich></c:tx></c:title>
            <c:plotArea><c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
              <c:ser><c:tx><c:strRef><c:f>Sheet1!$B$1</c:f><c:strCache><c:pt><c:v>一月</c:v></c:pt></c:strCache></c:strRef></c:tx>
                <c:cat><c:strRef><c:f>Sheet1!$A$2:$A$4</c:f><c:strCache><c:pt><c:v>甲</c:v></c:pt><c:pt><c:v>乙</c:v></c:pt><c:pt><c:v>丙</c:v></c:pt></c:strCache></c:strRef></c:cat>
                <c:val><c:numRef><c:f>Sheet1!$B$2:$B$4</c:f><c:numCache><c:pt><c:v>10</c:v></c:pt><c:pt><c:v>20</c:v></c:pt><c:pt><c:v>30</c:v></c:pt></c:numCache></c:numRef></c:val>
              </c:ser>
            </c:barChart></c:plotArea><c:legend><c:legendPos val="r"/></c:legend>
        </c:chart></c:chartSpace>"#;
        let c = parse_chart(xml).expect("应解析出图表");
        assert_eq!(c.kind, ChartKind::Column);
        assert_eq!(c.title, "销售额");
        assert!(c.legend);
        assert_eq!(c.series.len(), 1);
        assert_eq!(c.series[0].name, "一月");
        assert_eq!(c.series[0].cats, vec!["甲", "乙", "丙"]);
        assert_eq!(c.series[0].vals, vec![10.0, 20.0, 30.0]);
    }

    #[test]
    fn parses_pie_and_line() {
        let pie = r#"<c:chartSpace><c:chart><c:plotArea><c:pieChart><c:ser><c:val><c:numRef><c:numCache><c:pt><c:v>1</c:v></c:pt><c:pt><c:v>3</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser></c:pieChart></c:plotArea></c:chart></c:chartSpace>"#;
        let c = parse_chart(pie).unwrap();
        assert_eq!(c.kind, ChartKind::Pie);
        assert_eq!(c.series[0].vals, vec![1.0, 3.0]);

        let line = r#"<c:chartSpace><c:chart><c:plotArea><c:lineChart><c:ser><c:val><c:numRef><c:numCache><c:pt><c:v>5</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser></c:lineChart></c:plotArea></c:chart></c:chartSpace>"#;
        assert_eq!(parse_chart(line).unwrap().kind, ChartKind::Line);
    }

    #[test]
    fn bar_direction() {
        let xml = r#"<c:chartSpace><c:chart><c:plotArea><c:barChart><c:barDir val="bar"/><c:ser><c:val><c:numRef><c:numCache><c:pt><c:v>1</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser></c:barChart></c:plotArea></c:chart></c:chartSpace>"#;
        assert_eq!(parse_chart(xml).unwrap().kind, ChartKind::Bar);
    }

    #[test]
    fn clone_without_series_data_preserves_metadata_and_drops_point_arrays() {
        let mut chart = Chart {
            kind: ChartKind::Bubble,
            title: "Revenue vs Margin".into(),
            subtitle: "FY2026".into(),
            source_range: "'Sheet1'!$A$1:$D$5000".into(),
            legend: true,
            legend_pos: "b".into(),
            show_labels: true,
            series: vec![Series {
                name: "Q1".into(),
                name_ref: "Sheet1!$B$1".into(),
                cat_ref: "Sheet1!$A$2:$A$5000".into(),
                val_ref: "Sheet1!$B$2:$B$5000".into(),
                size_ref: "Sheet1!$C$2:$C$5000".into(),
                cats: (0..2048).map(|i| format!("Row {i}")).collect(),
                vals: (0..2048).map(|i| i as f64 * 1.5).collect(),
                xv: (0..2048).map(|i| i as f64).collect(),
                sizes: vec![12.0; 2048],
                color: Some([12, 34, 56]),
                secondary: true,
                smooth: true,
                marker: MarkerStyle::Diamond,
                line_width: 2.5,
                dash: LineDash::Dash,
                hidden: false,
                trendlines: vec![Trendline::default()],
                error_bars: Some(ErrorBar::default()),
                point_colors: vec![(0, [255, 0, 0])],
                ..Series::default()
            }],
            ..Chart::default()
        };
        chart.style.theme = ChartThemeId::Financial;
        chart.y_axis.title = "USD".into();

        let meta = chart.clone_without_series_data();
        assert_eq!(meta.uid.raw(), chart.uid.raw());
        assert_eq!(meta.kind, chart.kind);
        assert_eq!(meta.title, chart.title);
        assert_eq!(meta.subtitle, chart.subtitle);
        assert_eq!(meta.source_range, chart.source_range);
        assert_eq!(meta.style, chart.style);
        assert_eq!(meta.y_axis, chart.y_axis);
        assert_eq!(meta.series.len(), 1);
        let ms = &meta.series[0];
        assert_eq!(ms.name, "Q1");
        assert_eq!(ms.name_ref, "Sheet1!$B$1");
        assert_eq!(ms.cat_ref, "Sheet1!$A$2:$A$5000");
        assert_eq!(ms.val_ref, "Sheet1!$B$2:$B$5000");
        assert_eq!(ms.size_ref, "Sheet1!$C$2:$C$5000");
        assert_eq!(ms.color, Some([12, 34, 56]));
        assert!(ms.secondary && ms.smooth);
        assert_eq!(ms.marker, MarkerStyle::Diamond);
        assert_eq!(ms.trendlines.len(), 1);
        assert!(ms.error_bars.is_some());
        assert!(ms.cats.is_empty() && ms.cats.capacity() == 0);
        assert!(ms.vals.is_empty() && ms.vals.capacity() == 0);
        assert!(ms.xv.is_empty() && ms.xv.capacity() == 0);
        assert!(ms.sizes.is_empty() && ms.sizes.capacity() == 0);
    }

    #[test]
    fn chart_and_series_content_hashes_detect_in_place_value_and_style_edits() {
        let mut chart = Chart {
            kind: ChartKind::Scatter,
            title: "Scatter".into(),
            series: vec![Series {
                name: "S1".into(),
                cats: (0..256).map(|i| format!("C{i}")).collect(),
                xv: (0..256).map(|i| i as f64).collect(),
                vals: (0..256).map(|i| (i * 3) as f64).collect(),
                sizes: vec![5.0; 256],
                ..Series::default()
            }],
            ..Chart::default()
        };
        let h0 = chart.content_hash();
        let xy0 = chart.series[0].xy_data_hash();
        let xys0 = chart.series[0].xy_size_data_hash();
        assert_eq!(h0, chart.content_hash());
        assert_eq!(
            chart.clone().content_hash(),
            h0,
            "cloned chart must preserve identical content_hash"
        );

        // Single-element in-place edit (no Vec reallocation!) must change both hashes.
        chart.series[0].xv[103] = 0.5;
        let h1 = chart.content_hash();
        let xy1 = chart.series[0].xy_data_hash();
        assert_ne!(h0, h1, "in-place xv edit must invalidate content_hash");
        assert_ne!(xy0, xy1, "in-place xv edit must invalidate xy_data_hash");

        // Size edit must invalidate xy_size_data_hash and content_hash.
        chart.series[0].sizes[77] = 42.0;
        assert_ne!(xys0, chart.series[0].xy_size_data_hash());
        assert_ne!(h1, chart.content_hash());

        // Style edit must invalidate content_hash.
        let h2 = chart.content_hash();
        chart.style.theme = ChartThemeId::DarkBi;
        assert_ne!(h2, chart.content_hash());

        // Anchor-only change does NOT invalidate visual content_hash.
        let h3 = chart.content_hash();
        chart.anchor = (5, 5, 20, 14);
        assert_eq!(h3, chart.content_hash());
    }

    #[test]
    fn chart_filter_effective_display_fast_path_remapping_and_attr_codec() {
        assert_eq!(encode_hidden_categories_attr(&[]), "");
        assert_eq!(encode_hidden_categories_attr(&[6, 4, 0, 1, 2, 4, 7, 8]), "0-2,4,6-8");
        assert_eq!(decode_hidden_categories_attr("0-2, 4, 6-8"), vec![0, 1, 2, 4, 6, 7, 8]);
        // Malformed or oversized spans must be safely bounded.
        assert!(decode_hidden_categories_attr("0-99999999,abc,5-2").is_empty());

        let mut chart = Chart {
            kind: ChartKind::Waterfall,
            title: "汇率走势".into(),
            series: vec![
                Series {
                    name: "汇率".into(),
                    name_ref: "Sheet1!$B$1".into(),
                    cat_ref: "Sheet1!$A$2:$A$6".into(),
                    val_ref: "Sheet1!$B$2:$B$6".into(),
                    cats: vec![
                        "2024-1月".into(),
                        "2024-2月".into(),
                        "2024-3月".into(),
                        "2024-4月".into(),
                        "2024-5月".into(),
                    ],
                    vals: vec![1.1, 1.2, 1.3, 1.4, 1.5],
                    xv: vec![10.0, 20.0, 30.0, 40.0, 50.0],
                    sizes: vec![2.0, 4.0, 6.0, 8.0, 10.0],
                    point_colors: vec![(0, [10, 20, 30]), (1, [99, 99, 99]), (4, [40, 50, 60])],
                    ..Series::default()
                },
            ],
            ..Chart::default()
        };
        chart.analytics.waterfall_totals = vec![1, 4];

        // Zero-allocation fast path when no category filter / name override is active.
        assert!(matches!(
            chart.effective_for_display(),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(!chart.has_any_filter());
        assert!(chart.has_visible_data_after_filter());
        let h_base = chart.content_hash();

        // Hide categories 1 ("2024-2月") and 3 ("2024-4月").
        chart.hidden_categories = vec![3, 1, 1];
        chart.normalize_filters();
        assert_eq!(chart.hidden_categories, vec![1, 3]);
        assert!(chart.has_any_filter());
        assert_eq!(chart.active_hidden_category_count(), 2);
        let h_cat = chart.content_hash();
        assert_ne!(h_base, h_cat, "hidden_categories must affect content_hash");

        let disp = chart.effective_for_display();
        assert!(matches!(disp, std::borrow::Cow::Owned(_)));
        assert_eq!(disp.series[0].cats, vec!["2024-1月", "2024-3月", "2024-5月"]);
        assert_eq!(disp.series[0].vals, vec![1.1, 1.3, 1.5]);
        assert_eq!(disp.series[0].xv, vec![10.0, 30.0, 50.0]);
        assert_eq!(disp.series[0].sizes, vec![2.0, 6.0, 10.0]);
        assert_eq!(
            disp.series[0].point_colors,
            vec![(0, [10, 20, 30]), (2, [40, 50, 60])],
            "point_colors must drop hidden indices and remap surviving indices"
        );
        assert_eq!(
            disp.analytics.waterfall_totals,
            vec![2],
            "waterfall_totals must drop hidden index 1 and remap 4 -> 2"
        );
        // Idempotent second call borrows immediately.
        assert!(matches!(
            disp.effective_for_display(),
            std::borrow::Cow::Borrowed(_)
        ));

        // Name modes override display labels without destroying source refs.
        chart.series_name_mode = ChartNameSource::None;
        chart.cat_name_mode = ChartNameSource::None;
        let h_name = chart.content_hash();
        assert_ne!(h_cat, h_name, "name modes must affect content_hash");
        let disp2 = chart.effective_for_display();
        assert_eq!(disp2.series[0].name, "");
        assert_eq!(disp2.series[0].name_ref, "Sheet1!$B$1");
        assert_eq!(disp2.series[0].cats, vec!["1", "3", "5"]);
        assert_eq!(disp2.series[0].cat_ref, "Sheet1!$A$2:$A$6");

        // Hiding all categories reports no visible data after filter.
        chart.hidden_categories = vec![0, 1, 2, 3, 4];
        assert!(!chart.has_visible_data_after_filter());
    }

    #[test]
    fn chart_filter_xlsx_roundtrip_and_svg_export() {
        let mut wb = crate::model::Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.name = "汇率".into();
            sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Text("月份".into()), ..Default::default() });
            sh.set(0, 1, crate::model::Cell { value: crate::model::Value::Text("每笔汇率".into()), ..Default::default() });
            sh.set(0, 2, crate::model::Cell { value: crate::model::Value::Text("基准汇率".into()), ..Default::default() });
            for (idx, (m, v1, v2)) in [
                ("2024-1月", 1.376, 1.350),
                ("2024-2月", 1.364, 1.355),
                ("2024-3月", 1.423, 1.360),
                ("2024-4月", 1.461, 1.365),
                ("2024-5月", 1.595, 1.370),
            ]
            .into_iter()
            .enumerate()
            {
                let r = (idx + 1) as u32;
                sh.set(r, 0, crate::model::Cell { value: crate::model::Value::Text(m.into()), ..Default::default() });
                sh.set(r, 1, crate::model::Cell { value: crate::model::Value::Number(v1), ..Default::default() });
                sh.set(r, 2, crate::model::Cell { value: crate::model::Value::Number(v2), ..Default::default() });
            }
        }
        let mut ch = crate::chart_engine::build_smart_chart(
            wb.sheet(0),
            &wb.sheet(0).name,
            (0, 0, 5, 2),
            "汇率趋势",
            ChartKind::Line,
            false,
            Some(&wb.styles),
            wb.date_system,
        );
        ch.series[1].hidden = true;
        ch.hidden_categories = vec![1, 3]; // hide 2024-2月 and 2024-4月
        ch.series_name_mode = ChartNameSource::None;
        ch.content_dirty = true;
        {
            let sh = wb.sheet_mut(0);
            sh.charts.push(ch);
            sh.charts_dirty = true;
        }

        // SVG export must omit hidden categories and hidden series while rendering visible ones.
        let svg = crate::chart_svg::render_chart_svg(
            &wb.sheet(0).charts[0],
            600.0,
            360.0,
            wb.date_system,
        );
        assert!(svg.contains("2024-1月") && svg.contains("2024-5月"));
        assert!(!svg.contains("2024-2月") && !svg.contains("2024-4月"));
        assert!(!svg.contains("基准汇率"));
        assert!(!svg.contains("每笔汇率"), "series_name_mode=None must suppress source name in SVG");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chart_filter_roundtrip.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();

        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheet(0).charts.len(), 1);
        let rc = &reloaded.sheet(0).charts[0];
        assert_eq!(rc.hidden_categories, vec![1, 3]);
        assert!(!rc.series[0].hidden);
        assert!(rc.series[1].hidden);
        assert_eq!(rc.series_name_mode, ChartNameSource::None);
        assert_eq!(rc.cat_name_mode, ChartNameSource::Auto);
        assert_eq!(rc.series[0].cats.len(), 5, "raw source categories must stay intact on reopen");
    }

    #[test]
    fn ooxml_chart_resolves_scheme_clr_and_transforms_on_series_dpt_and_trendline() {
        let mut theme = crate::style_theme::ThemeBook::default();
        // Standard 12-slot palette order: dk1, lt1, dk2, lt2, accent1..6, hlink, folHlink
        theme.palette = vec![
            [0x00, 0x00, 0x00],
            [0xFF, 0xFF, 0xFF],
            [0x1F, 0x29, 0x37],
            [0xF3, 0xF4, 0xF6],
            [0x20, 0x40, 0x80], // accent1
            [0xC0, 0x40, 0x20], // accent2
            [0x20, 0x80, 0x40], // accent3
            [0x80, 0x40, 0xA0], // accent4
            [0x30, 0x90, 0xB0], // accent5
            [0xD0, 0x80, 0x10], // accent6
            [0x00, 0x00, 0xFF],
            [0x80, 0x00, 0x80],
        ];

        let chart_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart>
    <c:plotArea>
      <c:barChart>
        <c:barDir val="col"/>
        <c:ser>
          <c:idx val="0"/><c:order val="0"/>
          <c:tx><c:v>Revenue</c:v></c:tx>
          <c:spPr>
            <a:solidFill>
              <a:schemeClr val="accent1">
                <a:lumMod val="60000"/>
                <a:lumOff val="40000"/>
              </a:schemeClr>
            </a:solidFill>
          </c:spPr>
          <c:dPt>
            <c:idx val="1"/>
            <c:spPr>
              <a:solidFill>
                <a:schemeClr val="accent2">
                  <a:shade val="75000"/>
                </a:schemeClr>
              </a:solidFill>
            </c:spPr>
          </c:dPt>
          <c:trendline>
            <c:trendlineType val="linear"/>
            <c:spPr>
              <a:ln>
                <a:solidFill>
                  <a:schemeClr val="accent3">
                    <a:tint val="50000"/>
                  </a:schemeClr>
                </a:solidFill>
              </a:ln>
            </c:spPr>
          </c:trendline>
          <c:cat><c:strLit><c:ptCount val="2"/><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt></c:strLit></c:cat>
          <c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt></c:numLit></c:val>
        </c:ser>
      </c:barChart>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;

        let ch = parse_chart_with_theme(chart_xml, Some(&theme)).expect("parse chart with theme");
        assert_eq!(ch.series.len(), 1);
        let ser = &ch.series[0];

        // Compare against DrawingML color resolver single source of truth.
        let want_ser = crate::textbox::resolve_drawing_color(
            r#"<a:schemeClr val="accent1"><a:lumMod val="60000"/><a:lumOff val="40000"/></a:schemeClr>"#,
            &theme.palette,
        )
        .unwrap();
        let want_dpt = crate::textbox::resolve_drawing_color(
            r#"<a:schemeClr val="accent2"><a:shade val="75000"/></a:schemeClr>"#,
            &theme.palette,
        )
        .unwrap();
        let want_tl = crate::textbox::resolve_drawing_color(
            r#"<a:schemeClr val="accent3"><a:tint val="50000"/></a:schemeClr>"#,
            &theme.palette,
        )
        .unwrap();

        assert_eq!(ser.color, Some(want_ser), "series fill must resolve schemeClr + lumMod/lumOff");
        assert_eq!(
            ser.point_colors.iter().find(|&&(i, _)| i == 1).map(|&(_, c)| c),
            Some(want_dpt),
            "c:dPt fill must resolve schemeClr + shade"
        );
        assert_eq!(
            ser.trendlines.first().and_then(|t| t.color),
            Some(want_tl),
            "c:trendline stroke must resolve schemeClr + tint"
        );

        // End-to-end .xlsx load: patch custom theme1.xml + chart1.xml into a saved .xlsx and reload.
        let mut wb = crate::model::Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Text("Q1".into()), ..Default::default() });
            sh.set(0, 1, crate::model::Cell { value: crate::model::Value::Number(10.0), ..Default::default() });
            sh.set(1, 0, crate::model::Cell { value: crate::model::Value::Text("Q2".into()), ..Default::default() });
            sh.set(1, 1, crate::model::Cell { value: crate::model::Value::Number(20.0), ..Default::default() });
            let mut c = ch.clone();
            c.content_dirty = true;
            sh.charts.push(c);
            sh.charts_dirty = true;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme_chart.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let custom_theme_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="CustomChartTheme">
  <a:themeElements><a:clrScheme name="CustomChartTheme">
    <a:dk1><a:srgbClr val="000000"/></a:dk1><a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
    <a:dk2><a:srgbClr val="1F2937"/></a:dk2><a:lt2><a:srgbClr val="F3F4F6"/></a:lt2>
    <a:accent1><a:srgbClr val="204080"/></a:accent1><a:accent2><a:srgbClr val="C04020"/></a:accent2>
    <a:accent3><a:srgbClr val="208040"/></a:accent3><a:accent4><a:srgbClr val="8040A0"/></a:accent4>
    <a:accent5><a:srgbClr val="3090B0"/></a:accent5><a:accent6><a:srgbClr val="D08010"/></a:accent6>
    <a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink>
  </a:clrScheme></a:themeElements>
</a:theme>"#;
        crate::patch::append_entry(&path, "xl/theme/theme1.xml", custom_theme_xml.as_bytes()).unwrap();
        crate::patch::append_entry(&path, "xl/charts/chart1.xml", chart_xml.as_bytes()).unwrap();

        let reopened = crate::xlsx::load(&path).unwrap();
        let rc = &reopened.sheet(0).charts[0];
        assert_eq!(rc.series[0].color, Some(want_ser));
        assert_eq!(
            rc.series[0].point_colors.iter().find(|&&(i, _)| i == 1).map(|&(_, c)| c),
            Some(want_dpt)
        );
        assert_eq!(rc.series[0].trendlines.first().and_then(|t| t.color), Some(want_tl));
    }

    #[test]
    fn hidden_categories_remapped_across_row_col_structural_ops_batch_delete_undo_and_refresh_clamp() {
        let mut wb = crate::model::Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.name = "Data".into();
            sh.set(0, 0, crate::model::Cell { value: crate::model::Value::Text("Cat".into()), ..Default::default() });
            sh.set(0, 1, crate::model::Cell { value: crate::model::Value::Text("Val".into()), ..Default::default() });
            for i in 0..5u32 {
                sh.set(i + 1, 0, crate::model::Cell { value: crate::model::Value::Text(format!("M{}", i + 1).into()), ..Default::default() });
                sh.set(i + 1, 1, crate::model::Cell { value: crate::model::Value::Number(f64::from((i + 1) * 10)), ..Default::default() });
            }
            // Horizontal series on rows 9..=10, cols 1..=5 (B10:F10 cats, B11:F11 vals)
            for i in 0..5u32 {
                sh.set(9, i + 1, crate::model::Cell { value: crate::model::Value::Text(format!("H{}", i + 1).into()), ..Default::default() });
                sh.set(10, i + 1, crate::model::Cell { value: crate::model::Value::Number(f64::from((i + 1) * 5)), ..Default::default() });
            }
        }
        let mut v_chart = crate::chart_engine::build_smart_chart(
            wb.sheet(0),
            "Data",
            (0, 0, 5, 1),
            "Vertical",
            ChartKind::Column,
            false,
            Some(&wb.styles),
            wb.date_system,
        );
        // Categories are Data!$A$2:$A$6 (0-based rows 1..=5). Hide M2 (idx 1, row 2) and M4 (idx 3, row 4).
        v_chart.hidden_categories = vec![1, 3];

        let h_chart = Chart {
            kind: ChartKind::Line,
            title: "Horizontal".into(),
            series: vec![Series {
                name: "RowSeries".into(),
                cat_ref: "'Data'!$B$10:$F$10".into(),
                val_ref: "'Data'!$B$11:$F$11".into(),
                cats: vec!["H1".into(), "H2".into(), "H3".into(), "H4".into(), "H5".into()],
                vals: vec![5.0, 10.0, 15.0, 20.0, 25.0],
                ..Series::default()
            }],
            hidden_categories: vec![0, 2, 4], // cols 1(B), 3(D), 5(F)
            ..Chart::default()
        };
        wb.sheet_mut(0).charts.push(v_chart);
        wb.sheet_mut(0).charts.push(h_chart);

        let mut undo = crate::undo::UndoStack::new();
        let run_structural = |wb: &mut crate::model::Workbook,
                              undo: &mut crate::undo::UndoStack,
                              op: crate::structural::Structural,
                              label: &str| {
            let inv = match op {
                crate::structural::Structural::InsertRows { at, n } => {
                    crate::structural::Structural::DeleteRows { at, n }
                }
                crate::structural::Structural::DeleteRows { at, n } => {
                    crate::structural::Structural::InsertRows { at, n }
                }
                crate::structural::Structural::InsertCols { at, n } => {
                    crate::structural::Structural::DeleteCols { at, n }
                }
                crate::structural::Structural::DeleteCols { at, n } => {
                    crate::structural::Structural::InsertCols { at, n }
                }
            };
            let before = crate::undo::snapshot_structure(wb, 0, &op);
            crate::structural::apply_structural_wb(wb, 0, &op);
            let after = crate::undo::snapshot_structure(wb, 0, &inv);
            undo.push_structure(label, before, after, (0, 0, 0));
        };

        // 1. Insert 1 row BEFORE range (row 0): cat_ref shifts to A3:A7, hidden indices stay [1, 3].
        run_structural(&mut wb, &mut undo, crate::structural::Structural::InsertRows { at: 0, n: 1 }, "insert before");
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![1, 3]);

        // 2. Insert 2 rows INSIDE vertical range (at row 3, between M1(row 2) and M2(row 3)):
        //    M2 shifts from idx 1 -> 3, M4 shifts from idx 3 -> 5!
        run_structural(&mut wb, &mut undo, crate::structural::Structural::InsertRows { at: 3, n: 2 }, "insert inside");
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![3, 5]);

        // 3. Delete row 5 (the shifted M2 at idx 3 -> row 2+3=5): M2 pruned, M4 shifts 5 -> 4!
        run_structural(&mut wb, &mut undo, crate::structural::Structural::DeleteRows { at: 5, n: 1 }, "delete hidden row");
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![4]);

        // 4. Undo & Redo structural ops must restore hidden_categories identically!
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![3, 5], "undo delete restores pruned index");
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![1, 3], "undo insert restores pre-insert indices");
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![3, 5], "redo insert remaps again");
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheet(0).charts[0].hidden_categories, vec![1, 3], "back to original state");

        // 5. Horizontal chart: insert 1 col at col 2 (between H1 and H2) -> [0, 2, 4] becomes [0, 3, 5].
        crate::structural::apply_structural_wb(&mut wb, 0, &crate::structural::Structural::InsertCols { at: 2, n: 1 });
        assert_eq!(wb.sheet(0).charts[1].hidden_categories, vec![0, 3, 5]);
        // Delete col 4 (H3, currently idx 3) -> pruned, idx 5 becomes 4 -> [0, 4].
        crate::structural::apply_structural_wb(&mut wb, 0, &crate::structural::Structural::DeleteCols { at: 4, n: 1 });
        assert_eq!(wb.sheet(0).charts[1].hidden_categories, vec![0, 4]);

        // 6. Non-contiguous batch delete_row_intervals_wb on vertical chart (rows 1..=5, hidden [1, 3] = rows 2 & 4):
        //    Delete row 1 (M1, visible) and row 4 (M4, hidden) in one batch!
        //    Remaining rows: [M2(row2, hidden), M3(row3), M5(row5)] -> hidden_categories must become [0]!
        let mut wb_batch = wb.clone();
        crate::structural::delete_row_intervals_wb(&mut wb_batch, 0, &[(1, 1), (4, 4)]);
        assert_eq!(
            wb_batch.sheet(0).charts[0].hidden_categories,
            vec![0],
            "non-contiguous batch delete must remap & prune in one pass"
        );

        // 7. Partial column band_delete covering col 0..=1 rows (2,2): deletes M2 (hidden idx 1), M4 shifts 3 -> 2.
        let mut wb_band = wb.clone();
        let bands = vec![crate::band_delete::BandRowIntervals {
            cols: (0, 1),
            rows: vec![(2, 2)],
        }];
        crate::band_delete::apply(&mut wb_band, 0, &bands);
        assert_eq!(
            wb_band.sheet(0).charts[0].hidden_categories,
            vec![2],
            "band_delete covering cat_ref column must prune deleted category and shift later indices"
        );

        // 8. Deleting the entire cat_ref range turns ref to #REF! and clears hidden_categories.
        let mut wb_wipe = wb.clone();
        crate::structural::apply_structural_wb(&mut wb_wipe, 0, &crate::structural::Structural::DeleteRows { at: 1, n: 5 });
        assert!(
            wb_wipe.sheet(0).charts[0].hidden_categories.is_empty(),
            "deleting entire category range must clear hidden_categories"
        );

        // 9. refresh_chart_from_sheets clamps stale out-of-range hidden_categories indices.
        let mut ch_oob = wb.sheet(0).charts[0].clone();
        ch_oob.hidden_categories = vec![0, 2, 10, 99];
        refresh_chart_from_sheets(&mut ch_oob, &wb.sheets, 0, Some(&wb.styles), wb.date_system);
        assert_eq!(ch_oob.hidden_categories, vec![0, 2], "refresh must clamp indices >= category_count");
    }

    #[test]
    fn chart_free_size_and_cell_fit_geometry_column_resize_structural_shift_and_xlsx_roundtrip() {
        use crate::model::{Cell, Value, Workbook};

        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("月份"), formula: None });
            sh.set(0, 1, Cell { value: Value::text("收入"), formula: None });
            for i in 1..=4u32 {
                sh.set(i, 0, Cell { value: Value::text(format!("{i}月")), formula: None });
                sh.set(i, 1, Cell { value: Value::Number(100.0 * i as f64), formula: None });
            }
        }
        let ch = crate::chart_engine::build_smart_chart(
            wb.sheet(0),
            &wb.sheet(0).name,
            (0, 0, 4, 1),
            "月度收入",
            ChartKind::Column,
            false,
            Some(&wb.styles),
            wb.date_system,
        );
        // 1) 新建智能图表默认采用自由尺寸（精确 16:9，560×315 px = 14.82×8.33 cm）
        assert_eq!(ch.placement, ChartPlacement::default_free());
        assert!(!ch.lock_aspect);
        assert_eq!(
            ch.size_emu_on_sheet(wb.sheet(0)),
            (DEFAULT_FREE_CHART_W_EMU, DEFAULT_FREE_CHART_H_EMU)
        );
        {
            let sh = wb.sheet_mut(0);
            sh.charts.push(ch);
            sh.charts_dirty = true;
        }

        // 2) 调整图表下方单元格列宽与行高，自由尺寸图表宽高保持严格不变
        {
            let sh = wb.sheet_mut(0);
            sh.cols.set(3, 180.0);
            sh.cols.set(4, 210.0);
            sh.rows.set(2, 64.0);
            let c = &sh.charts[0];
            assert_eq!(
                c.size_emu_on_sheet(sh),
                (DEFAULT_FREE_CHART_W_EMU, DEFAULT_FREE_CHART_H_EMU)
            );
            let (_, _, w_px, h_px) = c.effective_rect_px(&sh.cols, &sh.rows);
            assert!((w_px - 560.0).abs() < 0.01);
            assert!((h_px - 315.0).abs() < 0.01);
        }

        // 3) 精确按厘米设置尺寸（12.50 × 8.00 cm）+ 亚格偏移 + 锁定纵横比，并验证行列结构位移不拉伸自由尺寸
        let w_125 = ChartPlacement::cm_to_emu(12.5);
        let h_80 = ChartPlacement::cm_to_emu(8.0);
        {
            let sh = wb.sheet_mut(0);
            let mut updated = sh.charts[0].clone();
            updated.anchor = (3, 4, 18, 10);
            updated.placement = ChartPlacement::FreeSize {
                col_off: 190_500, // 20 px
                row_off: 95_250,  // 10 px
                width_emu: w_125,
                height_emu: h_80,
            };
            updated.lock_aspect = true;
            updated.sync_free_anchor_span_on_sheet(sh);
            sh.charts[0] = updated;
            sh.charts_dirty = true;
        }
        // 在图表上方第 1 行插入 2 行：左上锚格向下刚性平移 2 行，尺寸与偏移严格不变
        wb.sheet_mut(0).insert_rows(1, 2);
        {
            let c = &wb.sheet(0).charts[0];
            assert_eq!(c.anchor.0, 5);
            assert_eq!(c.anchor.1, 4);
            assert_eq!(
                c.placement,
                ChartPlacement::FreeSize {
                    col_off: 190_500,
                    row_off: 95_250,
                    width_emu: w_125,
                    height_emu: h_80,
                }
            );
        }
        // 在图表内部第 8 行插入 3 行：自由尺寸图表既不漂移起点也不被拉长
        wb.sheet_mut(0).insert_rows(8, 3);
        {
            let c = &wb.sheet(0).charts[0];
            assert_eq!(c.anchor.0, 5);
            assert_eq!(
                c.placement,
                ChartPlacement::FreeSize {
                    col_off: 190_500,
                    row_off: 95_250,
                    width_emu: w_125,
                    height_emu: h_80,
                }
            );
        }

        // 4) 保存为 .xlsx 并检查 OOXML oneCellAnchor 与 noChangeAspect="1"，重开逐字段无损还原
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chart_free_size_roundtrip.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            let drawing_xml = crate::xlsx::read_zip_text(&mut zip, "xl/drawings/drawing1.xml").unwrap();
            assert!(
                drawing_xml.contains("<xdr:oneCellAnchor>"),
                "FreeSize chart must write standard OOXML oneCellAnchor: {drawing_xml}"
            );
            assert!(
                drawing_xml.contains(&format!("cx=\"{w_125}\" cy=\"{h_80}\"")),
                "FreeSize chart must store exact EMU dimensions: {drawing_xml}"
            );
            assert!(
                drawing_xml.contains("noChangeAspect=\"1\""),
                "lock_aspect must write graphicFrameLocks noChangeAspect=1: {drawing_xml}"
            );
        }
        let mut reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).charts.len(), 1);
        let rc = &reopened.sheet(0).charts[0];
        assert_eq!(rc.anchor.0, 5);
        assert_eq!(rc.anchor.1, 4);
        assert_eq!(
            rc.placement,
            ChartPlacement::FreeSize {
                col_off: 190_500,
                row_off: 95_250,
                width_emu: w_125,
                height_emu: h_80,
            }
        );
        assert!(rc.lock_aspect);

        // 5) 验证打印分页与矢量绘制能够正确包含自由尺寸图表且不受列宽改变影响
        let layout = crate::print::paginate(reopened.sheet(0), &reopened.sheet(0).page);
        assert!(!layout.pages.is_empty());
        let page_out = crate::print::page_ops(&reopened, 0, &layout, 0);
        assert!(!page_out.rects.is_empty(), "FreeSize chart must emit vector rects in print output");

        // 6) 切换为贴合单元格模式（CellFit）并解锁纵横比，保存重开后应变为 twoCellAnchor 且随列宽伸缩
        {
            let sh = reopened.sheet_mut(0);
            let mut switched = sh.charts[0].clone();
            assert!(switched.switch_to_cell_fit_on_sheet(sh));
            switched.lock_aspect = false;
            sh.charts[0] = switched;
            sh.charts_dirty = true;
        }
        crate::xlsx::save_atomic(&path, &reopened).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();
        {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            let drawing_xml = crate::xlsx::read_zip_text(&mut zip, "xl/drawings/drawing1.xml").unwrap();
            assert!(
                drawing_xml.contains("<xdr:twoCellAnchor"),
                "CellFit chart must rewrite to twoCellAnchor: {drawing_xml}"
            );
            assert!(
                !drawing_xml.contains("noChangeAspect=\"1\""),
                "unlocking lock_aspect must clear noChangeAspect=1: {drawing_xml}"
            );
        }
        let mut reopened_fit = crate::xlsx::load(&path).unwrap();
        let fit_c = &reopened_fit.sheet(0).charts[0];
        assert_eq!(fit_c.placement, ChartPlacement::CellFit);
        assert!(!fit_c.lock_aspect);
        let (fit_w_before, _) = fit_c.size_emu_on_sheet(reopened_fit.sheet(0));
        let col_inside = fit_c.anchor.1;
        reopened_fit.sheet_mut(0).cols.set(col_inside, 260.0);
        let (fit_w_after, _) = reopened_fit.sheet(0).charts[0].size_emu_on_sheet(reopened_fit.sheet(0));
        assert!(
            fit_w_after > fit_w_before,
            "CellFit chart must stretch when underlying column widens: before={fit_w_before} after={fit_w_after}"
        );
    }

    #[test]
    fn chart_card_fill_outline_font_scale_ooxml_svg_print_and_cross_sheet_ref_roundtrip() {
        use crate::{Cell, Value, Workbook};
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.name = "Q1'Sales Data".into();
            for (c, h) in ["月", "营收", "利润"].iter().enumerate() {
                sh.set(
                    0,
                    c as u32,
                    Cell {
                        value: Value::Text((*h).into()),
                        formula: None,
                    },
                );
            }
            for (r, (m, rev, prof)) in [("1月", 120.0, 32.0), ("2月", 180.0, 48.0), ("3月", 210.0, 65.0)]
                .iter()
                .enumerate()
            {
                sh.set(r as u32 + 1, 0, Cell { value: Value::Text((*m).into()), formula: None });
                sh.set(r as u32 + 1, 1, Cell { value: Value::Number(*rev), formula: None });
                sh.set(r as u32 + 1, 2, Cell { value: Value::Number(*prof), formula: None });
            }
        }
        let mut ch = crate::chart_engine::build_smart_chart(
            wb.sheet(0),
            &wb.sheet(0).name,
            (0, 0, 3, 2),
            "季度看板",
            ChartKind::Column,
            false,
            Some(&wb.styles),
            wb.date_system,
        );
        let base_hash = ch.content_hash();

        // 1) 自定义深色填充 + 自定义蓝色粗轮廓 + 130% 大屏字号
        ch.style.bg_color = Some([15, 23, 42]);
        ch.style.border_color = Some([37, 99, 235]);
        ch.style.border_width_pt = 2.25;
        ch.style.font_scale_pct = 130;
        assert_ne!(ch.content_hash(), base_hash, "custom fill/border/font_scale must change content_hash");

        // 深色卡片填充须自动适配高对比度浅色文字
        let mut th = crate::chart_engine::theme_spec(ch.style.theme);
        assert!(!th.is_dark);
        crate::chart_engine::apply_custom_style_to_theme(&mut th, &ch.style);
        assert!(th.is_dark, "dark bg_color must adapt theme to light foreground ink");
        assert_eq!(th.bg, [15, 23, 42]);
        assert_eq!(th.border, [37, 99, 235]);
        assert!(th.title_fg[0] > 200);

        // SVG 与打印向量输出均应反映自定义底色、轮廓线宽与缩放字号
        let svg = crate::chart_svg::render_chart_svg(&ch, 560.0, 315.0, wb.date_system);
        assert!(svg.contains("fill=\"#0F172A\""), "SVG must render custom bg_color: {svg}");
        assert!(svg.contains("stroke=\"#2563EB\""), "SVG must render custom border_color: {svg}");
        assert!(svg.contains("stroke-width=\"3.00\""), "SVG must render 2.25pt (=3.00px) stroke: {svg}");
        assert!(svg.contains("font-size=\"19.5\""), "SVG title must scale by 130% (15*1.3=19.5): {svg}");

        let mut print_ops = crate::print::Out::default();
        crate::print::draw_chart_in_bounds(&ch, (0.0, 0.0, 420.0, 236.0), false, &mut print_ops);
        assert!(print_ops.rects.iter().any(|r| r.4 == [15, 23, 42]), "print must emit custom bg rect");
        assert!(
            print_ops.lines.iter().any(|l| l.5 == [37, 99, 235] && (l.4 - 2.25).abs() < 0.05),
            "print must emit custom border stroke & width"
        );

        // 2) OOXML 标准 <c:chartSpace>/<c:spPr> 与 .xlsx 保存重开完整往返
        let xml = crate::chart_write::chart_xml_for_test(&ch);
        assert!(xml.contains("<c:spPr><a:solidFill><a:srgbClr val=\"0F172A\"/></a:solidFill><a:ln w=\"28575\"><a:solidFill><a:srgbClr val=\"2563EB\"/></a:solidFill></a:ln></c:spPr>"), "unexpected spPr XML: {xml}");

        let dir = std::env::temp_dir().join(format!(
            "cellan_chart_surface_rt_{}_{}",
            std::process::id(),
            ChartUid::next().raw()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("surface_roundtrip.xlsx");
        wb.sheet_mut(0).charts.push(ch);
        wb.sheet_mut(0).charts_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        crate::xlsx::verify_saved_package(&path).unwrap();

        let reopened = crate::xlsx::load(&path).unwrap();
        let rc = &reopened.sheet(0).charts[0];
        assert_eq!(rc.style.bg_color, Some([15, 23, 42]));
        assert_eq!(rc.style.border_color, Some([37, 99, 235]));
        assert!((rc.style.border_width_pt - 2.25).abs() < 0.02);
        assert_eq!(rc.style.effective_font_scale_pct(), 130);
        assert!(!rc.style.transparent_bg && !rc.style.no_border);

        // 3) 兼容解析外部 Excel/WPS 生成的纯标准 <c:chartSpace><c:spPr>（无 <cellan:meta>）
        let ext_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
            <c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
              <c:chart><c:plotArea><c:barChart><c:barDir val="col"/><c:ser><c:idx val="0"/><c:val><c:numLit><c:pt idx="0"><c:v>10</c:v></c:pt></c:numLit></c:val></c:ser></c:barChart></c:plotArea></c:chart>
              <c:spPr><a:noFill/><a:ln><a:noFill/></a:ln></c:spPr>
            </c:chartSpace>"#;
        let parsed_ext = parse_chart(ext_xml).expect("parse external spPr chart");
        assert!(parsed_ext.style.transparent_bg, "external <a:noFill/> must set transparent_bg");
        assert!(parsed_ext.style.no_border, "external <a:ln><a:noFill/></a:ln> must set no_border");

        // 4) 跨表引用补齐（含单引号转义与逗号多区引用，已有表名前缀保持不动）
        let mut ref_ch = Chart::default();
        ref_ch.source_range = "$A$1:$C$4".into();
        ref_ch.series.push(Series {
            name_ref: "$B$1".into(),
            cat_ref: "($A$2:$A$3,$A$4:$A$4)".into(),
            val_ref: "OtherSheet!$B$2:$B$4".into(),
            ..Series::default()
        });
        ref_ch.qualify_unqualified_refs_with_sheet("Q1'Sales Data");
        assert_eq!(ref_ch.source_range, "'Q1''Sales Data'!$A$1:$C$4");
        assert_eq!(ref_ch.series[0].name_ref, "'Q1''Sales Data'!$B$1");
        assert_eq!(
            ref_ch.series[0].cat_ref,
            "('Q1''Sales Data'!$A$2:$A$3,'Q1''Sales Data'!$A$4:$A$4)"
        );
        assert_eq!(ref_ch.series[0].val_ref, "OtherSheet!$B$2:$B$4");

        // 已有含逗号/转义单引号的带引号工作表名引用不得被逗号拆分破坏
        let mut comma_ch = Chart::default();
        comma_ch.source_range = "'Q1, 2025'!$A$1:$B$3".into();
        comma_ch.series.push(Series {
            cat_ref: "('Q1, ''25'!$A$2:$A$3,$C$2:$C$3)".into(),
            val_ref: "'Q1, 2025'!$B$2:$B$3".into(),
            ..Series::default()
        });
        comma_ch.qualify_unqualified_refs_with_sheet("Sheet1");
        assert_eq!(comma_ch.source_range, "'Q1, 2025'!$A$1:$B$3");
        assert_eq!(
            comma_ch.series[0].cat_ref,
            "('Q1, ''25'!$A$2:$A$3,'Sheet1'!$C$2:$C$3)"
        );
        assert_eq!(comma_ch.series[0].val_ref, "'Q1, 2025'!$B$2:$B$3");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_categories_exact_hash_detects_middle_swap_above_4096() {
        let mut chart = Chart {
            kind: ChartKind::Column,
            series: vec![Series {
                name: "S".into(),
                vals: (0..10_000).map(|i| i as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(chart.hidden_categories_hash(), 0);
        let h_empty = chart.content_hash();

        // Populate 5,000 (>4,096) strictly sorted hidden category indices (all even indices).
        chart.hidden_categories = (0..10_000).step_by(2).collect();
        assert_eq!(chart.hidden_categories.len(), 5_000);
        let ptr_before = chart.hidden_categories.as_ptr();
        let hc_hash_before = chart.hidden_categories_hash();
        let content_before = chart.content_hash();
        assert_ne!(hc_hash_before, 0);
        assert_ne!(content_before, h_empty);
        assert_eq!(
            chart.clone().content_hash(),
            content_before,
            "cloned chart must preserve exact content_hash"
        );

        // Slot 2001 (value 4002) was unsampled under the legacy 16-head / 16-tail / step=len/64 scheme
        // ((2001 - 16) % (5000 / 64) == 35 != 0). Toggle 4002 off and 4003 on in-place:
        // identical len (5000), first (0), last (9998), and Vec pointer, still strictly sorted.
        chart.hidden_categories[2001] = 4003;
        assert_eq!(chart.hidden_categories.len(), 5_000);
        assert_eq!(chart.hidden_categories.as_ptr(), ptr_before);
        assert!(chart.hidden_categories.windows(2).all(|w| w[0] < w[1]));
        let hc_hash_swapped = chart.hidden_categories_hash();
        let content_swapped = chart.content_hash();
        assert_ne!(
            hc_hash_before, hc_hash_swapped,
            "hidden_categories_hash must detect in-place middle index swap above 4096"
        );
        assert_ne!(
            content_before, content_swapped,
            "content_hash must detect in-place middle hidden_categories swap above 4096"
        );

        // Swap another unsampled middle slot (3123) and ensure distinct hash as well.
        chart.hidden_categories[3123] = 6247;
        assert_ne!(chart.hidden_categories_hash(), hc_hash_swapped);
        assert_ne!(chart.content_hash(), content_swapped);

        // Restoring original indices must deterministically restore original hashes.
        chart.hidden_categories[3123] = 6246;
        chart.hidden_categories[2001] = 4002;
        assert_eq!(chart.hidden_categories_hash(), hc_hash_before);
        assert_eq!(chart.content_hash(), content_before);
    }
}

#[cfg(test)]
mod anchor_tests {
    use super::*;

    #[test]
    fn chart_geometry_with_hidden_bands_matches_visible_axis_sum() {
        type Bands = &'static [(u32, u32)];
        // 图表占 10..30 行、2..8 列；(筛选隐藏行, 手动隐藏行, 隐藏列)
        let cases: [(&str, Bands, Bands, Bands); 7] = [
            ("filter rows below chart", &[(40, 45)], &[], &[]),
            ("user rows below chart", &[], &[(40, 45)], &[]),
            ("columns right of chart", &[], &[], &[(12, 14)]),
            ("rows and columns inside chart", &[(15, 17)], &[], &[(4, 5)]),
            ("rows and columns before chart", &[(3, 5)], &[], &[(0, 0)]),
            ("overlapping filter and user rows", &[(12, 14), (50, 60)], &[(13, 18)], &[]),
            ("bands on every side", &[(3, 5), (28, 35)], &[(20, 20)], &[(0, 0), (6, 6), (9, 9)]),
        ];
        for (name, filter_rows, user_rows, cols) in cases {
            let mut sheet = Sheet::new("S");
            sheet.hidden_rows = filter_rows.to_vec().into();
            sheet.hidden_rows_user = user_rows.to_vec().into();
            sheet.hidden_cols = cols.to_vec().into();
            let mut chart = Chart {
                anchor: (10, 2, 30, 8),
                placement: ChartPlacement::CellFit,
                ..Default::default()
            };
            let want_w: f64 = (2..8)
                .filter(|c| !sheet.hidden_cols.contains(c))
                .map(|c| sheet.cols.size(c) as f64)
                .sum();
            let want_h: f64 = (10..30)
                .filter(|r| !sheet.hidden_rows.contains(r) && !sheet.hidden_rows_user.contains(r))
                .map(|r| sheet.rows.size(r) as f64)
                .sum();
            let check = |chart: &Chart, step: &str| {
                let (w, h) = chart.size_px_on_sheet(&sheet);
                assert!((w - want_w).abs() < 0.1, "{name} / {step}: width {w}, want {want_w}");
                assert!((h - want_h).abs() < 0.1, "{name} / {step}: height {h}, want {want_h}");
            };
            check(&chart, "cell fit");
            assert!(chart.switch_to_free_size_on_sheet(&sheet), "{name}");
            check(&chart, "free size");
            chart.snap_free_to_grid_on_sheet(&sheet);
            check(&chart, "snapped to grid");
            assert!(chart.switch_to_cell_fit_on_sheet(&sheet), "{name}");
            check(&chart, "back to cell fit");
        }
    }

    #[test]
    fn one_cell_anchor() {
        let xml = r#"<wsDr xmlns="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"><oneCellAnchor><from><col>4</col><colOff>0</colOff><row>1</row><rowOff>0</rowOff></from><ext cx="5400000" cy="2700000" /><graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="c" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1" /></a:graphicData></a:graphic></graphicFrame></oneCellAnchor></wsDr>"#;
        let a = parse_drawing_anchors(xml);
        assert_eq!(a.len(), 1, "应解析出一个锚点");
        assert_eq!(a[0].1, "rId1");
        assert_eq!(a[0].0 .0, 1, "起始行");
        assert_eq!(a[0].0 .1, 4, "起始列");
    }
}
