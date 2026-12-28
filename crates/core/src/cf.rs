//! 条件格式：解析 <conditionalFormatting> + dxf 格式表，并在渲染时给出叠加样式。
//!
//! 只做「看得见」的部分：比较规则、包含文本、重复/唯一、前 N、高于/低于平均、
//! 公式规则、色阶、数据条。图标集读取但不着色（见 README 的已知限制）。

mod sort_inputs;

use crate::model::{Sheet, Value};
use std::collections::HashMap;

/// 差异格式（styles.xml 里的 <dxf>）
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Dxf {
    pub bold: bool,
    pub italic: bool,
    pub color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    /// 字体名（dxf 的 <font><name val="…"/>），None 表示不改字体
    pub font: Option<String>,
    /// 差异数字格式（dxf 的 <numFmt formatCode="…"/>），None 表示不改
    pub num_fmt: Option<String>,
    /// 差异边框（任一方向有 style 就记一条），None 表示不改边框
    pub border: Option<DxfBorder>,
}

/// dxf 里的差异边框：左、右、上、下各边独立（Excel 允许四边不同 style/颜色）。
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct DxfBorder {
    /// 0=左 1=右 2=上 3=下；`(style, color)`，color 缺省按黑色
    pub sides: [Option<(String, [u8; 3])>; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CfOp {
    Less,
    LessEq,
    Equal,
    NotEqual,
    GreaterEq,
    Greater,
    Between,
    NotBetween,
}

impl CfOp {
    fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "lessThan" => CfOp::Less,
            "lessThanOrEqual" => CfOp::LessEq,
            "equal" => CfOp::Equal,
            "notEqual" => CfOp::NotEqual,
            "greaterThanOrEqual" => CfOp::GreaterEq,
            "greaterThan" => CfOp::Greater,
            "between" => CfOp::Between,
            "notBetween" => CfOp::NotBetween,
            _ => return None,
        })
    }
    pub fn label(&self) -> &'static str {
        match self {
            CfOp::Less => "小于",
            CfOp::LessEq => "小于等于",
            CfOp::Equal => "等于",
            CfOp::NotEqual => "不等于",
            CfOp::GreaterEq => "大于等于",
            CfOp::Greater => "大于",
            CfOp::Between => "介于",
            CfOp::NotBetween => "不介于",
        }
    }
}

/// 条件格式阈值类型（OOXML cfvo/@type）
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CfvoKind {
    Min,
    Max,
    Num,
    Percent,
    Percentile,
    Formula,
}

/// 一个阈值：类型 + 数值（公式型把原文放在 formula）
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Cfvo {
    pub kind: CfvoKind,
    pub val: f64,
    pub formula: String,
}

impl PartialEq for Cfvo {
    fn eq(&self, other: &Self) -> bool {
        let Self { kind, val, formula } = self;
        *kind == other.kind
            && (*val == other.val || (val.is_nan() && other.val.is_nan()))
            && *formula == other.formula
    }
}

impl Default for Cfvo {
    fn default() -> Self {
        Cfvo { kind: CfvoKind::Min, val: 0.0, formula: String::new() }
    }
}

impl Cfvo {
    pub fn new(kind: CfvoKind, val: f64) -> Self {
        Cfvo { kind, val, formula: String::new() }
    }
    pub fn min() -> Self {
        Cfvo::new(CfvoKind::Min, 0.0)
    }
    pub fn max() -> Self {
        Cfvo::new(CfvoKind::Max, 0.0)
    }
    pub fn from_type(ty: &str, val: Option<f64>) -> Self {
        let kind = match ty {
            "max" => CfvoKind::Max,
            "num" => CfvoKind::Num,
            "percent" => CfvoKind::Percent,
            "percentile" => CfvoKind::Percentile,
            "formula" => CfvoKind::Formula,
            _ => CfvoKind::Min,
        };
        Cfvo { kind, val: val.unwrap_or(0.0), formula: String::new() }
    }
    pub fn type_name(&self) -> &'static str {
        match self.kind {
            CfvoKind::Min => "min",
            CfvoKind::Max => "max",
            CfvoKind::Num => "num",
            CfvoKind::Percent => "percent",
            CfvoKind::Percentile => "percentile",
            CfvoKind::Formula => "formula",
        }
    }
    /// 求这个阈值在当前块数据下的实际数：percent 相对 min..max，percentile 取包含式分位
    pub fn resolve(&self, min: f64, max: f64, sorted: &[f64]) -> f64 {
        match self.kind {
            CfvoKind::Min => min,
            CfvoKind::Max => max,
            CfvoKind::Num => self.val,
            CfvoKind::Percent => min + (max - min) * (self.val / 100.0),
            CfvoKind::Percentile => percentile_inc(sorted, self.val / 100.0),
            CfvoKind::Formula => self
                .formula
                .trim_start_matches('=')
                .trim()
                .parse::<f64>()
                .unwrap_or(min),
        }
    }
}

/// Excel PERCENTILE.INC：k=(n-1)*p 线性插值
pub fn percentile_inc(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = p.clamp(0.0, 1.0);
    let k = (sorted.len() - 1) as f64 * p;
    let lo = k.floor() as usize;
    let hi = k.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (k - lo as f64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TextOp {
    Contains,
    NotContains,
    BeginsWith,
    EndsWith,
}

impl TextOp {
    pub fn from_ooxml(s: &str) -> Option<Self> {
        Some(match s {
            "containsText" => TextOp::Contains,
            "notContainsText" => TextOp::NotContains,
            "beginsWith" => TextOp::BeginsWith,
            "endsWith" => TextOp::EndsWith,
            _ => return None,
        })
    }
    pub fn ooxml_type(self) -> &'static str {
        match self {
            TextOp::Contains => "containsText",
            TextOp::NotContains => "notContainsText",
            TextOp::BeginsWith => "beginsWith",
            TextOp::EndsWith => "endsWith",
        }
    }
    pub fn ooxml_operator(self) -> &'static str {
        match self {
            TextOp::Contains => "containsText",
            TextOp::NotContains => "notContains",
            TextOp::BeginsWith => "beginsWith",
            TextOp::EndsWith => "endsWith",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            TextOp::Contains => "文本包含",
            TextOp::NotContains => "文本不包含",
            TextOp::BeginsWith => "开头为",
            TextOp::EndsWith => "结尾为",
        }
    }
}

/// 发生日期条件（OOXML cfRule type="timePeriod" @timePeriod）
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TimePeriod {
    Today,
    Yesterday,
    Tomorrow,
    Last7Days,
    ThisWeek,
    LastWeek,
    NextWeek,
    ThisMonth,
    LastMonth,
    NextMonth,
}

impl TimePeriod {
    pub const ALL: [TimePeriod; 10] = [
        TimePeriod::Today,
        TimePeriod::Yesterday,
        TimePeriod::Tomorrow,
        TimePeriod::Last7Days,
        TimePeriod::ThisWeek,
        TimePeriod::LastWeek,
        TimePeriod::NextWeek,
        TimePeriod::ThisMonth,
        TimePeriod::LastMonth,
        TimePeriod::NextMonth,
    ];
    pub fn from_ooxml(s: &str) -> Option<Self> {
        Some(match s {
            "today" => TimePeriod::Today,
            "yesterday" => TimePeriod::Yesterday,
            "tomorrow" => TimePeriod::Tomorrow,
            "last7Days" => TimePeriod::Last7Days,
            "thisWeek" => TimePeriod::ThisWeek,
            "lastWeek" => TimePeriod::LastWeek,
            "nextWeek" => TimePeriod::NextWeek,
            "thisMonth" => TimePeriod::ThisMonth,
            "lastMonth" => TimePeriod::LastMonth,
            "nextMonth" => TimePeriod::NextMonth,
            _ => return None,
        })
    }
    pub fn as_ooxml(self) -> &'static str {
        match self {
            TimePeriod::Today => "today",
            TimePeriod::Yesterday => "yesterday",
            TimePeriod::Tomorrow => "tomorrow",
            TimePeriod::Last7Days => "last7Days",
            TimePeriod::ThisWeek => "thisWeek",
            TimePeriod::LastWeek => "lastWeek",
            TimePeriod::NextWeek => "nextWeek",
            TimePeriod::ThisMonth => "thisMonth",
            TimePeriod::LastMonth => "lastMonth",
            TimePeriod::NextMonth => "nextMonth",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            TimePeriod::Today => "今天",
            TimePeriod::Yesterday => "昨天",
            TimePeriod::Tomorrow => "明天",
            TimePeriod::Last7Days => "过去7天",
            TimePeriod::ThisWeek => "本周",
            TimePeriod::LastWeek => "上周",
            TimePeriod::NextWeek => "下周",
            TimePeriod::ThisMonth => "本月",
            TimePeriod::LastMonth => "上月",
            TimePeriod::NextMonth => "下月",
        }
    }
    /// 按 Excel 1900 日期序列号判断某天是否命中目标日期段
    pub fn matches_serial(self, serial: f64, today_serial: i64) -> bool {
        self.matches_serial_in(serial, today_serial, crate::model::DateSystem::D1900)
    }

    /// 按指定日期系统（1900 / 1904）的序列号判断某天是否命中目标日期段
    pub fn matches_serial_in(
        self,
        serial: f64,
        today_serial: i64,
        sys: crate::model::DateSystem,
    ) -> bool {
        let min_serial = if sys.is_1904() { 0.0 } else { 1.0 };
        if !serial.is_finite() || serial < min_serial {
            return false;
        }
        let d = serial.floor() as i64;
        match self {
            TimePeriod::Today => d == today_serial,
            TimePeriod::Yesterday => d == today_serial - 1,
            TimePeriod::Tomorrow => d == today_serial + 1,
            TimePeriod::Last7Days => d >= today_serial - 6 && d <= today_serial,
            TimePeriod::ThisWeek | TimePeriod::LastWeek | TimePeriod::NextWeek => {
                // D1900: 2023-01-01 (Sunday) = 44927 => (44927 - 1) % 7 = 0 -> Sun=0..Sat=6.
                // D1904: 1904-01-01 (Friday) = 0, 2023-01-01 (Sunday) = 43465 => (43465 + 5) % 7 = 0.
                let dow = if sys.is_1904() {
                    (today_serial + 5).rem_euclid(7)
                } else {
                    (today_serial - 1).rem_euclid(7)
                };
                let week_start = today_serial - dow;
                let (lo, hi) = match self {
                    TimePeriod::ThisWeek => (week_start, week_start + 6),
                    TimePeriod::LastWeek => (week_start - 7, week_start - 1),
                    TimePeriod::NextWeek => (week_start + 7, week_start + 13),
                    _ => unreachable!(),
                };
                d >= lo && d <= hi
            }
            TimePeriod::ThisMonth | TimePeriod::LastMonth | TimePeriod::NextMonth => {
                let Some((ty, tm, _)) =
                    crate::formula::functions::serial_to_date_in(sys, today_serial as f64)
                else {
                    return false;
                };
                let Some((y, m, _)) = crate::formula::functions::serial_to_date_in(sys, d as f64)
                else {
                    return false;
                };
                let (want_y, want_m) = match self {
                    TimePeriod::ThisMonth => (ty, tm),
                    TimePeriod::LastMonth => {
                        if tm == 1 { (ty - 1, 12) } else { (ty, tm - 1) }
                    }
                    TimePeriod::NextMonth => {
                        if tm == 12 { (ty + 1, 1) } else { (ty, tm + 1) }
                    }
                    _ => unreachable!(),
                };
                y == want_y && m == want_m
            }
        }
    }
}

/// 当前日期在指定日期系统（1900 / 1904）下的序列号（本地天粒度，与 `TODAY()` 同源）
pub fn today_excel_serial_in(sys: crate::model::DateSystem) -> i64 {
    crate::formula::functions::now_serial_uncached_in(sys).floor() as i64
}

/// 当前日期的 Excel 1900 序列号（天粒度）
pub fn today_excel_serial() -> i64 {
    today_excel_serial_in(crate::model::DateSystem::D1900)
}

/// 数据条双向渲染几何信息（支持正负双向、零轴线与隐藏数值）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarOverlay {
    /// 条左端在单元格宽度的比例 0..1
    pub start: f32,
    /// 条右端在单元格宽度的比例 0..1
    pub end: f32,
    /// 当数据区跨 0 时，零轴线所在位置 0..1
    pub axis: Option<f32>,
    /// 填充色
    pub color: [u8; 3],
    /// 是否负值条
    pub is_neg: bool,
    /// false 时仅画数据条、隐藏单元格数值（OOXML dataBar showValue="0"）
    pub show_value: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CfKind {
    CellIs { op: CfOp, a: String, b: String, dxf: usize },
    Text { contains: String, dxf: usize },
    /// 文本匹配扩展（不含/开头/结尾/包含）
    TextMatch { op: TextOp, text: String, dxf: usize },
    /// 发生日期（今天/昨天/明天/过去7天/本周/上周/下周/本月/上月/下月）
    TimePeriod { period: TimePeriod, dxf: usize },
    /// 空值 / 非空值
    Blanks { blank: bool, dxf: usize },
    /// 错误值 / 无错误
    Errors { error: bool, dxf: usize },
    Dup { unique: bool, dxf: usize },
    Top { top: bool, n: u32, percent: bool, dxf: usize },
    Avg { above: bool, dxf: usize },
    Expr { formula: String, dxf: usize },
    Scale { points: Vec<(Cfvo, [u8; 3])> },
    Bar {
        color: [u8; 3],
        neg_color: Option<[u8; 3]>,
        min: Cfvo,
        max: Cfvo,
        show_value: bool,
    },
    /// 图标集：set 是 OOXML 的 iconSet 名，thresholds 是各档下限（min/max/percent/…）
    IconSet { set: String, reverse: bool, thresholds: Vec<Cfvo>, show_value: bool },
}

impl CfKind {
    pub fn bar_default(color: [u8; 3], min: Cfvo, max: Cfvo) -> Self {
        CfKind::Bar {
            color,
            neg_color: Some([220, 53, 69]),
            min,
            max,
            show_value: true,
        }
    }

    pub fn dxf_id(&self) -> Option<usize> {
        match self {
            CfKind::CellIs { dxf, .. }
            | CfKind::Text { dxf, .. }
            | CfKind::TextMatch { dxf, .. }
            | CfKind::TimePeriod { dxf, .. }
            | CfKind::Blanks { dxf, .. }
            | CfKind::Errors { dxf, .. }
            | CfKind::Dup { dxf, .. }
            | CfKind::Top { dxf, .. }
            | CfKind::Avg { dxf, .. }
            | CfKind::Expr { dxf, .. } => Some(*dxf),
            CfKind::Scale { .. } | CfKind::Bar { .. } | CfKind::IconSet { .. } => None,
        }
    }

    pub fn remap_dxf(&mut self, map: &[usize]) {
        let slot = match self {
            CfKind::CellIs { dxf, .. }
            | CfKind::Text { dxf, .. }
            | CfKind::TextMatch { dxf, .. }
            | CfKind::TimePeriod { dxf, .. }
            | CfKind::Blanks { dxf, .. }
            | CfKind::Errors { dxf, .. }
            | CfKind::Dup { dxf, .. }
            | CfKind::Top { dxf, .. }
            | CfKind::Avg { dxf, .. }
            | CfKind::Expr { dxf, .. } => dxf,
            CfKind::Scale { .. } | CfKind::Bar { .. } | CfKind::IconSet { .. } => return,
        };
        if let Some(&mapped) = map.get(*slot) {
            *slot = mapped;
        }
    }

    /// Rewrite every formula-bearing threshold/expression in this rule, including
    /// `Expr`, `CellIs`, and `CfvoKind::Formula` thresholds in `Scale`, `Bar`,
    /// and `IconSet`. Returns `true` if any formula changed.
    pub fn rewrite_formulas(&mut self, mut rewrite: impl FnMut(&str) -> String) -> bool {
        let mut changed = false;
        let mut apply = |text: &mut String| {
            if text.is_empty() {
                return;
            }
            let next = rewrite(text);
            if next != *text {
                *text = next;
                changed = true;
            }
        };
        match self {
            CfKind::Expr { formula, .. } => apply(formula),
            CfKind::CellIs { a, b, .. } => {
                apply(a);
                apply(b);
            }
            CfKind::Scale { points } => {
                for (cfvo, _) in points {
                    if cfvo.kind == CfvoKind::Formula {
                        apply(&mut cfvo.formula);
                    }
                }
            }
            CfKind::Bar { min, max, .. } => {
                if min.kind == CfvoKind::Formula {
                    apply(&mut min.formula);
                }
                if max.kind == CfvoKind::Formula {
                    apply(&mut max.formula);
                }
            }
            CfKind::IconSet { thresholds, .. } => {
                for cfvo in thresholds {
                    if cfvo.kind == CfvoKind::Formula {
                        apply(&mut cfvo.formula);
                    }
                }
            }
            CfKind::Text { .. }
            | CfKind::TextMatch { .. }
            | CfKind::TimePeriod { .. }
            | CfKind::Blanks { .. }
            | CfKind::Errors { .. }
            | CfKind::Dup { .. }
            | CfKind::Top { .. }
            | CfKind::Avg { .. } => {}
        }
        changed
    }

    /// Visit every formula-bearing string with its stable slot index
    /// (`Expr`=0, `CellIs`=0/1, `Scale`=point idx, `Bar`=0/1, `IconSet`=threshold idx).
    pub fn visit_formulas(&self, mut visit: impl FnMut(usize, &str)) {
        match self {
            CfKind::Expr { formula, .. } => visit(0, formula),
            CfKind::CellIs { a, b, .. } => {
                visit(0, a);
                visit(1, b);
            }
            CfKind::Scale { points } => {
                for (k, (cfvo, _)) in points.iter().enumerate() {
                    if cfvo.kind == CfvoKind::Formula {
                        visit(k, &cfvo.formula);
                    }
                }
            }
            CfKind::Bar { min, max, .. } => {
                if min.kind == CfvoKind::Formula {
                    visit(0, &min.formula);
                }
                if max.kind == CfvoKind::Formula {
                    visit(1, &max.formula);
                }
            }
            CfKind::IconSet { thresholds, .. } => {
                for (k, cfvo) in thresholds.iter().enumerate() {
                    if cfvo.kind == CfvoKind::Formula {
                        visit(k, &cfvo.formula);
                    }
                }
            }
            CfKind::Text { .. }
            | CfKind::TextMatch { .. }
            | CfKind::TimePeriod { .. }
            | CfKind::Blanks { .. }
            | CfKind::Errors { .. }
            | CfKind::Dup { .. }
            | CfKind::Top { .. }
            | CfKind::Avg { .. } => {}
        }
    }

    /// 管理窗口里显示的一句话说明
    pub fn describe(&self) -> String {
        match self {
            CfKind::CellIs { op, a, b, .. } => {
                let name = op.label();
                if matches!(op, CfOp::Between | CfOp::NotBetween) {
                    format!("{name} {a} 和 {b}")
                } else {
                    format!("{name} {a}")
                }
            }
            CfKind::Text { contains, .. } => format!("文本包含\"{contains}\""),
            CfKind::TextMatch { op, text, .. } => format!("{}\"{text}\"", op.label()),
            CfKind::TimePeriod { period, .. } => format!("发生日期: {}", period.label()),
            CfKind::Blanks { blank, .. } => {
                if *blank { "空值".into() } else { "非空值".into() }
            }
            CfKind::Errors { error, .. } => {
                if *error { "错误值".into() } else { "无错误".into() }
            }
            CfKind::Dup { unique, .. } => {
                if *unique { "唯一值".into() } else { "重复值".into() }
            }
            CfKind::Top { top, n, percent, .. } => {
                let dir = if *top { "前" } else { "后" };
                if *percent {
                    format!("{dir} {n}%")
                } else {
                    format!("{dir} {n} 项")
                }
            }
            CfKind::Avg { above, .. } => {
                if *above { "高于平均值".into() } else { "低于平均值".into() }
            }
            CfKind::Expr { formula, .. } => format!("公式 {formula}"),
            CfKind::Scale { points } => format!("{}色阶", points.len()),
            CfKind::Bar { show_value, .. } => {
                if *show_value { "数据条".into() } else { "数据条(仅显示条)".into() }
            }
            CfKind::IconSet { set, reverse, show_value, .. } => {
                let mut s = format!("图标集 {set}");
                if *reverse { s.push_str("(反转)"); }
                if !*show_value { s.push_str("(仅图标)"); }
                s
            }
        }
    }
}

/// 从矩形列表中精确挖掉 `cut` 矩形，保留其余未重叠区域（最多拆成上下左右 4 块）。
pub fn subtract_rect(
    ranges: &[(u32, u32, u32, u32)],
    cut: (u32, u32, u32, u32),
) -> Vec<(u32, u32, u32, u32)> {
    let (cr1, cc1, cr2, cc2) = (
        cut.0.min(cut.2),
        cut.1.min(cut.3),
        cut.0.max(cut.2),
        cut.1.max(cut.3),
    );
    let mut out = Vec::with_capacity(ranges.len());
    for &(r1, c1, r2, c2) in ranges {
        if r2 < cr1 || r1 > cr2 || c2 < cc1 || c1 > cc2 {
            out.push((r1, c1, r2, c2));
            continue;
        }
        let ir1 = r1.max(cr1);
        let ir2 = r2.min(cr2);
        let ic1 = c1.max(cc1);
        let ic2 = c2.min(cc2);
        // 上方完整条
        if r1 < ir1 {
            out.push((r1, c1, ir1 - 1, c2));
        }
        // 下方完整条
        if r2 > ir2 {
            out.push((ir2 + 1, c1, r2, c2));
        }
        // 中间左侧条
        if c1 < ic1 {
            out.push((ir1, c1, ir2, ic1 - 1));
        }
        // 中间右侧条
        if c2 > ic2 {
            out.push((ir1, ic2 + 1, ir2, c2));
        }
    }
    out
}

/// 图标集按「形状 + 级数」归类，渲染时据此画
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconStyle {
    Arrows,
    ArrowsGray,
    TrafficLights,
    Rating,
    Flags,
    Symbols,
    Signs,
    Quarters,
    RedToBlack,
    Boxes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IconMark {
    /// Block and rule that supplied the visible icon in this sheet.
    pub rule: (usize, usize),
    pub style: IconStyle,
    pub levels: u8,
    /// 0 = 最低档
    pub idx: u8,
    /// false 时仅显示图标、隐藏单元格文本（对应 OOXML iconSet showValue="0"）
    pub show_value: bool,
}

impl IconMark {
    /// 把 iconSet 名字拆成 (样式, 级数)
    pub fn from_set(name: &str) -> Option<(IconStyle, u8)> {
        let n = name.trim();
        let levels = n.chars().next()?.to_digit(10)? as u8;
        let rest = &n[1..];
        let style = if rest.starts_with("ArrowsGray") {
            IconStyle::ArrowsGray
        } else if rest.starts_with("Arrows") {
            IconStyle::Arrows
        } else if rest.starts_with("TrafficLights") {
            IconStyle::TrafficLights
        } else if rest.starts_with("Rating") {
            IconStyle::Rating
        } else if rest.starts_with("Flags") {
            IconStyle::Flags
        } else if rest.starts_with("Signs") {
            IconStyle::Signs
        } else if rest.starts_with("Symbols") {
            IconStyle::Symbols
        } else if rest.starts_with("Quarters") {
            IconStyle::Quarters
        } else if rest.starts_with("RedToBlack") {
            IconStyle::RedToBlack
        } else {
            IconStyle::Boxes
        };
        Some((style, levels.max(2)))
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CfRule {
    pub kind: CfKind,
    pub stop: bool,
    /// Excel 的 priority：越小越先求值；0 表示未指定（保存时补号）
    pub priority: u32,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CfBlock {
    pub ranges: Vec<(u32, u32, u32, u32)>,
    pub rules: Vec<CfRule>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pivot: bool,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CfSheet {
    pub blocks: Vec<CfBlock>,
    pub dxfs: Vec<Dxf>,
    /// 表里存在 x14 扩展条件格式（数据条/图标集扩展）；本实现不建模，保存会丢，
    /// 界面上必须显示「不能无损编辑」的警告。
    pub unknown_ext: bool,
    /// 差异格式里含未建模的边框方向（对角/内部/起止边）；保存会丢，必须提示。
    pub dxf_unsupported: bool,
}

/// 渲染叠加：条件格式作用在基础样式之上
#[derive(Clone, Debug, Default)]
pub struct Overlay {
    pub fill: Option<[u8; 3]>,
    pub color: Option<[u8; 3]>,
    pub bold: bool,
    pub italic: bool,
    /// 条件格式里指定的字体名（dxf 的 <font>）
    pub font: Option<std::sync::Arc<str>>,
    /// 数据条：比例 0..1 与颜色（保持向后兼容）
    pub bar: Option<(f32, [u8; 3])>,
    /// 增强数据条：支持正负双向、零轴与隐藏数值
    pub bar_ext: Option<BarOverlay>,
    /// 图标集
    pub icon: Option<IconMark>,
    /// 条件格式带来的差异边框（填充/字体之外的第四个维度）
    pub border: Option<DxfBorder>,
}

impl Overlay {
    pub fn is_empty(&self) -> bool {
        self.fill.is_none()
            && self.color.is_none()
            && !self.bold
            && !self.italic
            && self.font.is_none()
            && self.bar.is_none()
            && self.bar_ext.is_none()
            && self.icon.is_none()
            && self.border.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SliceSummary {
    min: f64,
    max: f64,
    sum: f64,
    count: usize,
}

impl SliceSummary {
    fn from_slice(slice: &PageSlice) -> Self {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum = 0.0;
        let mut count = 0usize;
        let end = slice.end.min(slice.cells.len());
        if slice.start < end {
            match slice.cells.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    if let Some(vals) = ns.contiguous_slice(slice.start, end) {
                        for &v in vals {
                            if v.is_finite() {
                                min = min.min(v);
                                max = max.max(v);
                                sum += v;
                                count += 1;
                            }
                        }
                    } else {
                        ns.for_each_occupied_in(slice.start, end, |_, v| {
                            if v.is_finite() {
                                min = min.min(v);
                                max = max.max(v);
                                sum += v;
                                count += 1;
                            }
                        });
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    if !vs.is_dict_text() {
                        vs.for_each_occupied_in(slice.start, end, |_, val| {
                            if let Value::Number(v) = *val
                                && v.is_finite()
                            {
                                min = min.min(v);
                                max = max.max(v);
                                sum += v;
                                count += 1;
                            }
                        });
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    cs.for_each_view_in(slice.start, end, |_, view| {
                        if let Some(v) = view.as_f64()
                            && v.is_finite()
                        {
                            min = min.min(v);
                            max = max.max(v);
                            sum += v;
                            count += 1;
                        }
                    });
                }
            }
        }
        Self { min, max, sum, count }
    }
}

#[inline]
fn canonical_num_bits(n: f64) -> Option<u64> {
    if !n.is_finite() {
        None
    } else if n == 0.0 {
        Some(0u64)
    } else {
        Some(n.to_bits())
    }
}

/// 重复值/唯一值规则的文本规范化键（与 Excel/WPS 一致，不区分大小写；
/// 纯 ASCII 小写/数字/汉字零分配，短 ASCII 混合大小写走栈缓冲零堆分配）。
#[inline]
fn with_dup_text_key<R>(s: &str, f: impl FnOnce(&str) -> R) -> R {
    if s.is_ascii() {
        if !s.bytes().any(|b| b.is_ascii_uppercase()) {
            return f(s);
        }
        if s.len() <= 128 {
            let mut buf = [0u8; 128];
            for (dst, &b) in buf[..s.len()].iter_mut().zip(s.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            if let Ok(lower) = std::str::from_utf8(&buf[..s.len()]) {
                return f(lower);
            }
        }
        let owned = s.to_ascii_lowercase();
        return f(&owned);
    }
    if s.chars().all(|c| !c.is_uppercase() && c.to_lowercase().eq(std::iter::once(c))) {
        return f(s);
    }
    let owned = s.to_lowercase();
    f(&owned)
}

#[derive(Clone, Debug, Default)]
struct DupSliceCounts {
    nums: Vec<(u64, usize)>,
    texts: Vec<(std::sync::Arc<str>, usize)>,
}

fn dup_slice_counts(slice: &PageSlice) -> std::sync::Arc<DupSliceCounts> {
    let end = slice.end.min(slice.cells.len());
    if slice.start >= end {
        return std::sync::Arc::new(DupSliceCounts::default());
    }
    let hi = end - 1;
    let start_w = slice.start / 64;
    let end_w = hi / 64;
    let mut num_map: crate::sort_filter::FxHashMap<u64, usize> = Default::default();
    let mut text_map: crate::sort_filter::FxHashMap<std::sync::Arc<str>, usize> = Default::default();
    let mut record = |v: &Value| {
        if let Value::Number(n) = v
            && let Some(bits) = canonical_num_bits(*n)
        {
            *num_map.entry(bits).or_insert(0) += 1;
            return;
        }
        v.with_display_str(|s| {
            if !s.is_empty() {
                with_dup_text_key(s, |k| {
                    if let Some(cnt) = text_map.get_mut(k) {
                        *cnt += 1;
                    } else {
                        text_map.insert(std::sync::Arc::from(k), 1);
                    }
                });
            }
        });
    };
    match slice.cells.as_ref() {
        crate::store::ColSlab::Numbers(ns) => {
            ns.for_each_occupied_in(slice.start, end, |_, n| {
                if let Some(nb) = canonical_num_bits(n) {
                    *num_map.entry(nb).or_insert(0) += 1;
                } else if let Some(cnt) = text_map.get_mut("#num!") {
                    *cnt += 1;
                } else {
                    text_map.insert(std::sync::Arc::from("#num!"), 1);
                }
            });
        }
        crate::store::ColSlab::Values(vs) => {
            if let Some((codes, dict)) = vs.dict_text() {
                let mut code_counts = [0u16; crate::store::DICT_TEXT_TABLE_LEN];
                for &code in &codes[slice.start..end] {
                    code_counts[code as usize] += 1;
                }
                for (code, &cnt) in code_counts.iter().enumerate().take(dict.len()).skip(1) {
                    if cnt > 0
                        && let Value::Text(s) = &dict[code]
                        && !s.is_empty()
                    {
                        with_dup_text_key(s.as_ref(), |k| {
                            if let Some(cur) = text_map.get_mut(k) {
                                *cur += cnt as usize;
                            } else {
                                text_map.insert(std::sync::Arc::from(k), cnt as usize);
                            }
                        });
                    }
                }
            } else {
                for w in start_w..=end_w {
                    let mut bits = vs.present[w];
                    if w == start_w {
                        bits &= !0u64 << (slice.start % 64);
                    }
                    if w == end_w && (hi % 64) < 63 {
                        bits &= (1u64 << ((hi % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(v) = vs.get_val(w * 64 + tz) {
                            record(v);
                        }
                    }
                }
            }
        }
        crate::store::ColSlab::Mixed(cs) => {
            let pm = cs.row_mask();
            for w in start_w..=end_w {
                let mut bits = pm[w];
                if w == start_w {
                    bits &= !0u64 << (slice.start % 64);
                }
                if w == end_w && (hi % 64) < 63 {
                    bits &= (1u64 << ((hi % 64) + 1)) - 1;
                }
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if let Some(cell) = cs.get_cell(w * 64 + tz) {
                        record(&cell.value);
                    }
                }
            }
        }
    }
    std::sync::Arc::new(DupSliceCounts {
        nums: num_map.into_iter().collect(),
        texts: text_map.into_iter().collect(),
    })
}

#[inline]
fn slice_cache_key(slice: &PageSlice) -> SliceCacheKey {
    (
        std::sync::Arc::as_ptr(&slice.cells) as usize,
        slice.page,
        slice.col,
        slice.start,
        slice.end,
    )
}

fn percentile_inc_quickselect(vals: &mut [f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    if vals.len() == 1 {
        return vals[0];
    }
    let p = p.clamp(0.0, 1.0);
    let k = (vals.len() - 1) as f64 * p;
    let lo = k.floor() as usize;
    let hi = k.ceil() as usize;
    let (_, pivot_lo, right) = vals.select_nth_unstable_by(lo, |a, b| a.total_cmp(b));
    let v_lo = *pivot_lo;
    if lo == hi {
        v_lo
    } else {
        let v_hi = right
            .iter()
            .copied()
            .min_by(|a, b| a.total_cmp(b))
            .unwrap_or(v_lo);
        v_lo + (v_hi - v_lo) * (k - lo as f64)
    }
}

type SliceCacheKey = (usize, u32, u32, usize, usize);

/// 每个色阶/数据条块的取值范围（按需计算并缓存，支持按 256 行页切片增量归并）
#[derive(Clone, Debug, Default)]
pub struct CfStats {
    cached_sheet_id: u64,
    cached_cell_version: Option<crate::store::CellVersion>,
    inputs: Option<Vec<BlockInputs>>,
    slice_cache: HashMap<SliceCacheKey, SliceSummary>,
    dup_slice_cache: HashMap<SliceCacheKey, std::sync::Arc<DupSliceCounts>>,
    /// block 序号 → (min, max)
    pub ranges: HashMap<usize, (f64, f64)>,
    /// 平均/计数用于 avg、top 规则
    pub averages: HashMap<usize, f64>,
    pub counts: HashMap<usize, usize>,
    /// 每个块的数值升序（百分位规则小表时保留；按块包 `Arc` 避免后台刷新向 UI 线程深拷贝）
    pub sorted: HashMap<usize, std::sync::Arc<Vec<f64>>>,
    /// 大表百分位规则通过 `select_nth_unstable_by` `O(N)` 预计算的精确分位值 `(block_idx, pct_bits) -> val`
    pub percentiles: HashMap<(usize, u64), f64>,
    /// 前/后 N 项规则通过 `select_nth_unstable_by` 预计算的精确阈值 `(block_idx, rule_idx) -> threshold`
    pub top_thresholds: HashMap<(usize, usize), f64>,
    /// 重复值/唯一值规则预聚合频次表（block 序号 → 小写规范化非数值显示文本 → 频次），按块包 `Arc` 实现 O(1) 跨线程快照与指针短路比对
    pub dup_counts: HashMap<usize, std::sync::Arc<HashMap<String, usize>>>,
    /// 重复值/唯一值规则预聚合规范化数值频次表（block 序号 → canonical `f64` bits → 频次），按块包 `Arc` 避免 50 万项 UI 线程拷贝/析构
    pub(crate) dup_num_counts: HashMap<usize, std::sync::Arc<crate::sort_filter::FxHashMap<u64, usize>>>,
    /// 块级预求值的 `CfvoKind::Formula` 阈值 `(block_idx, rule_idx, slot) -> (formula, resolved)`，
    /// 仅在 `(sheet.identity, sheet.cell_version())` 匹配 `formula_cfvos_version` 时生效。
    formula_cfvos_version: Option<(u64, crate::store::CellVersion)>,
    pub(crate) formula_cfvos: HashMap<(usize, usize, u16), (Box<str>, Option<f64>)>,
    /// 单调递增的可见统计版本号（由后台 Worker 确认视觉统计变更后递增，UI 线程可 O(1) 判等跳过 50 万项 `visual_eq` 扫描）
    visual_rev: u64,
}

impl CfStats {
    /// 查询某个条件格式块内规范化数值的频次（`-0.0` 与 `+0.0` 归一）。
    pub fn dup_num_count(&self, block: usize, n: f64) -> usize {
        canonical_num_bits(n)
            .and_then(|bits| self.dup_num_counts.get(&block)?.get(&bits).copied())
            .unwrap_or(0)
    }

    /// 查询某个条件格式块内非数值文本（不区分大小写）的频次。
    pub fn dup_text_count(&self, block: usize, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        with_dup_text_key(text, |k| {
            self.dup_counts
                .get(&block)
                .and_then(|m| m.get(k))
                .copied()
                .unwrap_or(0)
        })
    }

    /// 块级预求值所有非易失、位置无关的 `CfvoKind::Formula` 阈值（每个规则块仅求值 1 次），
    /// 避免在渲染每个可见单元格时重复执行 `eval_val(f, 0, 0)`。
    pub fn precompute_formula_cfvos<FV>(&mut self, cf: &CfSheet, sheet: &Sheet, eval_val: FV)
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        if let Some((formula_cfvos, version)) =
            compute_formula_cfvos_cancellable(cf, sheet, eval_val, None)
        {
            self.formula_cfvos = formula_cfvos;
            self.formula_cfvos_version = version;
        }
    }

    /// 清除块级预求值的 `CfvoKind::Formula` 缓存。
    pub fn clear_formula_cfvos(&mut self) {
        self.formula_cfvos.clear();
        self.formula_cfvos_version = None;
    }

    /// 返回当前可见统计版本号（0 表示未标记/初始态）。
    #[inline]
    pub fn visual_rev(&self) -> u64 {
        self.visual_rev
    }

    /// 递增全局单调的可见统计版本号（供后台统计线程确认输出变化后标记）。
    #[inline]
    pub fn bump_visual_rev(&mut self) {
        static NEXT_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.visual_rev = NEXT_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 仅克隆渲染查询所需的统计输出（重型 `dup_counts`/`dup_num_counts`/`sorted` 以 O(1) `Arc::clone` 共享，
    /// 不拷贝仅供后台增量计算使用的 `inputs`/`slice_cache`/`dup_slice_cache`）。
    pub fn clone_for_render(&self) -> Self {
        Self {
            cached_sheet_id: self.cached_sheet_id,
            cached_cell_version: self.cached_cell_version.clone(),
            inputs: None,
            slice_cache: HashMap::new(),
            dup_slice_cache: HashMap::new(),
            ranges: self.ranges.clone(),
            averages: self.averages.clone(),
            counts: self.counts.clone(),
            sorted: self.sorted.clone(),
            percentiles: self.percentiles.clone(),
            top_thresholds: self.top_thresholds.clone(),
            dup_counts: self.dup_counts.clone(),
            dup_num_counts: self.dup_num_counts.clone(),
            formula_cfvos_version: self.formula_cfvos_version.clone(),
            formula_cfvos: self.formula_cfvos.clone(),
            visual_rev: self.visual_rev,
        }
    }

    /// 判断本统计快照是否持有大体积哈希表/切片缓存（替换或清理时应交给后台释放，避免阻塞 UI 线程）。
    #[inline]
    pub fn is_heavy(&self) -> bool {
        let dup_entries: usize = self.dup_counts.values().map(|m| m.len()).sum::<usize>()
            + self.dup_num_counts.values().map(|m| m.len()).sum::<usize>();
        let sorted_entries: usize = self.sorted.values().map(|v| v.len()).sum();
        dup_entries > 4_096
            || sorted_entries > 4_096
            || self.slice_cache.len() > 256
            || self.dup_slice_cache.len() > 256
    }

    /// 比较两个条件格式统计快照的可见统计输出是否完全一致（忽略内部增量切片缓存；`Arc::ptr_eq` O(1) 短路）。
    pub fn visual_eq(&self, other: &Self) -> bool {
        fn arc_map_eq<V: PartialEq>(
            a: &HashMap<usize, std::sync::Arc<V>>,
            b: &HashMap<usize, std::sync::Arc<V>>,
        ) -> bool {
            a.len() == b.len()
                && a.iter().all(|(k, va)| {
                    b.get(k)
                        .is_some_and(|vb| std::sync::Arc::ptr_eq(va, vb) || va == vb)
                })
        }
        self.ranges == other.ranges
            && self.averages == other.averages
            && self.counts == other.counts
            && arc_map_eq(&self.sorted, &other.sorted)
            && self.percentiles == other.percentiles
            && self.top_thresholds == other.top_thresholds
            && arc_map_eq(&self.dup_counts, &other.dup_counts)
            && arc_map_eq(&self.dup_num_counts, &other.dup_num_counts)
            && self.formula_cfvos == other.formula_cfvos
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PageSlice {
    pub page: u32,
    pub col: u32,
    pub start: usize,
    pub end: usize,
    pub cells: std::sync::Arc<crate::store::ColSlab>,
}

impl PartialEq for PageSlice {
    fn eq(&self, other: &Self) -> bool {
        (self.page, self.col, self.start, self.end) == (other.page, other.col, other.start, other.end)
            && (std::sync::Arc::ptr_eq(&self.cells, &other.cells)
                || self.cells.slice_eq(self.start, self.end, &other.cells, other.start, other.end))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct BlockInputs {
    numeric: bool,
    percentile_bits: Vec<u64>,
    top_specs: Vec<(usize, bool, u32, bool)>,
    duplicates: bool,
    ranges: Vec<((u32, u32, u32, u32), Vec<PageSlice>)>,
}

#[inline]
fn top_rank_k(len: usize, n: u32, percent: bool) -> usize {
    if percent {
        ((len as f64) * (n as f64) / 100.0).ceil().max(1.0) as usize
    } else {
        (n as usize).max(1)
    }
    .min(len)
}

fn requirements(block: &CfBlock) -> (bool, Vec<u64>, Vec<(usize, bool, u32, bool)>, bool) {
    let mut numeric = false;
    let mut percentile_bits = Vec::new();
    let mut top_specs = Vec::new();
    let mut duplicates = false;
    for (ri, rule) in block.rules.iter().enumerate() {
        match &rule.kind {
            CfKind::Top { top, n, percent, .. } => {
                numeric = true;
                top_specs.push((ri, *top, *n, *percent));
            }
            CfKind::Avg { .. } => numeric = true,
            CfKind::Scale { points } => {
                numeric = true;
                for (t, _) in points {
                    if t.kind == CfvoKind::Percentile {
                        percentile_bits.push(t.val.to_bits());
                    }
                }
            }
            CfKind::IconSet { thresholds, .. } => {
                numeric = true;
                for t in thresholds {
                    if t.kind == CfvoKind::Percentile {
                        percentile_bits.push(t.val.to_bits());
                    }
                }
            }
            CfKind::Bar { min, max, .. } => {
                numeric = true;
                if min.kind == CfvoKind::Percentile {
                    percentile_bits.push(min.val.to_bits());
                }
                if max.kind == CfvoKind::Percentile {
                    percentile_bits.push(max.val.to_bits());
                }
            }
            CfKind::Dup { .. } => duplicates = true,
            _ => {}
        }
    }
    percentile_bits.sort_unstable();
    percentile_bits.dedup();
    (numeric, percentile_bits, top_specs, duplicates)
}

fn ranges_pairwise_disjoint(ranges: &[(u32, u32, u32, u32)]) -> bool {
    if ranges.len() <= 1 {
        return true;
    }
    for i in 0..ranges.len() {
        let (ar1, ac1, ar2, ac2) = ranges[i];
        for &(br1, bc1, br2, bc2) in &ranges[i + 1..] {
            if ar1 <= br2 && br1 <= ar2 && ac1 <= bc2 && bc1 <= ac2 {
                return false;
            }
        }
    }
    true
}

/// Zero-allocation check whether `block`'s statistical requirements and ranges match `prev`.
fn block_inputs_match_def(block: &CfBlock, prev: &BlockInputs) -> bool {
    let mut numeric = false;
    let mut duplicates = false;
    let mut pct_idx = 0usize;
    let mut top_idx = 0usize;
    for (ri, rule) in block.rules.iter().enumerate() {
        match &rule.kind {
            CfKind::Top { top, n, percent, .. } => {
                numeric = true;
                if prev.top_specs.get(top_idx) != Some(&(ri, *top, *n, *percent)) {
                    return false;
                }
                top_idx += 1;
            }
            CfKind::Avg { .. } => numeric = true,
            CfKind::Scale { points } => {
                numeric = true;
                for (t, _) in points {
                    if t.kind == CfvoKind::Percentile {
                        let bits = t.val.to_bits();
                        if !prev.percentile_bits.contains(&bits) {
                            return false;
                        }
                        pct_idx += 1;
                    }
                }
            }
            CfKind::Bar { min, max, .. } => {
                numeric = true;
                for t in [min, max] {
                    if t.kind == CfvoKind::Percentile {
                        let bits = t.val.to_bits();
                        if !prev.percentile_bits.contains(&bits) {
                            return false;
                        }
                        pct_idx += 1;
                    }
                }
            }
            CfKind::IconSet { thresholds, .. } => {
                numeric = true;
                for t in thresholds {
                    if t.kind == CfvoKind::Percentile {
                        let bits = t.val.to_bits();
                        if !prev.percentile_bits.contains(&bits) {
                            return false;
                        }
                        pct_idx += 1;
                    }
                }
            }
            CfKind::Dup { .. } => duplicates = true,
            _ => {}
        }
    }
    if prev.numeric != numeric
        || prev.duplicates != duplicates
        || prev.top_specs.len() != top_idx
        || (pct_idx == 0 && !prev.percentile_bits.is_empty())
    {
        return false;
    }
    if pct_idx > 0 {
        let (_, pct_bits, _, _) = requirements(block);
        if prev.percentile_bits != pct_bits {
            return false;
        }
    }
    if numeric || duplicates {
        prev.ranges.len() == block.ranges.len()
            && prev
                .ranges
                .iter()
                .zip(block.ranges.iter())
                .all(|((pr, _), br)| pr == br)
    } else {
        prev.ranges.is_empty()
    }
}

#[inline]
fn is_cancelled(cancel: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

fn compute_formula_cfvos_cancellable<FV>(
    cf: &CfSheet,
    sheet: &Sheet,
    mut eval_val: FV,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<(
    HashMap<(usize, usize, u16), (Box<str>, Option<f64>)>,
    Option<(u64, crate::store::CellVersion)>,
)>
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    let mut out: HashMap<(usize, usize, u16), (Box<str>, Option<f64>)> = HashMap::new();
    let mut any = false;
    let mut eval_slot = |bi: usize, ri: usize, slot: u16, cfvo: &Cfvo| -> bool {
        if is_cancelled(cancel) {
            return false;
        }
        if cfvo.kind != CfvoKind::Formula {
            return true;
        }
        let f = cfvo.formula.trim().strip_prefix('=').unwrap_or(cfvo.formula.trim()).trim();
        if f.is_empty() || f.parse::<f64>().is_ok() || parse_a1(f).is_some() {
            return true;
        }
        if !cfvo_formula_is_block_cacheable(f) {
            return true;
        }
        let Some(val) = eval_val(f, 0, 0) else {
            return !is_cancelled(cancel);
        };
        if is_cancelled(cancel) {
            return false;
        }
        let resolved = match val {
            Value::Number(n) if n.is_finite() => Some(n),
            _ => None,
        };
        out.insert((bi, ri, slot), (f.into(), resolved));
        any = true;
        true
    };
    for (bi, block) in cf.blocks.iter().enumerate() {
        if is_cancelled(cancel) {
            return None;
        }
        for (ri, rule) in block.rules.iter().enumerate() {
            match &rule.kind {
                CfKind::Scale { points } => {
                    for (slot, (c, _)) in points.iter().enumerate() {
                        if !eval_slot(bi, ri, slot as u16, c) {
                            return None;
                        }
                    }
                }
                CfKind::IconSet { thresholds, .. } => {
                    for (slot, c) in thresholds.iter().enumerate().skip(1) {
                        if !eval_slot(bi, ri, slot as u16, c) {
                            return None;
                        }
                    }
                }
                CfKind::Bar { min, max, .. } => {
                    if !eval_slot(bi, ri, 0, min) || !eval_slot(bi, ri, 1, max) {
                        return None;
                    }
                }
                _ => {}
            }
        }
    }
    let version = any.then(|| (sheet.identity, sheet.cell_version().clone()));
    Some((out, version))
}

enum PlannedDup {
    Clear,
    Replace(
        std::sync::Arc<HashMap<String, usize>>,
        std::sync::Arc<crate::sort_filter::FxHashMap<u64, usize>>,
    ),
    Delta {
        removed: Vec<(SliceCacheKey, usize)>,
        added: Vec<(SliceCacheKey, std::sync::Arc<DupSliceCounts>)>,
    },
}

enum PlannedBlockAction {
    Reuse,
    ClearOnly,
    ClearEmpty {
        needs_num: bool,
        needs_dup: bool,
    },
    Replace {
        range: Option<(f64, f64)>,
        avg: Option<f64>,
        count: Option<usize>,
        sorted: Option<std::sync::Arc<Vec<f64>>>,
        percentiles: Vec<(u64, f64)>,
        top_thresholds: Vec<(usize, f64)>,
        dup: PlannedDup,
    },
}

struct PlannedStats {
    reset_all: bool,
    blocks: Vec<(usize, PlannedBlockAction)>,
    next_slice_cache: HashMap<SliceCacheKey, SliceSummary>,
    next_dup_slice_cache: HashMap<SliceCacheKey, std::sync::Arc<DupSliceCounts>>,
}

enum PreparedRefresh {
    Unchanged,
    InputsMatchedOnly,
    Planned {
        inputs: Vec<BlockInputs>,
        plan: PlannedStats,
    },
}

fn prepare_refresh_stats(
    sheet: &Sheet,
    into: &CfStats,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<PreparedRefresh> {
    if is_cancelled(cancel) {
        return None;
    }
    if into.cached_sheet_id == sheet.identity
        && into.cached_cell_version.as_ref() == Some(sheet.cell_version())
        && let Some(prev) = into.inputs.as_ref()
        && prev.len() == sheet.cf.blocks.len()
        && prev
            .iter()
            .zip(sheet.cf.blocks.iter())
            .all(|(p, block)| block_inputs_match_def(block, p))
    {
        return Some(PreparedRefresh::Unchanged);
    }
    let mut inputs = Vec::with_capacity(sheet.cf.blocks.len());
    for block in &sheet.cf.blocks {
        if is_cancelled(cancel) {
            return None;
        }
        let (numeric, percentile_bits, top_specs, duplicates) = requirements(block);
        let mut ranges = Vec::new();
        if numeric || duplicates {
            ranges.reserve(block.ranges.len());
            for &rect in &block.ranges {
                if is_cancelled(cancel) {
                    return None;
                }
                ranges.push((rect, sheet.cf_pages(rect)));
            }
        }
        inputs.push(BlockInputs {
            numeric,
            percentile_bits,
            top_specs,
            duplicates,
            ranges,
        });
    }
    if into.inputs.as_ref() == Some(&inputs) {
        return Some(PreparedRefresh::InputsMatchedOnly);
    }
    // `into.inputs` stays alive while `plan_stats_with_slices` builds `next_*_slice_cache`,
    // preventing ABA reuse of `Arc::as_ptr` keys and keeping `into` completely untouched on cancel.
    let plan = plan_stats_with_slices(
        &sheet.cf,
        sheet,
        into.inputs.as_deref(),
        Some(&inputs),
        into,
        cancel,
    )?;
    Some(PreparedRefresh::Planned { inputs, plan })
}

fn commit_prepared_refresh(sheet: &Sheet, into: &mut CfStats, prepared: PreparedRefresh) -> bool {
    match prepared {
        PreparedRefresh::Unchanged => false,
        PreparedRefresh::InputsMatchedOnly => {
            into.cached_sheet_id = sheet.identity;
            into.cached_cell_version = Some(sheet.cell_version().clone());
            false
        }
        PreparedRefresh::Planned { inputs, plan } => {
            commit_planned_stats(into, plan);
            into.inputs = Some(inputs);
            into.cached_sheet_id = sheet.identity;
            into.cached_cell_version = Some(sheet.cell_version().clone());
            true
        }
    }
}

/// Compare only the stored pages touched by statistical rules. Unchanged blocks and unchanged
/// 256-row `PageSlice`s reuse their cached numeric/duplicate summaries in `O(1)`.
pub fn refresh_stats(sheet: &Sheet, into: &mut CfStats) -> bool {
    let prepared = prepare_refresh_stats(sheet, into, None).expect("uncancelled refresh");
    commit_prepared_refresh(sheet, into, prepared)
}

/// Cooperative-cancellation variant of [`refresh_stats`]. Returns `None` if `cancel` is set
/// before completion, leaving `into` completely unmutated.
pub fn refresh_stats_cancellable(
    sheet: &Sheet,
    into: &mut CfStats,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<bool> {
    let prepared = prepare_refresh_stats(sheet, into, Some(cancel))?;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    Some(commit_prepared_refresh(sheet, into, prepared))
}

pub fn compute_stats(cf: &CfSheet, sheet: &Sheet, into: &mut CfStats) {
    into.cached_sheet_id = 0;
    into.cached_cell_version = None;
    into.inputs = None;
    into.slice_cache.clear();
    into.dup_slice_cache.clear();
    into.clear_formula_cfvos();
    let plan =
        plan_stats_with_slices(cf, sheet, None, None, into, None).expect("uncancelled compute");
    commit_planned_stats(into, plan);
}

/// 刷新统计并同步按块预求值 `CfvoKind::Formula`（每个规则块仅求值 1 次）。
pub fn refresh_stats_with_eval<FV>(sheet: &Sheet, into: &mut CfStats, eval_val: FV) -> bool
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    refresh_stats_with_eval_opts(sheet, into, eval_val, false)
}

/// 同 `refresh_stats_with_eval`，`force_formula_cfvos = true` 时即使本表 `cell_version()` 未变化
/// （如跨工作表或命名区域变更）也强制重新求值 `formula_cfvos`，避免缓存长期过期。
pub fn refresh_stats_with_eval_opts<FV>(
    sheet: &Sheet,
    into: &mut CfStats,
    eval_val: FV,
    force_formula_cfvos: bool,
) -> bool
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    refresh_stats_with_eval_opts_impl(sheet, into, eval_val, force_formula_cfvos, None)
        .expect("uncancelled refresh")
}

/// Cooperative-cancellation variant of [`refresh_stats_with_eval_opts`]. Returns `None` if
/// `cancel` is triggered at any point during range scanning or formula-threshold evaluation,
/// leaving `into` (both statistical aggregates and `formula_cfvos`) completely unmutated.
pub fn refresh_stats_with_eval_opts_cancellable<FV>(
    sheet: &Sheet,
    into: &mut CfStats,
    eval_val: FV,
    force_formula_cfvos: bool,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<bool>
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    refresh_stats_with_eval_opts_impl(sheet, into, eval_val, force_formula_cfvos, Some(cancel))
}

fn refresh_stats_with_eval_opts_impl<FV>(
    sheet: &Sheet,
    into: &mut CfStats,
    eval_val: FV,
    force_formula_cfvos: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<bool>
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    let prepared = prepare_refresh_stats(sheet, into, cancel)?;
    let stats_will_change = matches!(prepared, PreparedRefresh::Planned { .. });
    let has_formula_cfvo = sheet
        .cf
        .blocks
        .iter()
        .any(|b| b.rules.iter().any(|r| rule_has_formula_cfvo(&r.kind)));
    if !has_formula_cfvo {
        if is_cancelled(cancel) {
            return None;
        }
        let stats_changed = commit_prepared_refresh(sheet, into, prepared);
        let had = !into.formula_cfvos.is_empty();
        into.clear_formula_cfvos();
        return Some(stats_changed || had);
    }
    let version_matches = !force_formula_cfvos
        && into
            .formula_cfvos_version
            .as_ref()
            .is_some_and(|(id, ver)| *id == sheet.identity && ver == sheet.cell_version());
    let next_cfvos = if stats_will_change || !version_matches {
        Some(compute_formula_cfvos_cancellable(
            &sheet.cf, sheet, eval_val, cancel,
        )?)
    } else {
        None
    };
    if is_cancelled(cancel) {
        return None;
    }
    let stats_changed = commit_prepared_refresh(sheet, into, prepared);
    if let Some((formula_cfvos, version)) = next_cfvos {
        let cfvos_changed = into.formula_cfvos != formula_cfvos;
        into.formula_cfvos = formula_cfvos;
        into.formula_cfvos_version = version;
        return Some(stats_changed || cfvos_changed);
    }
    Some(false)
}

/// 全量计算统计并按块预求值 `CfvoKind::Formula`。
pub fn compute_stats_with_eval<FV>(cf: &CfSheet, sheet: &Sheet, into: &mut CfStats, eval_val: FV)
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    compute_stats(cf, sheet, into);
    into.precompute_formula_cfvos(cf, sheet, eval_val);
}

fn clear_block_stats(into: &mut CfStats, bi: usize) {
    into.ranges.remove(&bi);
    into.averages.remove(&bi);
    into.counts.remove(&bi);
    into.sorted.remove(&bi);
    into.percentiles.retain(|&(b, _), _| b != bi);
    into.top_thresholds.retain(|&(b, _), _| b != bi);
    into.dup_counts.remove(&bi);
    into.dup_num_counts.remove(&bi);
    into.formula_cfvos.retain(|&(b, _, _), _| b != bi);
}

fn plan_stats_with_slices(
    cf: &CfSheet,
    sheet: &Sheet,
    prev_inputs: Option<&[BlockInputs]>,
    precomputed: Option<&[BlockInputs]>,
    existing: &CfStats,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<PlannedStats> {
    if is_cancelled(cancel) {
        return None;
    }
    let can_reuse_blocks = prev_inputs.is_some_and(|prev| prev.len() == cf.blocks.len())
        && precomputed.is_some_and(|cur| cur.len() == cf.blocks.len());
    if cf.blocks.is_empty() {
        return Some(PlannedStats {
            reset_all: !can_reuse_blocks,
            blocks: Vec::new(),
            next_slice_cache: HashMap::new(),
            next_dup_slice_cache: HashMap::new(),
        });
    }
    let bounds = sheet.used_bounds();
    let mut next_slice_cache: HashMap<SliceCacheKey, SliceSummary> = HashMap::new();
    let mut next_dup_slice_cache: HashMap<SliceCacheKey, std::sync::Arc<DupSliceCounts>> =
        HashMap::new();
    let mut planned_blocks = Vec::with_capacity(cf.blocks.len());

    for (i, block) in cf.blocks.iter().enumerate() {
        if is_cancelled(cancel) {
            return None;
        }
        // Fast per-block reuse when block `i`'s rules and intersecting `PageSlice`s did not change!
        if can_reuse_blocks
            && let (Some(prev_bi), Some(cur_bi)) =
                (prev_inputs.and_then(|p| p.get(i)), precomputed.and_then(|c| c.get(i)))
            && prev_bi == cur_bi
        {
            let mut copied = 0usize;
            for (_, slices) in &cur_bi.ranges {
                for slice in slices {
                    copied += 1;
                    if (copied & 63) == 0 && is_cancelled(cancel) {
                        return None;
                    }
                    let key = slice_cache_key(slice);
                    if let Some(&sum) = existing.slice_cache.get(&key) {
                        next_slice_cache.insert(key, sum);
                    }
                    if let Some(dup_arc) = existing.dup_slice_cache.get(&key) {
                        next_dup_slice_cache.insert(key, dup_arc.clone());
                    }
                }
            }
            planned_blocks.push((i, PlannedBlockAction::Reuse));
            continue;
        }

        let (needs_num, percentile_bits, top_specs, needs_dup) = requirements(block);
        let needs_sort = !percentile_bits.is_empty();
        let needs_top = !top_specs.is_empty();
        if !needs_num && !needs_dup {
            planned_blocks.push((i, PlannedBlockAction::ClearOnly));
            continue;
        }
        let Some((ur1, uc1, ur2, uc2)) = bounds else {
            planned_blocks.push((
                i,
                PlannedBlockAction::ClearEmpty {
                    needs_num,
                    needs_dup,
                },
            ));
            continue;
        };
        let mut clamped: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(block.ranges.len());
        for &(r1, c1, r2, c2) in &block.ranges {
            let cr1 = r1.max(ur1);
            let cr2 = r2.min(ur2);
            let cc1 = c1.max(uc1);
            let cc2 = c2.min(uc2);
            if cr1 <= cr2 && cc1 <= cc2 {
                clamped.push((cr1, cc1, cr2, cc2));
            }
        }
        if clamped.is_empty() {
            planned_blocks.push((
                i,
                PlannedBlockAction::ClearEmpty {
                    needs_num,
                    needs_dup,
                },
            ));
            continue;
        }

        let disjoint = ranges_pairwise_disjoint(&block.ranges);
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum = 0.0;
        let mut n = 0usize;
        let mut vals: Vec<f64> = Vec::new();
        let mut planned_dup = PlannedDup::Clear;

        // 1. Disjoint `PageSlice` fast path for `CfKind::Dup` (incremental O(changed_256_rows) delta update!)
        let mut handled_dup_via_slices = false;
        if disjoint && needs_dup {
            handled_dup_via_slices = true;
            let local_slices: Vec<PageSlice>;
            let cur_slices_iter: Vec<&PageSlice> = if let Some(bi) = precomputed.and_then(|v| v.get(i)) {
                bi.ranges.iter().flat_map(|(_, s)| s.iter()).collect()
            } else {
                local_slices = clamped.iter().flat_map(|&r| sheet.cf_pages(r)).collect();
                local_slices.iter().collect()
            };

            let mut updated_via_delta = false;
            if can_reuse_blocks
                && let Some(prev_bi) = prev_inputs.and_then(|p| p.get(i))
                && prev_bi.duplicates
                && ranges_pairwise_disjoint(
                    &prev_bi.ranges.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
                )
                && existing.dup_counts.contains_key(&i)
                && existing.dup_num_counts.contains_key(&i)
            {
                let mut old_keys: crate::sort_filter::FxHashMap<SliceCacheKey, usize> =
                    Default::default();
                let mut steps = 0usize;
                for (_, s_list) in &prev_bi.ranges {
                    for s in s_list {
                        steps += 1;
                        if (steps & 63) == 0 && is_cancelled(cancel) {
                            return None;
                        }
                        *old_keys.entry(slice_cache_key(s)).or_insert(0) += 1;
                    }
                }
                let mut added: Vec<&PageSlice> = Vec::new();
                let mut kept_entries: Vec<(SliceCacheKey, std::sync::Arc<DupSliceCounts>)> =
                    Vec::new();
                for &s in &cur_slices_iter {
                    steps += 1;
                    if (steps & 63) == 0 && is_cancelled(cancel) {
                        return None;
                    }
                    let key = slice_cache_key(s);
                    if let Some(cnt) = old_keys.get_mut(&key)
                        && *cnt > 0
                    {
                        *cnt -= 1;
                        if let Some(cached) = existing.dup_slice_cache.get(&key) {
                            kept_entries.push((key, cached.clone()));
                        } else {
                            added.push(s);
                            *cnt += 1;
                        }
                    } else {
                        added.push(s);
                    }
                }
                let removed_keys: Vec<(SliceCacheKey, usize)> =
                    old_keys.into_iter().filter(|&(_, c)| c > 0).collect();
                let all_removed_cached = removed_keys
                    .iter()
                    .all(|(k, _)| existing.dup_slice_cache.contains_key(k));
                let delta_slices = removed_keys.len() + added.len();
                let delta_cancellable_ok = cancel.is_none() || delta_slices <= 64;
                if all_removed_cached
                    && delta_slices <= cur_slices_iter.len() / 2 + 2
                    && delta_cancellable_ok
                {
                    let mut added_entries = Vec::with_capacity(added.len());
                    for s in added {
                        if is_cancelled(cancel) {
                            return None;
                        }
                        let key = slice_cache_key(s);
                        let entries = existing
                            .dup_slice_cache
                            .get(&key)
                            .cloned()
                            .unwrap_or_else(|| dup_slice_counts(s));
                        next_dup_slice_cache.insert(key, entries.clone());
                        added_entries.push((key, entries));
                    }
                    for (key, cached) in kept_entries {
                        next_dup_slice_cache.insert(key, cached);
                    }
                    planned_dup = PlannedDup::Delta {
                        removed: removed_keys,
                        added: added_entries,
                    };
                    updated_via_delta = true;
                }
            }

            if !updated_via_delta {
                let mut dups: HashMap<String, usize> = HashMap::new();
                let mut dup_nums: crate::sort_filter::FxHashMap<u64, usize> = Default::default();
                for s in cur_slices_iter {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    let key = slice_cache_key(s);
                    let entries = existing
                        .dup_slice_cache
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| dup_slice_counts(s));
                    for &(bits, cnt) in &entries.nums {
                        *dup_nums.entry(bits).or_insert(0) += cnt;
                    }
                    for (text, cnt) in &entries.texts {
                        if let Some(cur_cnt) = dups.get_mut(text.as_ref()) {
                            *cur_cnt += *cnt;
                        } else {
                            dups.insert(text.to_string(), *cnt);
                        }
                    }
                    // Only incremental refresh retains the PageSlices. A raw
                    // address from a one-shot computation can be reused by a
                    // later edit and cannot identify a page on its own.
                    if precomputed.is_some() {
                        next_dup_slice_cache.insert(key, entries);
                    }
                }
                planned_dup =
                    PlannedDup::Replace(std::sync::Arc::new(dups), std::sync::Arc::new(dup_nums));
            }
        }

        // 2. Numeric & fallback multi-range evaluation
        if disjoint && needs_num && !needs_sort && !needs_top {
            let mut consume_slice = |slice: &PageSlice| -> bool {
                if is_cancelled(cancel) {
                    return false;
                }
                let key = slice_cache_key(slice);
                let summary = existing
                    .slice_cache
                    .get(&key)
                    .copied()
                    .unwrap_or_else(|| SliceSummary::from_slice(slice));
                if precomputed.is_some() {
                    next_slice_cache.insert(key, summary);
                }
                if summary.count > 0 {
                    min = min.min(summary.min);
                    max = max.max(summary.max);
                    sum += summary.sum;
                    n += summary.count;
                }
                true
            };
            if let Some(bi) = precomputed.and_then(|v| v.get(i)) {
                for (_, slices) in &bi.ranges {
                    for slice in slices {
                        if !consume_slice(slice) {
                            return None;
                        }
                    }
                }
            } else {
                for &rect in &clamped {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    for slice in sheet.cf_pages(rect) {
                        if !consume_slice(&slice) {
                            return None;
                        }
                    }
                }
            }
        } else if needs_num || (needs_dup && !handled_dup_via_slices) {
            let mut dups: HashMap<String, usize> = HashMap::new();
            let mut dup_nums: crate::sort_filter::FxHashMap<u64, usize> = Default::default();
            let collect_vals = needs_sort || needs_top;
            let want_dup = needs_dup && !handled_dup_via_slices;
            let mut visit = |cell: crate::store::CellView<'_>| {
                if needs_num
                    && let Some(v) = cell.as_f64()
                    && v.is_finite()
                {
                    min = min.min(v);
                    max = max.max(v);
                    sum += v;
                    n += 1;
                    if collect_vals {
                        vals.push(v);
                    }
                }
                if want_dup {
                    let val = cell.value();
                    if let Value::Number(v) = val.as_ref()
                        && let Some(bits) = canonical_num_bits(*v)
                    {
                        *dup_nums.entry(bits).or_insert(0) += 1;
                    } else {
                        val.with_display_str(|s| {
                            if !s.is_empty() {
                                with_dup_text_key(s, |k| {
                                    if let Some(c) = dups.get_mut(k) {
                                        *c += 1;
                                    } else {
                                        dups.insert(k.to_string(), 1);
                                    }
                                });
                            }
                        });
                    }
                }
            };
            let mut visited = 0usize;
            if ranges_pairwise_disjoint(&clamped) {
                for &rect in &clamped {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    for (_, cell) in sheet.iter_rect_views(rect) {
                        visited += 1;
                        if (visited & 255) == 0 && is_cancelled(cancel) {
                            return None;
                        }
                        visit(cell);
                    }
                }
            } else {
                for (ri, &rect) in clamped.iter().enumerate() {
                    if is_cancelled(cancel) {
                        return None;
                    }
                    for (cref, cell) in sheet.iter_rect_views(rect) {
                        visited += 1;
                        if (visited & 255) == 0 && is_cancelled(cancel) {
                            return None;
                        }
                        let already = clamped[..ri].iter().any(|&(r1, c1, r2, c2)| {
                            cref.row >= r1 && cref.row <= r2 && cref.col >= c1 && cref.col <= c2
                        });
                        if !already {
                            visit(cell);
                        }
                    }
                }
            }
            if want_dup {
                planned_dup =
                    PlannedDup::Replace(std::sync::Arc::new(dups), std::sync::Arc::new(dup_nums));
            }
        }

        let mut range = None;
        let mut avg = None;
        let mut count = None;
        let mut sorted = None;
        let mut percentiles = Vec::new();
        let mut top_thresholds = Vec::new();
        if needs_num {
            if n > 0 {
                range = Some((min, max));
                avg = Some(sum / n as f64);
            }
            count = Some(n);
            if !vals.is_empty() {
                if is_cancelled(cancel) {
                    return None;
                }
                if needs_sort && vals.len() <= 4_096 {
                    vals.sort_unstable_by(|a, b| a.total_cmp(b));
                    for &(ri, top, rank, percent) in &top_specs {
                        let k = top_rank_k(vals.len(), rank, percent);
                        let threshold = if top { vals[vals.len() - k] } else { vals[k - 1] };
                        top_thresholds.push((ri, threshold));
                    }
                    for &p_bits in &percentile_bits {
                        let pv = percentile_inc(&vals, f64::from_bits(p_bits) / 100.0);
                        percentiles.push((p_bits, pv));
                    }
                    sorted = Some(std::sync::Arc::new(vals));
                } else {
                    for &p_bits in &percentile_bits {
                        if is_cancelled(cancel) {
                            return None;
                        }
                        let pv =
                            percentile_inc_quickselect(&mut vals, f64::from_bits(p_bits) / 100.0);
                        percentiles.push((p_bits, pv));
                    }
                    for &(ri, top, rank, percent) in &top_specs {
                        if is_cancelled(cancel) {
                            return None;
                        }
                        let k = top_rank_k(vals.len(), rank, percent);
                        let idx = if top { vals.len() - k } else { k - 1 };
                        let (_, pivot, _) =
                            vals.select_nth_unstable_by(idx, |a, b| a.total_cmp(b));
                        top_thresholds.push((ri, *pivot));
                    }
                }
            }
        }
        planned_blocks.push((
            i,
            PlannedBlockAction::Replace {
                range,
                avg,
                count,
                sorted,
                percentiles,
                top_thresholds,
                dup: planned_dup,
            },
        ));
    }

    Some(PlannedStats {
        reset_all: !can_reuse_blocks,
        blocks: planned_blocks,
        next_slice_cache,
        next_dup_slice_cache,
    })
}

fn commit_planned_stats(into: &mut CfStats, plan: PlannedStats) {
    let old_dup_slice_cache = std::mem::replace(&mut into.dup_slice_cache, plan.next_dup_slice_cache);
    into.slice_cache = plan.next_slice_cache;
    if plan.reset_all {
        into.ranges.clear();
        into.averages.clear();
        into.counts.clear();
        into.sorted.clear();
        into.percentiles.clear();
        into.top_thresholds.clear();
        into.dup_counts.clear();
        into.dup_num_counts.clear();
        into.clear_formula_cfvos();
    }
    for (i, action) in plan.blocks {
        match action {
            PlannedBlockAction::Reuse => {}
            PlannedBlockAction::ClearOnly => clear_block_stats(into, i),
            PlannedBlockAction::ClearEmpty {
                needs_num,
                needs_dup,
            } => {
                clear_block_stats(into, i);
                if needs_num {
                    into.counts.insert(i, 0);
                }
                if needs_dup {
                    into.dup_counts.insert(i, std::sync::Arc::new(HashMap::new()));
                    into.dup_num_counts
                        .insert(i, std::sync::Arc::new(Default::default()));
                }
            }
            PlannedBlockAction::Replace {
                range,
                avg,
                count,
                sorted,
                percentiles,
                top_thresholds,
                dup,
            } => {
                if !plan.reset_all {
                    into.ranges.remove(&i);
                    into.averages.remove(&i);
                    into.counts.remove(&i);
                    into.sorted.remove(&i);
                    into.percentiles.retain(|&(b, _), _| b != i);
                    into.top_thresholds.retain(|&(b, _), _| b != i);
                }
                match dup {
                    PlannedDup::Clear => {
                        if !plan.reset_all {
                            into.dup_counts.remove(&i);
                            into.dup_num_counts.remove(&i);
                        }
                    }
                    PlannedDup::Replace(dups, dup_nums) => {
                        into.dup_counts.insert(i, dups);
                        into.dup_num_counts.insert(i, dup_nums);
                    }
                    PlannedDup::Delta { removed, added } => {
                        let dups = std::sync::Arc::make_mut(into.dup_counts.get_mut(&i).unwrap());
                        let dup_nums =
                            std::sync::Arc::make_mut(into.dup_num_counts.get_mut(&i).unwrap());
                        for (old_k, mult) in removed {
                            if let Some(entries) = old_dup_slice_cache.get(&old_k) {
                                for &(bits, cnt) in &entries.nums {
                                    let sub = cnt * mult;
                                    if let Some(cur_cnt) = dup_nums.get_mut(&bits) {
                                        if *cur_cnt <= sub {
                                            dup_nums.remove(&bits);
                                        } else {
                                            *cur_cnt -= sub;
                                        }
                                    }
                                }
                                for (text, cnt) in &entries.texts {
                                    let sub = cnt * mult;
                                    if let Some(cur_cnt) = dups.get_mut(text.as_ref()) {
                                        if *cur_cnt <= sub {
                                            dups.remove(text.as_ref());
                                        } else {
                                            *cur_cnt -= sub;
                                        }
                                    }
                                }
                            }
                        }
                        for (_, entries) in added {
                            for &(bits, cnt) in &entries.nums {
                                *dup_nums.entry(bits).or_insert(0) += cnt;
                            }
                            for (text, cnt) in &entries.texts {
                                if let Some(cur_cnt) = dups.get_mut(text.as_ref()) {
                                    *cur_cnt += *cnt;
                                } else {
                                    dups.insert(text.to_string(), *cnt);
                                }
                            }
                        }
                    }
                }
                if let Some(r) = range {
                    into.ranges.insert(i, r);
                }
                if let Some(a) = avg {
                    into.averages.insert(i, a);
                }
                if let Some(c) = count {
                    into.counts.insert(i, c);
                }
                if let Some(s) = sorted {
                    into.sorted.insert(i, s);
                }
                for (p_bits, pv) in percentiles {
                    into.percentiles.insert((i, p_bits), pv);
                }
                for (ri, threshold) in top_thresholds {
                    into.top_thresholds.insert((i, ri), threshold);
                }
            }
        }
    }
    drop(old_dup_slice_cache);
}

/// 判断某格是否落在块范围内
fn in_block(block: &CfBlock, r: u32, c: u32) -> bool {
    block
        .ranges
        .iter()
        .any(|(r1, c1, r2, c2)| r >= *r1 && r <= *r2 && c >= *c1 && c <= *c2)
}

#[derive(Clone, Copy)]
enum LitVal<'a> {
    Number(f64),
    Text(&'a str),
}

/// 零分配解析公式里的比较值：数字、带引号文本或 `DATE(y,m,d)`（自动剥离可选前导 `=`）。
fn parse_lit_ref(s: &str) -> Option<LitVal<'_>> {
    let s = s.trim();
    let s = s.strip_prefix('=').map(str::trim).unwrap_or(s);
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        return Some(LitVal::Text(inner));
    }
    if let Some(inner) = s.strip_prefix("DATE(").and_then(|x| x.strip_suffix(')')) {
        let mut parts = inner.split(',');
        let y = parts.next()?.trim().parse::<i32>().ok()?;
        let m = parts.next()?.trim().parse::<u32>().ok()?;
        let d = parts.next()?.trim().parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        return crate::formula::date_to_serial_pub(y, m, d).map(LitVal::Number);
    }
    s.parse::<f64>().ok().map(LitVal::Number)
}

/// 解析 CellIs 的单格/公式参数：字面量优先；否则支持直接单元格引用（如 `$B$1`/`B1` 按相对偏移平移）或外部公式求值器。
fn resolve_cell_is_arg<FV>(
    expr_str: &str,
    sheet: &Sheet,
    dr: u32,
    dc: u32,
    eval_val: &mut FV,
) -> Option<Value>
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    if let Some(lit) = parse_lit_ref(expr_str) {
        return Some(match lit {
            LitVal::Number(n) => Value::Number(n),
            LitVal::Text(t) => Value::Text(t.into()),
        });
    }
    let clean = expr_str.trim().strip_prefix('=').unwrap_or(expr_str.trim()).trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(v) = eval_val(clean, dr, dc) {
        if !matches!(v, Value::Empty | Value::Error(_)) {
            return Some(v);
        }
    }
    // 轻量回退：当调用方未提供完整公式引擎时，仍直接解析单格引用（含相对平移）
    let shifted = shift_formula(clean, dr, dc);
    if let Some((rr, cc)) = parse_a1(&shifted) {
        let v = sheet.value(rr, cc);
        if !matches!(v, Value::Empty) {
            return Some(v);
        }
    }
    None
}

fn rule_has_formula_cfvo(kind: &CfKind) -> bool {
    match kind {
        CfKind::Scale { points } => points.iter().any(|(c, _)| c.kind == CfvoKind::Formula),
        CfKind::IconSet { thresholds, .. } => {
            thresholds.iter().any(|c| c.kind == CfvoKind::Formula)
        }
        CfKind::Bar { min, max, .. } => {
            min.kind == CfvoKind::Formula || max.kind == CfvoKind::Formula
        }
        _ => false,
    }
}

/// Returns `true` ONLY when a `CfvoKind::Formula` expression depends exclusively on cells
/// on the current sheet and calls no volatile, position-dependent, or workbook-level functions,
/// so caching its resolved value keyed by `(sheet.identity, sheet.cell_version())` is 100% sound.
fn cfvo_formula_is_block_cacheable(f: &str) -> bool {
    let bytes = f.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            in_str = !in_str;
            i += 1;
            continue;
        }
        if in_str {
            i += 1;
            continue;
        }
        // Reject cross-sheet refs (`!`, `'`), external/structured refs (`[`, `]`), and non-ASCII
        // identifiers (e.g. Unicode defined names or sheet names) outside string literals.
        if !b.is_ascii() || matches!(b, b'!' | b'\'' | b'[' | b']') {
            return false;
        }
        // Skip numeric literals including decimals and scientific notation (e.g. `1e-5`, `1.5E+2`)
        // so `e`/`E` is never mistaken for an identifier.
        if b.is_ascii_digit()
            || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                let mut j = i + 1;
                if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    i = j;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            continue;
        }
        // Skip absolute row-range endpoints like `$1:$10`.
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        if b == b'$' || b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            if b == b'$' {
                i += 1;
            }
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'.'
                    || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &f[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                if ident.starts_with('$') {
                    return false;
                }
                let func_name = if ident.len() > 6 && ident[..6].eq_ignore_ascii_case("_xlfn.") {
                    &ident[6..]
                } else {
                    ident
                };
                if func_name.eq_ignore_ascii_case("RAND")
                    || func_name.eq_ignore_ascii_case("RANDBETWEEN")
                    || func_name.eq_ignore_ascii_case("RANDARRAY")
                    || func_name.eq_ignore_ascii_case("NOW")
                    || func_name.eq_ignore_ascii_case("TODAY")
                    || func_name.eq_ignore_ascii_case("INDIRECT")
                    || func_name.eq_ignore_ascii_case("OFFSET")
                    || func_name.eq_ignore_ascii_case("INFO")
                    || func_name.eq_ignore_ascii_case("CELL")
                    || func_name.eq_ignore_ascii_case("ROW")
                    || func_name.eq_ignore_ascii_case("COLUMN")
                    || func_name.eq_ignore_ascii_case("SHEET")
                    || func_name.eq_ignore_ascii_case("SHEETS")
                    || func_name.eq_ignore_ascii_case("SUBTOTAL")
                    || func_name.eq_ignore_ascii_case("AGGREGATE")
                    || func_name.eq_ignore_ascii_case("GETPIVOTDATA")
                {
                    return false;
                }
            } else {
                // Non-function identifier: allow only TRUE/FALSE, valid A1 cell refs,
                // or whole-column range refs adjacent to `:` (e.g. `A:A`, `$A:$B`).
                // Conservatively rejects all workbook/sheet defined names.
                let is_bool = ident.eq_ignore_ascii_case("TRUE")
                    || ident.eq_ignore_ascii_case("FALSE");
                let is_a1 = parse_a1(ident).is_some();
                let is_col_range = ((i < bytes.len() && bytes[i] == b':')
                    || (start > 0 && bytes[start - 1] == b':'))
                    && parse_col_only(ident).is_some();
                if !is_bool && !is_a1 && !is_col_range {
                    return false;
                }
            }
            continue;
        }
        i += 1;
    }
    !in_str
}

#[allow(clippy::too_many_arguments)]
fn resolve_cfvo_with_eval<FV>(
    cfvo: &Cfvo,
    bi: usize,
    ri: usize,
    slot: u16,
    min: f64,
    max: f64,
    sorted: &[f64],
    stats: &CfStats,
    sheet: &Sheet,
    eval_val: &mut FV,
) -> f64
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    match cfvo.kind {
        CfvoKind::Percentile => stats
            .percentiles
            .get(&(bi, cfvo.val.to_bits()))
            .copied()
            .unwrap_or_else(|| cfvo.resolve(min, max, sorted)),
        CfvoKind::Formula => {
            let f = cfvo.formula.trim().strip_prefix('=').unwrap_or(cfvo.formula.trim()).trim();
            if let Ok(n) = f.parse::<f64>() {
                return n;
            }
            if let Some((rr, cc)) = parse_a1(f) {
                if let Some(cv) = sheet.get_view(rr, cc) {
                    let v = cv.value();
                    if let Value::Number(n) = v.as_ref()
                        && n.is_finite()
                    {
                        return *n;
                    }
                }
            }
            if let Some((sid, ver)) = stats.formula_cfvos_version.as_ref()
                && *sid == sheet.identity
                && ver == sheet.cell_version()
                && let Some((cached_f, cached_val)) = stats.formula_cfvos.get(&(bi, ri, slot))
                && cached_f.as_ref() == f
            {
                return cached_val.unwrap_or_else(|| cfvo.resolve(min, max, sorted));
            }
            if let Some(Value::Number(n)) = eval_val(f, 0, 0)
                && n.is_finite()
            {
                return n;
            }
            cfvo.resolve(min, max, sorted)
        }
        _ => cfvo.resolve(min, max, sorted),
    }
}

fn text_matches_op(op: TextOp, hay: &str, needle: &str) -> bool {
    let matched = if hay.is_ascii() && needle.is_ascii() {
        let hb = hay.as_bytes();
        let nb = needle.as_bytes();
        match op {
            TextOp::Contains | TextOp::NotContains => {
                if nb.is_empty() {
                    true
                } else if hb.len() < nb.len() {
                    false
                } else {
                    let b0 = nb[0].to_ascii_lowercase();
                    (0..=hb.len() - nb.len()).any(|idx| {
                        hb[idx].to_ascii_lowercase() == b0
                            && hb[idx..idx + nb.len()].eq_ignore_ascii_case(nb)
                    })
                }
            }
            TextOp::BeginsWith => {
                hb.len() >= nb.len() && hb[..nb.len()].eq_ignore_ascii_case(nb)
            }
            TextOp::EndsWith => {
                hb.len() >= nb.len() && hb[hb.len() - nb.len()..].eq_ignore_ascii_case(nb)
            }
        }
    } else {
        let hl = hay.to_lowercase();
        let nl = needle.to_lowercase();
        match op {
            TextOp::Contains | TextOp::NotContains => hl.contains(&nl),
            TextOp::BeginsWith => hl.starts_with(&nl),
            TextOp::EndsWith => hl.ends_with(&nl),
        }
    };
    if op == TextOp::NotContains { !matched } else { matched }
}

fn test_op_val(op: CfOp, v: &Value, a: &Value, b: Option<&Value>) -> bool {
    let cmp = |lhs: &Value, rhs: &Value| -> Option<std::cmp::Ordering> {
        match (lhs, rhs) {
            (Value::Number(x), Value::Number(y)) => x.partial_cmp(y),
            (Value::Text(x), Value::Text(y)) => Some(cmp_text_ci(x, y)),
            (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
            _ => None,
        }
    };
    match op {
        CfOp::Less => matches!(cmp(v, a), Some(std::cmp::Ordering::Less)),
        CfOp::LessEq => matches!(cmp(v, a), Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)),
        CfOp::Equal => matches!(cmp(v, a), Some(std::cmp::Ordering::Equal)),
        CfOp::NotEqual => matches!(cmp(v, a), Some(o) if o != std::cmp::Ordering::Equal),
        CfOp::GreaterEq => matches!(cmp(v, a), Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)),
        CfOp::Greater => matches!(cmp(v, a), Some(std::cmp::Ordering::Greater)),
        CfOp::Between => {
            let Some(b) = b else { return false };
            matches!(cmp(v, a), Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal))
                && matches!(cmp(v, b), Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal))
        }
        CfOp::NotBetween => {
            let Some(b) = b else { return false };
            !(matches!(cmp(v, a), Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal))
                && matches!(cmp(v, b), Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)))
        }
    }
}

#[inline]
fn cmp_text_ci(x: &str, y: &str) -> std::cmp::Ordering {
    if x.is_ascii() && y.is_ascii() {
        x.bytes()
            .map(|b| b.to_ascii_lowercase())
            .cmp(y.bytes().map(|b| b.to_ascii_lowercase()))
    } else {
        x.to_lowercase().cmp(&y.to_lowercase())
    }
}

#[inline]
fn cmp_value_lit(v: &Value, lit: LitVal<'_>) -> Option<std::cmp::Ordering> {
    match (v, lit) {
        (Value::Number(x), LitVal::Number(y)) => x.partial_cmp(&y),
        (Value::Text(x), LitVal::Text(y)) => Some(cmp_text_ci(x, y)),
        _ => None,
    }
}

#[inline]
fn test_op_lit(op: CfOp, v: &Value, a: LitVal<'_>, b: Option<LitVal<'_>>) -> bool {
    match op {
        CfOp::Less => matches!(cmp_value_lit(v, a), Some(std::cmp::Ordering::Less)),
        CfOp::LessEq => matches!(
            cmp_value_lit(v, a),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ),
        CfOp::Equal => match (v, a) {
            (Value::Number(x), LitVal::Number(y)) => {
                x.partial_cmp(&y) == Some(std::cmp::Ordering::Equal)
            }
            (Value::Text(x), LitVal::Text(y)) => {
                if x.is_ascii() && y.is_ascii() {
                    x.eq_ignore_ascii_case(y)
                } else {
                    x.to_lowercase() == y.to_lowercase()
                }
            }
            _ => false,
        },
        CfOp::NotEqual => match (v, a) {
            (Value::Number(x), LitVal::Number(y)) => {
                matches!(x.partial_cmp(&y), Some(o) if o != std::cmp::Ordering::Equal)
            }
            (Value::Text(x), LitVal::Text(y)) => {
                if x.is_ascii() && y.is_ascii() {
                    !x.eq_ignore_ascii_case(y)
                } else {
                    x.to_lowercase() != y.to_lowercase()
                }
            }
            _ => false,
        },
        CfOp::GreaterEq => matches!(
            cmp_value_lit(v, a),
            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
        ),
        CfOp::Greater => matches!(cmp_value_lit(v, a), Some(std::cmp::Ordering::Greater)),
        CfOp::Between => {
            let Some(b) = b else { return false };
            matches!(
                cmp_value_lit(v, a),
                Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            ) && matches!(
                cmp_value_lit(v, b),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            )
        }
        CfOp::NotBetween => {
            let Some(b) = b else { return false };
            !(matches!(
                cmp_value_lit(v, a),
                Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
            ) && matches!(
                cmp_value_lit(v, b),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            ))
        }
    }
}

fn lerp_color(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t).round() as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t).round() as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t).round() as u8,
    ]
}

/// 计算某格的条件格式叠加。
/// `expr` 是公式规则的求值器：传入公式原文与当前格坐标，返回是否命中。
pub fn overlay_at<F>(cf: &CfSheet, stats: &CfStats, sheet: &Sheet, r: u32, c: u32, expr: F) -> Overlay
where
    F: FnMut(&str, u32, u32) -> bool,
{
    RowRules::new(cf, r).overlay_at(stats, sheet, c, expr)
}

/// 带完整公式值求值器的条件格式叠加（统一供 Expr、CellIs 引用/公式 与 CfvoKind::Formula 共用，避免双闭包可变借用冲突）。
pub fn overlay_at_with_eval<FV>(
    cf: &CfSheet,
    stats: &CfStats,
    sheet: &Sheet,
    r: u32,
    c: u32,
    eval_val: FV,
) -> Overlay
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    overlay_at_with_eval_in(cf, stats, sheet, r, c, eval_val, crate::model::DateSystem::D1900)
}

/// 同 `overlay_at_with_eval`，显式指定工作簿日期系统（1900 / 1904）以正确求值 `TimePeriod` 规则。
pub fn overlay_at_with_eval_in<FV>(
    cf: &CfSheet,
    stats: &CfStats,
    sheet: &Sheet,
    r: u32,
    c: u32,
    eval_val: FV,
    date_system: crate::model::DateSystem,
) -> Overlay
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    RowRules::new(cf, r).overlay_at_with_eval_on_day_in(stats, sheet, c, eval_val, None, date_system)
}

/// 同 `overlay_at_with_eval`，额外允许注入 `today_serial` 以便日期规则单元测试可完全确定性复现。
pub fn overlay_at_with_eval_on_day<FV>(
    cf: &CfSheet,
    stats: &CfStats,
    sheet: &Sheet,
    r: u32,
    c: u32,
    eval_val: FV,
    today_serial: i64,
) -> Overlay
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    overlay_at_with_eval_on_day_in(
        cf,
        stats,
        sheet,
        r,
        c,
        eval_val,
        today_serial,
        crate::model::DateSystem::D1900,
    )
}

/// 同 `overlay_at_with_eval_on_day`，显式指定工作簿日期系统（1900 / 1904）。
pub fn overlay_at_with_eval_on_day_in<FV>(
    cf: &CfSheet,
    stats: &CfStats,
    sheet: &Sheet,
    r: u32,
    c: u32,
    eval_val: FV,
    today_serial: i64,
    date_system: crate::model::DateSystem,
) -> Overlay
where
    FV: FnMut(&str, u32, u32) -> Option<Value>,
{
    RowRules::new(cf, r).overlay_at_with_eval_on_day_in(
        stats,
        sheet,
        c,
        eval_val,
        Some(today_serial),
        date_system,
    )
}

type RowRuleEntry = (u32, usize, usize, u32, u32); // (priority, bi, ri, c_min, c_max)

enum RowOrder {
    Shared(std::sync::Arc<[RowRuleEntry]>),
    Owned(Vec<RowRuleEntry>),
}

impl RowOrder {
    #[inline]
    fn as_slice(&self) -> &[RowRuleEntry] {
        match self {
            Self::Shared(s) => s,
            Self::Owned(v) => v,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

#[inline]
fn block_col_bounds(block: &CfBlock) -> (u32, u32) {
    let mut c_min = u32::MAX;
    let mut c_max = 0u32;
    for &(_, c1, _, c2) in &block.ranges {
        c_min = c_min.min(c1);
        c_max = c_max.max(c2);
    }
    (c_min, c_max)
}

/// Sparse row interval lookup for all ranges in the active rule definitions.
#[derive(Default)]
pub struct RuleIndex {
    ranges: Vec<(u32, u32, usize)>,
    ends: Vec<u32>,
    col_bounds: Vec<(u32, u32)>,
    segments: Vec<(u32, u32, std::sync::Arc<[RowRuleEntry]>)>,
    use_segments: bool,
}

impl RuleIndex {
    pub fn new(cf: &CfSheet) -> Self {
        let col_bounds: Vec<(u32, u32)> = cf.blocks.iter().map(block_col_bounds).collect();
        let mut ranges: Vec<_> = cf
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(i, b)| {
                b.ranges
                    .iter()
                    .filter_map(move |&(top, _, bottom, _)| (top <= bottom).then_some((top, bottom, i)))
            })
            .collect();
        ranges.sort_unstable();
        let mut last = 0;
        let ends: Vec<u32> = ranges
            .iter()
            .map(|&(_, bottom, _)| {
                last = last.max(bottom);
                last
            })
            .collect();
        let mut endpoints: Vec<u64> = Vec::with_capacity(ranges.len() * 2);
        for &(top, bottom, _) in &ranges {
            endpoints.push(u64::from(top));
            endpoints.push(u64::from(bottom) + 1);
        }
        endpoints.sort_unstable();
        endpoints.dedup();
        let mut segments = Vec::new();
        let mut use_segments = endpoints.len() <= 2048;
        if use_segments && endpoints.len() >= 2 {
            let mut active_blocks: Vec<usize> = Vec::new();
            let mut total_entries = 0usize;
            for win in endpoints.windows(2) {
                let lo = win[0] as u32;
                let hi = (win[1] - 1) as u32;
                let start = ends.partition_point(|&end| end < lo);
                let end = ranges.partition_point(|&(top, _, _)| top <= lo);
                active_blocks.clear();
                for &(_, bottom, bi) in &ranges[start..end] {
                    if bottom >= lo {
                        active_blocks.push(bi);
                    }
                }
                if active_blocks.is_empty() {
                    continue;
                }
                active_blocks.sort_unstable();
                active_blocks.dedup();
                let mut order: Vec<RowRuleEntry> = Vec::new();
                for &bi in &active_blocks {
                    let (c_min, c_max) = col_bounds[bi];
                    for (ri, rule) in cf.blocks[bi].rules.iter().enumerate() {
                        order.push((rule.priority, bi, ri, c_min, c_max));
                    }
                }
                if !order.is_empty() {
                    total_entries += order.len();
                    if total_entries > 65_536 {
                        segments.clear();
                        use_segments = false;
                        break;
                    }
                    order.sort_unstable_by_key(|&(p, bi, ri, _, _)| (p, bi, ri));
                    segments.push((lo, hi, std::sync::Arc::from(order)));
                }
            }
        }
        Self {
            ranges,
            ends,
            col_bounds,
            segments,
            use_segments,
        }
    }

    pub fn row<'a>(&self, cf: &'a CfSheet, row: u32) -> RowRules<'a> {
        if self.use_segments {
            let idx = self.segments.partition_point(|&(lo, _, _)| lo <= row);
            if idx > 0 {
                let (_, hi, ref entries) = self.segments[idx - 1];
                if hi >= row {
                    return RowRules {
                        cf,
                        row,
                        order: RowOrder::Shared(std::sync::Arc::clone(entries)),
                    };
                }
            }
            return RowRules {
                cf,
                row,
                order: RowOrder::Owned(Vec::new()),
            };
        }
        let start = self.ends.partition_point(|&end| end < row);
        let end = self.ranges.partition_point(|&(top, _, _)| top <= row);
        let mut blocks: Vec<_> = self.ranges[start..end]
            .iter()
            .filter_map(|&(_, bottom, i)| (bottom >= row).then_some(i))
            .collect();
        blocks.sort_unstable();
        blocks.dedup(); // two ranges of a block can intersect the same row
        let mut order: Vec<RowRuleEntry> = blocks
            .into_iter()
            .flat_map(|bi| {
                let (c_min, c_max) = self.col_bounds[bi];
                cf.blocks[bi]
                    .rules
                    .iter()
                    .enumerate()
                    .map(move |(ri, rule)| (rule.priority, bi, ri, c_min, c_max))
            })
            .collect();
        order.sort_unstable_by_key(|&(p, bi, ri, _, _)| (p, bi, ri));
        RowRules {
            cf,
            row,
            order: RowOrder::Owned(order),
        }
    }
}

/// Visible cells on the same row share rule priority and the set of candidate blocks.
pub struct RowRules<'a> {
    cf: &'a CfSheet,
    pub row: u32,
    order: RowOrder,
}

impl<'a> RowRules<'a> {
    pub fn new(cf: &'a CfSheet, row: u32) -> Self {
        let mut order = Vec::new();
        for (bi, block) in cf.blocks.iter().enumerate() {
            if block.ranges.iter().any(|&(r1, _, r2, _)| r1 <= row && row <= r2) {
                let (c_min, c_max) = block_col_bounds(block);
                order.extend(
                    block
                        .rules
                        .iter()
                        .enumerate()
                        .map(|(ri, rule)| (rule.priority, bi, ri, c_min, c_max)),
                );
            }
        }
        order.sort_unstable_by_key(|&(p, bi, ri, _, _)| (p, bi, ri));
        Self {
            cf,
            row,
            order: RowOrder::Owned(order),
        }
    }

    pub fn overlay_at<F>(&self, stats: &CfStats, sheet: &Sheet, c: u32, mut expr: F) -> Overlay
    where
        F: FnMut(&str, u32, u32) -> bool,
    {
        self.overlay_at_with_eval_on_day(
            stats,
            sheet,
            c,
            move |f, dr, dc| Some(Value::Bool(expr(f, dr, dc))),
            None,
        )
    }

    pub fn overlay_at_with_eval<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_in(stats, sheet, c, eval_val, crate::model::DateSystem::D1900)
    }

    pub fn overlay_at_with_eval_in<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
        date_system: crate::model::DateSystem,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_on_day_opts(stats, sheet, c, eval_val, None, true, date_system)
    }

    /// 同 `overlay_at_with_eval`，但允许关闭缺失统计时的 `CfKind::Dup` 同步全表暴力扫描回退
    /// （后台 `CfStatsWorker` 计算中或大统计区域时置 `allow_dup_fallback = false`，防止 UI 线程卡死）。
    pub fn overlay_at_with_eval_gated<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
        allow_dup_fallback: bool,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_gated_in(
            stats,
            sheet,
            c,
            eval_val,
            allow_dup_fallback,
            crate::model::DateSystem::D1900,
        )
    }

    /// 同 `overlay_at_with_eval_gated`，显式指定工作簿日期系统（1900 / 1904）。
    pub fn overlay_at_with_eval_gated_in<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
        allow_dup_fallback: bool,
        date_system: crate::model::DateSystem,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_on_day_opts(
            stats,
            sheet,
            c,
            eval_val,
            None,
            allow_dup_fallback,
            date_system,
        )
    }

    pub fn overlay_at_with_eval_on_day<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
        today_override: Option<i64>,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_on_day_in(
            stats,
            sheet,
            c,
            eval_val,
            today_override,
            crate::model::DateSystem::D1900,
        )
    }

    pub fn overlay_at_with_eval_on_day_in<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        eval_val: FV,
        today_override: Option<i64>,
        date_system: crate::model::DateSystem,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        self.overlay_at_with_eval_on_day_opts(
            stats,
            sheet,
            c,
            eval_val,
            today_override,
            true,
            date_system,
        )
    }

    fn overlay_at_with_eval_on_day_opts<FV>(
        &self,
        stats: &CfStats,
        sheet: &Sheet,
        c: u32,
        mut eval_val: FV,
        today_override: Option<i64>,
        allow_dup_fallback: bool,
        date_system: crate::model::DateSystem,
    ) -> Overlay
    where
        FV: FnMut(&str, u32, u32) -> Option<Value>,
    {
        let cf = self.cf;
        let r = self.row;
        let mut out = Overlay::default();
        if self.order.is_empty() { return out; }
        let raw_cow = sheet.value_ref(r, c);
        let raw = raw_cow.as_ref();
        let mut cached_today: Option<i64> = today_override;
        for &(_, bi, ri, c_min, c_max) in self.order.as_slice() {
            if c < c_min || c > c_max { continue; }
            let block = &cf.blocks[bi];
            if !in_block(block, r, c) { continue; }
            let rule = &block.rules[ri];
            let (ar, ac) = block
                .ranges
                .first()
                .map(|(r1, c1, _, _)| (*r1, *c1))
                .unwrap_or((0, 0));
            let dr = r.saturating_sub(ar);
            let dc = c.saturating_sub(ac);
            // In a multi-area sqref a later area can lie above or left of the anchor.
            // The cached evaluator accepts forward shifts; apply any backward component first.
            let backward = |formula: &str| {
                (r < ar || c < ac).then(|| crate::refs::translate(formula,
                    -i64::from(ar.saturating_sub(r)), -i64::from(ac.saturating_sub(c)), &sheet.name))
            };
            let mut hit = false;
            match &rule.kind {
                CfKind::CellIs { op, a, b, dxf } => {
                    if matches!(raw, Value::Empty) {
                        continue;
                    }
                    let shifted_a = backward(a);
                    let shifted_b = backward(b);
                    let a = shifted_a.as_deref().unwrap_or(a);
                    let b = shifted_b.as_deref().unwrap_or(b);
                    // 零分配快路径：字面量直接比较；含单元格引用/公式时回退至完整值求值
                    if let Some(av) = parse_lit_ref(a) {
                        if matches!(op, CfOp::Between | CfOp::NotBetween) {
                            if let Some(bv) = parse_lit_ref(b) {
                                if test_op_lit(*op, raw, av, Some(bv)) {
                                    apply_dxf(cf, *dxf, &mut out);
                                    hit = true;
                                }
                            } else if let Some(bv_val) = resolve_cell_is_arg(b, sheet, dr, dc, &mut eval_val) {
                                let av_val = match av {
                                    LitVal::Number(n) => Value::Number(n),
                                    LitVal::Text(t) => Value::Text(t.into()),
                                };
                                if test_op_val(*op, raw, &av_val, Some(&bv_val)) {
                                    apply_dxf(cf, *dxf, &mut out);
                                    hit = true;
                                }
                            }
                        } else if test_op_lit(*op, raw, av, None) {
                            apply_dxf(cf, *dxf, &mut out);
                            hit = true;
                        }
                    } else if let Some(av_val) = resolve_cell_is_arg(a, sheet, dr, dc, &mut eval_val) {
                        let bv_val = if matches!(op, CfOp::Between | CfOp::NotBetween) {
                            let Some(v) = resolve_cell_is_arg(b, sheet, dr, dc, &mut eval_val) else {
                                continue;
                            };
                            Some(v)
                        } else {
                            None
                        };
                        if test_op_val(*op, raw, &av_val, bv_val.as_ref()) {
                            apply_dxf(cf, *dxf, &mut out);
                            hit = true;
                        }
                    }
                }
                CfKind::Text { contains, dxf } => {
                    if let Value::Text(t) = raw {
                        if text_matches_op(TextOp::Contains, t, contains) {
                            apply_dxf(cf, *dxf, &mut out);
                            hit = true;
                        }
                    }
                }
                CfKind::TextMatch { op, text, dxf } => {
                    let matched = match raw {
                        Value::Text(t) => text_matches_op(*op, t, text),
                        Value::Empty => *op == TextOp::NotContains && !text.is_empty(),
                        _ => raw.with_display_str(|s| text_matches_op(*op, s, text)),
                    };
                    if matched {
                        apply_dxf(cf, *dxf, &mut out);
                        hit = true;
                    }
                }
                CfKind::TimePeriod { period, dxf } => {
                    if let Value::Number(v) = raw {
                        let today = *cached_today
                            .get_or_insert_with(|| today_excel_serial_in(date_system));
                        if period.matches_serial_in(*v, today, date_system) {
                            apply_dxf(cf, *dxf, &mut out);
                            hit = true;
                        }
                    }
                }
                CfKind::Blanks { blank, dxf } => {
                    let is_blank = match raw {
                        Value::Empty => true,
                        Value::Text(s) => s.trim().is_empty(),
                        _ => false,
                    };
                    if is_blank == *blank {
                        apply_dxf(cf, *dxf, &mut out);
                        hit = true;
                    }
                }
                CfKind::Errors { error, dxf } => {
                    let is_err = matches!(raw, Value::Error(_));
                    if is_err == *error {
                        apply_dxf(cf, *dxf, &mut out);
                        hit = true;
                    }
                }
                CfKind::Dup { unique, dxf } => {
                    let has_stats = stats.dup_num_counts.contains_key(&bi)
                        || stats.dup_counts.contains_key(&bi);
                    let matched = if has_stats {
                        match raw {
                            Value::Empty => false,
                            Value::Number(v) if canonical_num_bits(*v).is_some() => {
                                let bits = canonical_num_bits(*v).unwrap();
                                let mut n = stats
                                    .dup_num_counts
                                    .get(&bi)
                                    .and_then(|m| m.get(&bits))
                                    .copied()
                                    .unwrap_or(0);
                                if let Some(text_dups) = stats.dup_counts.get(&bi)
                                    && !text_dups.is_empty()
                                {
                                    raw.with_display_str(|s| {
                                        with_dup_text_key(s, |k| {
                                            if let Some(&c) = text_dups.get(k) {
                                                n += c;
                                            }
                                        });
                                    });
                                }
                                if *unique { n == 1 } else { n > 1 }
                            }
                            _ => raw.with_display_str(|key| {
                                if key.is_empty() {
                                    return false;
                                }
                                let mut n = with_dup_text_key(key, |k| {
                                    stats
                                        .dup_counts
                                        .get(&bi)
                                        .and_then(|m| m.get(k))
                                        .copied()
                                        .unwrap_or(0)
                                });
                                if matches!(raw, Value::Text(_))
                                    && let Some(num_dups) = stats.dup_num_counts.get(&bi)
                                    && !num_dups.is_empty()
                                    && let Ok(nv) = key.trim().parse::<f64>()
                                    && let Some(bits) = canonical_num_bits(nv)
                                    && crate::model::with_formatted_number(nv, |fmt| {
                                        fmt.eq_ignore_ascii_case(key)
                                    })
                                {
                                    n += num_dups.get(&bits).copied().unwrap_or(0);
                                }
                                if *unique { n == 1 } else { n > 1 }
                            }),
                        }
                    } else if allow_dup_fallback {
                        raw.with_display_str(|key| {
                            if key.is_empty() {
                                return false;
                            }
                            with_dup_text_key(key, |norm_key| {
                                let mut cnt = 0usize;
                                for (ri_idx, &rect) in block.ranges.iter().enumerate() {
                                    for (cref, cell) in sheet.iter_rect_views(rect) {
                                        let dup_rect =
                                            block.ranges[..ri_idx].iter().any(|&(r1, c1, r2, c2)| {
                                                cref.row >= r1
                                                    && cref.row <= r2
                                                    && cref.col >= c1
                                                    && cref.col <= c2
                                            });
                                        if !dup_rect
                                            && cell.value().with_display_str(|s| {
                                                with_dup_text_key(s, |ns| ns == norm_key)
                                            })
                                        {
                                            cnt += 1;
                                        }
                                    }
                                }
                                if *unique { cnt == 1 } else { cnt > 1 }
                            })
                        })
                    } else {
                        false
                    };
                    if matched {
                        apply_dxf(cf, *dxf, &mut out);
                        hit = true;
                    }
                }
                CfKind::Top { top, n, percent, dxf } => {
                    if let Value::Number(v) = raw {
                        let threshold = stats.top_thresholds.get(&(bi, ri)).copied().or_else(|| {
                            let vals = stats.sorted.get(&bi)?;
                            if vals.is_empty() {
                                return None;
                            }
                            let k = top_rank_k(vals.len(), *n, *percent);
                            Some(if *top { vals[vals.len() - k] } else { vals[k - 1] })
                        });
                        if let Some(threshold) = threshold {
                            let ok = if *top { *v >= threshold } else { *v <= threshold };
                            if ok {
                                apply_dxf(cf, *dxf, &mut out);
                                hit = true;
                            }
                        }
                    }
                }
                CfKind::Avg { above, dxf } => {
                    if let (Value::Number(v), Some(avg)) = (&raw, stats.averages.get(&bi)) {
                        let ok = if *above { v > avg } else { v < avg };
                        if ok {
                            apply_dxf(cf, *dxf, &mut out);
                            hit = true;
                        }
                    }
                }
                CfKind::Expr { formula, dxf } => {
                    let shifted = backward(formula);
                    let truthy = match eval_val(shifted.as_deref().unwrap_or(formula), dr, dc) {
                        Some(Value::Bool(b)) => b,
                        Some(Value::Number(n)) => n != 0.0 && n.is_finite(),
                        _ => false,
                    };
                    if truthy {
                        apply_dxf(cf, *dxf, &mut out);
                        hit = true;
                    }
                }
                CfKind::Scale { points } => {
                    if let (Value::Number(v), Some((min, max))) = (&raw, stats.ranges.get(&bi)) {
                        let sorted = stats.sorted.get(&bi).map_or(&[][..], |v| v.as_slice());
                        if points.len() <= 8 {
                            let mut stack_abs = [(0.0f64, [0u8; 3]); 8];
                            for (slot, (dst, (t, col))) in
                                stack_abs.iter_mut().zip(points.iter()).enumerate()
                            {
                                let resolved = resolve_cfvo_with_eval(
                                    t,
                                    bi,
                                    ri,
                                    slot as u16,
                                    *min,
                                    *max,
                                    sorted,
                                    stats,
                                    sheet,
                                    &mut eval_val,
                                );
                                *dst = (resolved, *col);
                            }
                            if let Some(rgb) = scale_color(&stack_abs[..points.len()], *v)
                                && out.fill.is_none()
                            {
                                out.fill = Some(rgb);
                            }
                        } else {
                            let abs: Vec<(f64, [u8; 3])> = points
                                .iter()
                                .enumerate()
                                .map(|(slot, (t, col))| {
                                    let resolved = resolve_cfvo_with_eval(
                                        t,
                                        bi,
                                        ri,
                                        slot as u16,
                                        *min,
                                        *max,
                                        sorted,
                                        stats,
                                        sheet,
                                        &mut eval_val,
                                    );
                                    (resolved, *col)
                                })
                                .collect();
                            if let Some(rgb) = scale_color(&abs, *v)
                                && out.fill.is_none()
                            {
                                out.fill = Some(rgb);
                            }
                        }
                    }
                }
                CfKind::IconSet { set, reverse, thresholds, show_value } => {
                    if let (Value::Number(v), Some((min, max))) = (&raw, stats.ranges.get(&bi)) {
                        let (min, max) = (*min, *max);
                        if let Some((style, levels)) = IconMark::from_set(set) {
                            let sorted = stats.sorted.get(&bi).map_or(&[][..], |v| v.as_slice());
                            let mut idx = 0u8;
                            for (i, th) in thresholds.iter().enumerate().skip(1) {
                                let t = resolve_cfvo_with_eval(
                                    th,
                                    bi,
                                    ri,
                                    i as u16,
                                    min,
                                    max,
                                    sorted,
                                    stats,
                                    sheet,
                                    &mut eval_val,
                                );
                                if *v >= t {
                                    idx = i as u8;
                                } else {
                                    break;
                                }
                            }
                            let idx = if *reverse { levels.saturating_sub(1 + idx) } else { idx };
                            out.icon = Some(IconMark {
                                rule: (bi, ri),
                                style,
                                levels,
                                idx: idx.min(levels.saturating_sub(1)),
                                show_value: *show_value,
                            });
                        }
                    }
                }
                CfKind::Bar { color, neg_color, min: lo, max: hi, show_value } => {
                    if let (Value::Number(v), Some((min, max))) = (&raw, stats.ranges.get(&bi)) {
                        let sorted = stats.sorted.get(&bi).map_or(&[][..], |v| v.as_slice());
                        let a = resolve_cfvo_with_eval(
                            lo,
                            bi,
                            ri,
                            0,
                            *min,
                            *max,
                            sorted,
                            stats,
                            sheet,
                            &mut eval_val,
                        );
                        let b = resolve_cfvo_with_eval(
                            hi,
                            bi,
                            ri,
                            1,
                            *min,
                            *max,
                            sorted,
                            stats,
                            sheet,
                            &mut eval_val,
                        );
                        let neg_col = neg_color.unwrap_or([220, 53, 69]);
                        if a < 0.0 && b > 0.0 {
                            // 跨零双向数据条：零轴位于 |a| / (b - a)，正值向右、负值向左
                            let span = (b - a).max(f64::MIN_POSITIVE);
                            let zero_pos = ((-a) / span).clamp(0.0, 1.0) as f32;
                            let val_pos = ((*v - a) / span).clamp(0.0, 1.0) as f32;
                            let is_neg = *v < 0.0;
                            let (start, end, bar_col) = if is_neg {
                                (val_pos, zero_pos, neg_col)
                            } else {
                                (zero_pos, val_pos, *color)
                            };
                            let frac = (end - start).clamp(0.0, 1.0);
                            out.bar = Some((frac, bar_col));
                            out.bar_ext = Some(BarOverlay {
                                start,
                                end,
                                axis: Some(zero_pos),
                                color: bar_col,
                                is_neg,
                                show_value: *show_value,
                            });
                        } else if b <= 0.0 && a < b {
                            // 全负区间：零轴在最右侧，负值向左延伸
                            let span = (0.0 - a).max(f64::MIN_POSITIVE);
                            let frac = ((-(*v).min(0.0)) / span).clamp(0.0, 1.0) as f32;
                            out.bar = Some((frac, neg_col));
                            out.bar_ext = Some(BarOverlay {
                                start: 1.0 - frac,
                                end: 1.0,
                                axis: Some(1.0),
                                color: neg_col,
                                is_neg: true,
                                show_value: *show_value,
                            });
                        } else {
                            let span = (b - a).max(f64::MIN_POSITIVE);
                            let t = ((*v - a) / span).clamp(0.0, 1.0) as f32;
                            out.bar = Some((t, *color));
                            out.bar_ext = Some(BarOverlay {
                                start: 0.0,
                                end: t,
                                axis: None,
                                color: *color,
                                is_neg: false,
                                show_value: *show_value,
                            });
                        }
                    }
                }
            }
            if hit && rule.stop {
                return out;
            }
        }
        out
    }
}

fn apply_dxf(cf: &CfSheet, idx: usize, out: &mut Overlay) {
    if let Some(d) = cf.dxfs.get(idx) {
        if let Some(f) = d.fill {
            if out.fill.is_none() {
                out.fill = Some(f);
            }
        }
        if let Some(c) = d.color {
            if out.color.is_none() {
                out.color = Some(c);
            }
        }
        if let Some(f) = &d.font {
            if out.font.is_none() {
                out.font = Some(std::sync::Arc::from(f.as_str()));
            }
        }
        if let Some(b) = &d.border {
            if out.border.is_none() {
                out.border = Some(b.clone());
            }
        }
        out.bold |= d.bold;
        out.italic |= d.italic;
    }
}

fn scale_color(points: &[(f64, [u8; 3])], v: f64) -> Option<[u8; 3]> {
    if points.len() < 2 {
        return None;
    }
    let lo = points.first().map(|p| p.0).unwrap_or(0.0);
    let hi = points.last().map(|p| p.0).unwrap_or(0.0);
    if hi <= lo {
        return Some(points[0].1);
    }
    if v <= lo {
        return Some(points[0].1);
    }
    if v >= hi {
        return Some(points[points.len() - 1].1);
    }
    // 多段线性插值（2 色或 3 色）
    for w in points.windows(2) {
        let (p0, c0) = (&w[0].0, w[0].1);
        let (p1, c1) = (&w[1].0, w[1].1);
        let (p0, p1) = (*p0, *p1);
        if v >= p0 && v <= p1 && p1 > p0 {
            return Some(lerp_color(c0, c1, ((v - p0) / (p1 - p0)) as f32));
        }
    }
    Some(points[points.len() - 1].1)
}

#[derive(Clone, Debug)]
enum ShiftToken {
    Literal(std::ops::Range<usize>),
    RowRange {
        span: std::ops::Range<usize>,
        a_abs: bool,
        r1: u32,
        b_abs: bool,
        r2: u32,
    },
    Cell {
        span: std::ops::Range<usize>,
        abs_col: bool,
        col: u32,
        abs_row: bool,
        row: u32,
    },
}

/// Pre-tokenized CF/DV relative-reference formula template: lexes once over UTF-8 bytes
/// and renders `(dr, dc)` offsets without `Vec<char>` or `format!()` allocations.
#[derive(Clone, Debug)]
pub struct CompiledShiftFormula {
    src: String,
    tokens: Vec<ShiftToken>,
    has_relative: bool,
}

#[inline]
fn push_u32_decimal(out: &mut String, mut v: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    if v == 0 {
        out.push('0');
        return;
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    // SAFETY: `buf[i..]` contains only ASCII digits `b'0'..=b'9'`.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[i..]) });
}

#[inline]
fn push_col_letters(out: &mut String, col_one_based: u32) {
    let mut n = col_one_based;
    let mut buf = [0u8; 4];
    let mut i = buf.len();
    while n > 0 {
        let rem = (n - 1) % 26;
        i -= 1;
        buf[i] = b'A' + rem as u8;
        n = (n - 1) / 26;
    }
    // SAFETY: `buf[i..]` contains only ASCII uppercase letters `b'A'..=b'Z'`.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[i..]) });
}

#[inline]
fn parse_u32_bytes(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc = 0u32;
    for &b in bytes {
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(acc)
}

impl CompiledShiftFormula {
    pub fn compile(f: &str) -> Self {
        let bytes = f.as_bytes();
        let mut tokens = Vec::new();
        let mut has_relative = false;
        let mut lit_start = 0usize;
        let mut i = 0usize;
        let mut in_str = false;
        let mut in_single_quote = false;
        let mut bracket_depth = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if !in_single_quote && b == b'"' {
                in_str = !in_str;
                i += 1;
                continue;
            }
            if !in_str && b == b'\'' {
                if in_single_quote && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single_quote = !in_single_quote;
                i += 1;
                continue;
            }
            if in_single_quote {
                i += 1;
                continue;
            }
            if !in_str && b == b'[' {
                bracket_depth += 1;
                i += 1;
                continue;
            }
            if !in_str && b == b']' {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            let prev_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] >= 0x80);
            if !in_str && bracket_depth == 0 && (b == b'$' || b.is_ascii_digit()) && prev_ok {
                let mut j = i;
                let a_abs = bytes[j] == b'$';
                j += usize::from(a_abs);
                let a0 = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let a1 = j;
                if j > a0 && j < bytes.len() && bytes[j] == b':' {
                    j += 1;
                    let b_abs = j < bytes.len() && bytes[j] == b'$';
                    j += usize::from(b_abs);
                    let b0 = j;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    let b1 = j;
                    let end_ok = j == bytes.len()
                        || !(bytes[j].is_ascii_alphanumeric()
                            || bytes[j] == b'_'
                            || bytes[j] == b'('
                            || bytes[j] == b'$'
                            || bytes[j] >= 0x80);
                    if j > b0
                        && end_ok
                        && let (Some(r1), Some(r2)) =
                            (parse_u32_bytes(&bytes[a0..a1]), parse_u32_bytes(&bytes[b0..b1]))
                    {
                        if lit_start < i {
                            tokens.push(ShiftToken::Literal(lit_start..i));
                        }
                        has_relative |= !a_abs || !b_abs || r1 == 0 || r2 == 0 || r1 > 1_048_576 || r2 > 1_048_576;
                        tokens.push(ShiftToken::RowRange {
                            span: i..j,
                            a_abs,
                            r1,
                            b_abs,
                            r2,
                        });
                        i = j;
                        lit_start = j;
                        continue;
                    }
                }
            }
            if !in_str && (b == b'$' || b.is_ascii_alphabetic()) && prev_ok {
                let mut j = i;
                let abs_col = bytes[j] == b'$';
                j += usize::from(abs_col);
                let col_start = j;
                let mut col = 0u32;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    col = col
                        .saturating_mul(26)
                        .saturating_add((bytes[j].to_ascii_uppercase() - b'A') as u32 + 1);
                    j += 1;
                }
                let has_col = j > col_start;
                let mut abs_row = false;
                if has_col && j < bytes.len() && bytes[j] == b'$' {
                    abs_row = true;
                    j += 1;
                }
                let row_start = j;
                let mut row = 0u32;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    row = row.saturating_mul(10).saturating_add((bytes[j] - b'0') as u32);
                    j += 1;
                }
                let has_row = j > row_start;
                let next_ok = j >= bytes.len()
                    || !(bytes[j].is_ascii_alphanumeric()
                        || bytes[j] == b'_'
                        || bytes[j] == b'('
                        || bytes[j] >= 0x80);
                if has_col && has_row && next_ok && col > 0 && col <= 16_384 {
                    if lit_start < i {
                        tokens.push(ShiftToken::Literal(lit_start..i));
                    }
                    has_relative |= !abs_col || !abs_row || row == 0;
                    tokens.push(ShiftToken::Cell {
                        span: i..j,
                        abs_col,
                        col,
                        abs_row,
                        row,
                    });
                    i = j;
                    lit_start = j;
                    continue;
                }
            }
            i += 1;
        }
        if lit_start < bytes.len() {
            tokens.push(ShiftToken::Literal(lit_start..bytes.len()));
        }
        Self {
            src: f.to_string(),
            tokens,
            has_relative,
        }
    }

    pub fn shift(&self, r: u32, c: u32) -> String {
        if (r == 0 && c == 0) || !self.has_relative {
            return self.src.clone();
        }
        let mut out = String::with_capacity(self.src.len() + 8);
        for tok in &self.tokens {
            match tok {
                ShiftToken::Literal(span) => out.push_str(&self.src[span.clone()]),
                ShiftToken::RowRange {
                    span,
                    a_abs,
                    r1,
                    b_abs,
                    r2,
                } => {
                    if r == 0 && *r1 >= 1 && *r2 >= 1 && *r1 <= 1_048_576 && *r2 <= 1_048_576 {
                        out.push_str(&self.src[span.clone()]);
                        continue;
                    }
                    let nr1 = if *a_abs { *r1 } else { r1.saturating_add(r) };
                    let nr2 = if *b_abs { *r2 } else { r2.saturating_add(r) };
                    if nr1 == 0 || nr2 == 0 || nr1 > 1_048_576 || nr2 > 1_048_576 {
                        out.push_str("#REF!");
                    } else {
                        if *a_abs {
                            out.push('$');
                        }
                        push_u32_decimal(&mut out, nr1);
                        out.push(':');
                        if *b_abs {
                            out.push('$');
                        }
                        push_u32_decimal(&mut out, nr2);
                    }
                }
                ShiftToken::Cell {
                    span,
                    abs_col,
                    col,
                    abs_row,
                    row,
                } => {
                    let nc = if *abs_col { *col } else { col.saturating_add(c) };
                    let nr = if *abs_row { *row } else { row.saturating_add(r) };
                    if nc >= 1 && nc <= 16_384 {
                        if *abs_col {
                            out.push('$');
                        }
                        push_col_letters(&mut out, nc);
                        if *abs_row {
                            out.push('$');
                        }
                        push_u32_decimal(&mut out, nr.max(1));
                    } else {
                        out.push_str(&self.src[span.clone()]);
                    }
                }
            }
        }
        out
    }
}

/// 把公式里的相对引用按 (dr, dc) 平移（A1 → B2 之类）。
/// 内置 512 槽线程局部 HashMap 预编译模板缓存：支持多达数百条 CF/DV 规则不抖动。
pub fn shift_formula(f: &str, r: u32, c: u32) -> String {
    if r == 0 && c == 0 {
        return f.to_string();
    }
    thread_local! {
        static TEMPLATE_CACHE: std::cell::RefCell<HashMap<Box<str>, CompiledShiftFormula>> =
            std::cell::RefCell::new(HashMap::with_capacity(64));
    }
    TEMPLATE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(compiled) = cache.get(f) {
            return compiled.shift(r, c);
        }
        let compiled = CompiledShiftFormula::compile(f);
        let out = compiled.shift(r, c);
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(f.into(), compiled);
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;

    fn sheet_with(vals: &[(u32, u32, f64)]) -> Sheet {
        let mut s = Sheet::new("T");
        for (r, c, v) in vals {
            s.set(*r, *c, Cell { value: Value::Number(*v), formula: None });
        }
        s
    }

    #[test]
    fn comparison_rule() {
        let cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 9, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs { op: CfOp::Greater, a: "100".into(), b: String::new(), dxf: 0 },
                    stop: false, priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![Dxf { fill: Some([255, 199, 206]), color: Some([156, 0, 6]), ..Default::default() }],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let sh = sheet_with(&[(0, 0, 50.0), (1, 0, 150.0)]);
        let mut st = CfStats::default();
        compute_stats(&cf, &sh, &mut st);
        assert!(overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).is_empty());
        let o = overlay_at(&cf, &st, &sh, 1, 0, |_, _, _| false);
        assert_eq!(o.fill, Some([255, 199, 206]));
        assert_eq!(o.color, Some([156, 0, 6]));
    }

    #[test]
    fn color_scale_endpoints() {
        let cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 2, 0)],
                rules: vec![CfRule {
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo::min(), [248, 105, 107]),
                            (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 235, 132]),
                            (Cfvo::max(), [99, 190, 123]),
                        ],
                    },
                    stop: false, priority: 1,
                }],
                pivot: false,
            }],
            dxfs: vec![],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let sh = sheet_with(&[(0, 0, 0.0), (1, 0, 50.0), (2, 0, 100.0)]);
        let mut st = CfStats::default();
        compute_stats(&cf, &sh, &mut st);
        assert_eq!(overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([248, 105, 107]));
        assert_eq!(overlay_at(&cf, &st, &sh, 1, 0, |_, _, _| false).fill, Some([255, 235, 132]));
        assert_eq!(overlay_at(&cf, &st, &sh, 2, 0, |_, _, _| false).fill, Some([99, 190, 123]));
        // 中间值应该是插值出来的
        let mid = overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).fill.unwrap();
        assert_eq!(mid, [248, 105, 107]);
    }

    #[test]
    fn data_bar_ratio() {
        let cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 1, 0)],
                rules: vec![CfRule { kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()), stop: false, priority: 1 }],
                pivot: false,
            }],
            dxfs: vec![],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let sh = sheet_with(&[(0, 0, 10.0), (1, 0, 30.0)]);
        let mut st = CfStats::default();
        compute_stats(&cf, &sh, &mut st);
        assert_eq!(overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).bar.unwrap().0, 0.0);
        assert_eq!(overlay_at(&cf, &st, &sh, 1, 0, |_, _, _| false).bar.unwrap().0, 1.0);
    }

    #[test]
    fn text_and_dup_rules() {
        let cf = CfSheet {
            blocks: vec![CfBlock {
                ranges: vec![(0, 0, 2, 0)],
                rules: vec![
                    CfRule { kind: CfKind::Text { contains: "急".into(), dxf: 0 }, stop: false, priority: 1 },
                ],
                pivot: false,
            }],
            dxfs: vec![Dxf { fill: Some([255, 235, 156]), ..Default::default() }],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let mut sh = Sheet::new("T");
        sh.set(0, 0, Cell { value: Value::Text("很急".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("普通".into()), formula: None });
        let mut st = CfStats::default();
        compute_stats(&cf, &sh, &mut st);
        assert_eq!(overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([255, 235, 156]));
        assert!(overlay_at(&cf, &st, &sh, 1, 0, |_, _, _| false).fill.is_none());
    }

    #[test]
    fn stats_reuse_pages_outside_rule_and_rebuild_for_changed_input_or_rule() {
        let mut sh = sheet_with(&[(10, 0, 5.0), (20, 0, 25.0)]);
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(10, 0, 20, 0)],
            rules: vec![CfRule { kind: CfKind::bar_default([0; 3], Cfvo::min(), Cfvo::max()), stop: false, priority: 1 }],
            pivot: false,
        });
        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        assert!(st.sorted.is_empty());
        for (row, col) in [(11, 1), (4, 0), (1000, 0)] {
            sh.set(row, col, Cell { value: Value::Number(99.0), formula: None });
            assert!(!refresh_stats(&sh, &mut st));
        }
        sh.set(15, 0, Cell { value: Value::Number(80.0), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.ranges[&0], (5.0, 80.0));
        sh.cf.blocks[0].rules[0].kind = CfKind::Top { top: true, n: 1, percent: false, dxf: 0 };
        assert!(refresh_stats(&sh, &mut st));
        assert!(st.sorted.is_empty(), "Top-N only block should use quickselect without full sort");
        assert_eq!(st.top_thresholds.get(&(0, 0)), Some(&80.0));
        sh.cf.blocks[0].rules[0].kind = CfKind::Top { top: true, n: 2, percent: false, dxf: 0 };
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.top_thresholds.get(&(0, 0)), Some(&25.0));
        sh.cf.blocks[0].rules[0].kind = CfKind::Scale {
            points: vec![
                (Cfvo::min(), [255, 0, 0]),
                (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 255, 0]),
                (Cfvo::max(), [0, 255, 0]),
            ],
        };
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.sorted[&0].as_slice(), &[5.0, 25.0, 80.0]);
    }

    #[test]
    fn formula_relative_shift() {
        assert_eq!(shift_formula("A1>100", 2, 0), "A3>100");
        assert_eq!(shift_formula("$A$1>B1", 1, 1), "$A$1>C2");
        assert_eq!(shift_formula("SUM(A1:A3)>0", 0, 1), "SUM(B1:B3)>0");
        assert_eq!(shift_formula("\"A1\"&A1", 1, 0), "\"A1\"&A2");
        // Long function names used to overflow the column accumulator in debug builds.
        assert_eq!(shift_formula("NOT(ISERROR(A1))", 1, 0), "NOT(ISERROR(A2))");
    }

    #[test]
    fn cell_is_ascii_ci_and_top_n_quickselect_boundaries() {
        let mut sh = Sheet::new("CFEdge");
        // Column A: text for CellIs ASCII/Unicode CI & Between
        sh.set(0, 0, Cell { value: Value::Text("Apple".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("banana".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("CHERRY".into()), formula: None });
        // Column B: numbers with ties for Top/Bottom & percent
        for (r, v) in [(0, 10.0), (1, 30.0), (2, 20.0), (3, 30.0), (4, 5.0)] {
            sh.set(r, 1, Cell { value: Value::Number(v), formula: None });
        }
        let cf = CfSheet {
            blocks: vec![
                CfBlock {
                    ranges: vec![(0, 0, 2, 0)],
                    rules: vec![
                        CfRule {
                            kind: CfKind::CellIs {
                                op: CfOp::Equal,
                                a: "\"APPLE\"".into(),
                                b: String::new(),
                                dxf: 0,
                            },
                            stop: false,
                            priority: 1,
                        },
                        CfRule {
                            kind: CfKind::CellIs {
                                op: CfOp::Between,
                                a: "\"b\"".into(),
                                b: "\"c\"".into(),
                                dxf: 1,
                            },
                            stop: false,
                            priority: 2,
                        },
                    ],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(0, 1, 4, 1)],
                    rules: vec![
                        CfRule {
                            kind: CfKind::Top { top: true, n: 2, percent: false, dxf: 0 },
                            stop: false,
                            priority: 1,
                        },
                        CfRule {
                            kind: CfKind::Top { top: false, n: 20, percent: true, dxf: 1 },
                            stop: false,
                            priority: 2,
                        },
                    ],
                    pivot: false,
                },
                CfBlock {
                    // Empty range must not panic
                    ranges: vec![(0, 5, 10, 5)],
                    rules: vec![CfRule {
                        kind: CfKind::Top { top: true, n: 3, percent: false, dxf: 0 },
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                },
            ],
            dxfs: vec![
                Dxf { fill: Some([255, 0, 0]), ..Default::default() },
                Dxf { fill: Some([0, 255, 0]), ..Default::default() },
            ],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let mut st = CfStats::default();
        compute_stats(&cf, &sh, &mut st);
        assert_eq!(overlay_at(&cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([255, 0, 0]));
        assert_eq!(overlay_at(&cf, &st, &sh, 1, 0, |_, _, _| false).fill, Some([0, 255, 0]));
        assert_eq!(overlay_at(&cf, &st, &sh, 2, 0, |_, _, _| false).fill, None);

        // Top 2 of [5, 10, 20, 30, 30] -> threshold 30.0 (both 30s match, 20 does not)
        assert_eq!(st.top_thresholds.get(&(1, 0)), Some(&30.0));
        assert_eq!(overlay_at(&cf, &st, &sh, 1, 1, |_, _, _| false).fill, Some([255, 0, 0]));
        assert_eq!(overlay_at(&cf, &st, &sh, 3, 1, |_, _, _| false).fill, Some([255, 0, 0]));
        assert_eq!(overlay_at(&cf, &st, &sh, 2, 1, |_, _, _| false).fill, None);
        // Bottom 20% of 5 = 1 item -> threshold 5.0
        assert_eq!(st.top_thresholds.get(&(1, 1)), Some(&5.0));
        assert_eq!(overlay_at(&cf, &st, &sh, 4, 1, |_, _, _| false).fill, Some([0, 255, 0]));
        // Empty block produces no threshold and empty overlay
        assert_eq!(st.top_thresholds.get(&(2, 0)), None);
        assert!(overlay_at(&cf, &st, &sh, 0, 5, |_, _, _| false).is_empty());
    }
}

// ---------------------------------------------------------------------------
// XML 解析
// ---------------------------------------------------------------------------

use quick_xml::events::Event;
use quick_xml::Reader;

/// 把 "A1:B5 C3:D4 I:I 2:5" 这样的 sqref 拆成矩形列表
pub fn parse_sqref(s: &str) -> Vec<(u32, u32, u32, u32)> {
    const MAX_ROW: u32 = 1_048_575;
    const MAX_COL: u32 = 16_383;
    let mut out = Vec::new();
    for part in s.split_whitespace() {
        if let Some((a, b)) = part.split_once(':') {
            if let (Some((r1, c1)), Some((r2, c2))) = (parse_a1(a), parse_a1(b)) {
                out.push((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)));
            } else if let (Some(c1), Some(c2)) = (parse_col_only(a), parse_col_only(b)) {
                out.push((0, c1.min(c2), MAX_ROW, c1.max(c2)));
            } else if let (Some(r1), Some(r2)) = (parse_row_only(a), parse_row_only(b)) {
                out.push((r1.min(r2), 0, r1.max(r2), MAX_COL));
            }
        } else if let Some((r, c)) = parse_a1(part) {
            out.push((r, c, r, c));
        }
    }
    out
}

fn parse_col_only(s: &str) -> Option<u32> {
    let clean: String = s.trim().chars().filter(|c| *c != '$').collect();
    if clean.is_empty() || clean.len() > 3 {
        return None;
    }
    let mut col = 0u32;
    for ch in clean.chars() {
        if !ch.is_ascii_alphabetic() {
            return None;
        }
        col = col.checked_mul(26)?.checked_add(ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1)?;
    }
    (col >= 1 && col <= 16_384).then(|| col - 1)
}

fn parse_row_only(s: &str) -> Option<u32> {
    let clean: String = s.trim().chars().filter(|c| *c != '$').collect();
    if clean.is_empty() || !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let row = clean.parse::<u32>().ok()?;
    (row >= 1 && row <= 1_048_576).then(|| row - 1)
}

fn parse_a1(s: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell_ignoring_dollar(s.trim())
}

/// 取元素属性（quick-xml 给的名字可能带命名空间前缀，按后缀匹配）
fn attr_val(e: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref().ends_with(key))
        .map(|a| crate::model::xml_unescape(a.value.as_ref()))
}

fn hex_rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if !s.is_ascii() {
        return None;
    }
    let s = if s.len() == 8 { &s[2..] } else { s };
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Match an unprefixed or SpreadsheetML `x:`-prefixed tag name while rejecting
/// extension namespaces such as `x14:` or `xm:`.
#[inline]
fn is_sml_tag(name: &str, local: &str) -> bool {
    match name.split_once(':') {
        None => name == local,
        Some((prefix, rest)) => rest == local && prefix == "x",
    }
}

#[inline]
fn xml_local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// 解析一张工作表里的 <conditionalFormatting>
/// 是否含本实现未建模的扩展条件格式（x14 的 extLst / x14:conditionalFormatting）
pub fn xml_has_cf_ext(xml: &str) -> bool {
    let mut r = Reader::from_str(xml);
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let n = e.name();
                let n = n.as_ref();
                let local = xml_local_name(n);
                if local == "extLst"
                    || (local == "conditionalFormatting" && !is_sml_tag(n, "conditionalFormatting"))
                {
                    return true;
                }
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

pub fn parse_cf_blocks(xml: &str) -> Vec<CfBlock> {
    parse_cf_blocks_with_theme(xml, &crate::style_theme::ThemeBook::default())
}

pub fn parse_cf_blocks_with_theme(xml: &str, theme: &crate::style_theme::ThemeBook) -> Vec<CfBlock> {
    parse_cf_blocks_with_palettes(xml, &theme.palette, &theme.indexed_palette)
}

pub(crate) fn parse_cf_blocks_with_palettes(
    xml: &str,
    theme_palette: &[[u8; 3]],
    indexed: &[[u8; 3]; 64],
) -> Vec<CfBlock> {
    let mut out: Vec<CfBlock> = Vec::new();
    let mut r = Reader::from_str(xml);
    // 当前块、当前规则的临时状态
    let mut cur_block: Option<CfBlock> = None;
    let mut cur_rule: Option<(String, HashMap<String, String>)> = None;
    let mut formulas: Vec<String> = Vec::new();
    let mut scale_colors: Vec<[u8; 3]> = Vec::new();
    let mut cfvo: Vec<Cfvo> = Vec::new();
    let mut cfvo_open: Option<Cfvo> = None;
    let mut bar_color: Option<[u8; 3]> = None;
    let mut bar_show_value = true;
    let mut icon_set_name = String::new();
    let mut icon_reverse = false;
    let mut icon_show = true;
    let mut last_color: Option<[u8; 3]> = None;
    let mut text_buf = String::new();
    let mut depth_rule = 0usize;
    let mut ext_depth = 0usize;

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let name = name.as_ref();
                let local = xml_local_name(name);
                if ext_depth > 0 {
                    ext_depth += 1;
                    continue;
                }
                if local == "extLst" {
                    ext_depth = 1;
                    continue;
                }
                if is_sml_tag(name, "conditionalFormatting") {
                    let mut ranges = Vec::new();
                    let mut pivot = false;
                    for a in e.attributes().flatten() {
                        let key = a.key.as_ref();
                        if key.ends_with("sqref") {
                            ranges = parse_sqref(&a.value.to_string());
                        } else if xml_local_name(key) == "pivot" {
                            let v = a.value.to_string();
                            pivot = matches!(v.as_str(), "1" | "true");
                        }
                    }
                    cur_block = Some(CfBlock { ranges, rules: Vec::new(), pivot });
                } else if cur_block.is_some() && is_sml_tag(name, "cfRule") {
                    let mut attrs = HashMap::new();
                    for a in e.attributes().flatten() {
                        attrs.insert(a.key.as_ref().to_string(), crate::model::xml_unescape(&a.value.to_string()));
                    }
                    formulas.clear();
                    scale_colors.clear();
                    cfvo.clear();
                    bar_color = None;
                    bar_show_value = true;
                    last_color = None;
                    icon_set_name.clear();
                    icon_reverse = false;
                    icon_show = true;
                    cur_rule = Some((String::new(), attrs));
                    depth_rule = 1;
                } else if depth_rule > 0 && local == "iconSet" {
                    depth_rule += 1;
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        if k == "iconSet" {
                            icon_set_name = v;
                        } else if k == "reverse" {
                            icon_reverse = v == "1" || v == "true";
                        } else if k == "showValue" {
                            icon_show = v != "0" && v != "false";
                        }
                    }
                } else if depth_rule > 0 && local == "dataBar" {
                    depth_rule += 1;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref().ends_with("showValue") {
                            let v = a.value.to_string();
                            bar_show_value = v != "0" && v != "false";
                        }
                    }
                } else if depth_rule > 0 {
                    depth_rule += 1;
                    if local == "formula" {
                        text_buf.clear();
                    } else if local == "color" {
                        if let Some(c) = crate::style_theme::resolve_color_attrs(&e, theme_palette, indexed) {
                            last_color = Some(c);
                            let rty = cur_rule.as_ref().and_then(|(_, at)| at.get("type").map(|t| t.as_str()));
                            if rty == Some("colorScale") {
                                scale_colors.push(c);
                            } else if rty == Some("dataBar") {
                                bar_color = Some(c);
                            }
                        }
                    } else if local == "cfvo" {
                        let mut ty = String::new();
                        let mut val_raw: Option<String> = None;
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k.ends_with("val") {
                                val_raw = Some(v);
                            } else if k.ends_with("type") {
                                ty = v;
                            }
                        }
                        let mut cv = Cfvo::from_type(&ty, val_raw.as_deref().and_then(|s| s.parse::<f64>().ok()));
                        if cv.kind == CfvoKind::Formula {
                            if let Some(raw) = val_raw {
                                cv.formula = raw;
                            }
                        }
                        text_buf.clear();
                        cfvo_open = Some(cv);
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if ext_depth > 0 {
                    continue;
                }
                let name = e.name();
                let name = name.as_ref();
                let local = xml_local_name(name);
                if cur_block.is_some() && is_sml_tag(name, "cfRule") {
                    // 自闭合 <cfRule type="duplicateValues" dxfId="0" priority="1"/> 等规则
                    if let Some(block) = cur_block.as_mut() {
                        let mut attrs = HashMap::new();
                        for a in e.attributes().flatten() {
                            attrs.insert(a.key.as_ref().to_string(), crate::model::xml_unescape(&a.value.to_string()));
                        }
                        if let Some(kind) = build_rule(&attrs, &[], &[], &None, None, true, "", false, true) {
                            let priority = attrs.get("priority").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
                            block.rules.push(CfRule {
                                kind,
                                stop: attrs.get("stopIfTrue").map(|v| v == "1" || v == "true").unwrap_or(false),
                                priority,
                            });
                        }
                    }
                } else if depth_rule > 0 {
                    if local == "color" {
                        if let Some(c) = crate::style_theme::resolve_color_attrs(&e, theme_palette, indexed) {
                            last_color = Some(c);
                            let rty = cur_rule.as_ref().and_then(|(_, at)| at.get("type").map(|t| t.as_str()));
                            if rty == Some("colorScale") {
                                scale_colors.push(c);
                            } else if rty == Some("dataBar") {
                                bar_color = Some(c);
                            }
                        }
                    } else if local == "cfvo" {
                        let mut ty = String::new();
                        let mut val_raw: Option<String> = None;
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k.ends_with("val") {
                                val_raw = Some(v);
                            } else if k.ends_with("type") {
                                ty = v;
                            }
                        }
                        let mut cv = Cfvo::from_type(&ty, val_raw.as_deref().and_then(|s| s.parse::<f64>().ok()));
                        if cv.kind == CfvoKind::Formula {
                            if let Some(raw) = val_raw {
                                cv.formula = raw;
                            }
                        }
                        cfvo.push(cv);
                    }
                }
            }
            // quick_xml 把 &gt; / &quot; 单独发成 GeneralRef，必须接住，否则公式里的 > 会丢
            Ok(Event::GeneralRef(e)) => {
                if ext_depth == 0 && depth_rule > 0 {
                    let name: String = e.into_inner().to_string();
                    text_buf.push_str(&crate::model::resolve_entity(&name));
                }
            }
            Ok(Event::Text(t)) => {
                if ext_depth == 0 && depth_rule > 0 {
                    let raw: &str = &t;
                    text_buf.push_str(&quick_xml::escape::unescape(raw).unwrap_or_else(|_| raw.into()));
                }
            }
            Ok(Event::End(e)) => {
                if ext_depth > 0 {
                    ext_depth -= 1;
                    continue;
                }
                let name = e.name();
                let name = name.as_ref();
                let local = xml_local_name(name);
                if depth_rule > 0 && local == "cfvo" {
                    if let Some(mut cv) = cfvo_open.take() {
                        let trimmed = text_buf.trim();
                        if !trimmed.is_empty() {
                            cv.formula = trimmed.to_string();
                        }
                        text_buf.clear();
                        cfvo.push(cv);
                    }
                    depth_rule = depth_rule.saturating_sub(1);
                } else if is_sml_tag(name, "cfRule") {
                    if let (Some((_, attrs)), Some(block)) = (cur_rule.take(), cur_block.as_mut()) {
                        if let Some(mut kind) = build_rule(&attrs, &formulas, &cfvo, &last_color, bar_color, bar_show_value, &icon_set_name, icon_reverse, icon_show) {
                            if let CfKind::Scale { points } = &mut kind {
                                if points.is_empty() {
                                    *points = cfvo
                                        .iter()
                                        .zip(scale_colors.iter())
                                        .map(|(v, c)| (v.clone(), *c))
                                        .collect();
                                }
                            }
                            let priority = attrs
                                .get("priority")
                                .and_then(|v| v.parse::<u32>().ok())
                                .unwrap_or(0);
                            block.rules.push(CfRule {
                                kind,
                                stop: attrs.get("stopIfTrue").map(|v| v == "1" || v == "true").unwrap_or(false),
                                priority,
                             });
                        }
                    }
                    depth_rule = 0;
                } else if depth_rule > 0 {
                    if local == "formula" {
                        formulas.push(text_buf.trim().to_string());
                        text_buf.clear();
                    }
                    depth_rule = depth_rule.saturating_sub(1);
                } else if is_sml_tag(name, "conditionalFormatting") {
                    if let Some(b) = cur_block.take() {
                        if !b.rules.is_empty() {
                            out.push(b);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_rule(
    attrs: &HashMap<String, String>,
    formulas: &[String],
    cfvo: &[Cfvo],
    last_color: &Option<[u8; 3]>,
    bar_color: Option<[u8; 3]>,
    bar_show_value: bool,
    icon_set: &str,
    icon_reverse: bool,
    icon_show: bool,
) -> Option<CfKind> {
    let ty = attrs.get("type").map(|s| s.as_str()).unwrap_or("");
    let dxf = attrs.get("dxfId").and_then(|v| v.parse::<usize>().ok()).unwrap_or(usize::MAX);
    let f0 = formulas.first().cloned().unwrap_or_default();
    Some(match ty {
        "cellIs" => {
            let op = CfOp::from_str(attrs.get("operator").map(|s| s.as_str()).unwrap_or("equal"))?;
            CfKind::CellIs {
                op,
                a: f0,
                b: formulas.get(1).cloned().unwrap_or_default(),
                dxf,
            }
        }
        "containsText" => CfKind::Text {
            contains: attrs.get("text").cloned().unwrap_or_default(),
            dxf,
        },
        "notContainsText" => CfKind::TextMatch {
            op: TextOp::NotContains,
            text: attrs.get("text").cloned().unwrap_or_default(),
            dxf,
        },
        "beginsWith" => CfKind::TextMatch {
            op: TextOp::BeginsWith,
            text: attrs.get("text").cloned().unwrap_or_default(),
            dxf,
        },
        "endsWith" => CfKind::TextMatch {
            op: TextOp::EndsWith,
            text: attrs.get("text").cloned().unwrap_or_default(),
            dxf,
        },
        "timePeriod" => {
            let period = attrs
                .get("timePeriod")
                .and_then(|s| TimePeriod::from_ooxml(s))
                .unwrap_or(TimePeriod::Today);
            CfKind::TimePeriod { period, dxf }
        }
        "containsBlanks" => CfKind::Blanks { blank: true, dxf },
        "notContainsBlanks" => CfKind::Blanks { blank: false, dxf },
        "containsErrors" => CfKind::Errors { error: true, dxf },
        "notContainsErrors" => CfKind::Errors { error: false, dxf },
        "duplicateValues" => CfKind::Dup { unique: false, dxf },
        "uniqueValues" => CfKind::Dup { unique: true, dxf },
        "top10" => CfKind::Top {
            top: attrs.get("bottom").map(|v| v != "1").unwrap_or(true),
            n: attrs.get("rank").and_then(|v| v.parse().ok()).unwrap_or(10),
            percent: attrs.get("percent").map(|v| v == "1").unwrap_or(false),
            dxf,
        },
        "aboveAverage" => CfKind::Avg {
            above: attrs.get("aboveAverage").map(|v| v != "0").unwrap_or(true),
            dxf,
        },
        "expression" => CfKind::Expr { formula: f0, dxf },
        "colorScale" => CfKind::Scale { points: Vec::new() },
        "dataBar" => CfKind::Bar {
            color: bar_color.or(*last_color).unwrap_or([99, 142, 198]),
            neg_color: Some([220, 53, 69]),
            min: cfvo.first().cloned().unwrap_or_else(Cfvo::min),
            max: cfvo.get(1).cloned().unwrap_or_else(Cfvo::max),
            show_value: bar_show_value,
        },
        "iconSet" => CfKind::IconSet {
            set: if icon_set.is_empty() {
                "3Arrows".to_string()
            } else {
                icon_set.to_string()
            },
            reverse: icon_reverse,
            thresholds: cfvo.to_vec(),
            show_value: icon_show,
        },
        _ => return None,
    })
}

/// 解析 xl/styles.xml 里的 <dxfs>（使用默认主题调色板）
pub fn parse_dxfs(xml: &str) -> Vec<Dxf> {
    parse_dxfs_with_theme(xml, &crate::style_theme::ThemeBook::default())
}

/// 解析 xl/styles.xml 里的 <dxfs>（完整解析 rgb / theme+tint / indexed 含自定义调色板）
pub fn parse_dxfs_with_theme(xml: &str, theme: &crate::style_theme::ThemeBook) -> Vec<Dxf> {
    let indexed_palette = crate::style_theme::parse_indexed_palette(xml);
    parse_dxfs_with_palettes(xml, &theme.palette, &indexed_palette)
}

/// 解析 `<dxfs>` 片段，直接复用调用方已解析的主题调色板与自定义索引调色板（避免二次扫描 `styles.xml`）。
pub(crate) fn parse_dxfs_with_palettes(
    xml: &str,
    palette: &[[u8; 3]],
    indexed_palette: &[[u8; 3]; 64],
) -> Vec<Dxf> {
    let mut out = Vec::new();
    let mut r = Reader::from_str(xml);
    let mut in_dxfs = false;
    let mut cur: Option<Dxf> = None;
    let mut in_font = false;
    let mut in_fill = false;
    let mut in_border = false;
    let mut skip_color = false;
    let mut side: Option<usize> = None;

    fn side_index(name: &str) -> Option<usize> {
        match name {
            "left" => Some(0),
            "right" => Some(1),
            "top" => Some(2),
            "bottom" => Some(3),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_open(
        e: &quick_xml::events::BytesStart<'_>,
        empty: bool,
        palette: &[[u8; 3]],
        indexed_palette: &[[u8; 3]; 64],
        in_dxfs: &mut bool,
        cur: &mut Option<Dxf>,
        in_font: &mut bool,
        in_fill: &mut bool,
        in_border: &mut bool,
        skip_color: &mut bool,
        side: &mut Option<usize>,
    ) {
        let name = e.name();
        let name = name.as_ref().to_string();
        let name = name.as_str();
        if e.local_name().as_ref() == "dxfs" {
            *in_dxfs = !empty;
            return;
        }
        if *in_dxfs && e.local_name().as_ref() == "dxf" {
            *cur = Some(Dxf::default());
            return;
        }
        let Some(d) = cur.as_mut() else { return };
        if name.ends_with("font") {
            *in_font = true;
        }
        if name == "fill" || name.ends_with(":fill") {
            *in_fill = true;
        }
        if name == "border" || name.ends_with(":border") {
            *in_border = true;
        }
        if *in_border
            && matches!(
                name.to_ascii_lowercase().rsplit(':').next().unwrap_or(""),
                "diagonal" | "vertical" | "horizontal" | "start" | "end"
            )
        {
            *skip_color = true;
        }
        if name.ends_with("numFmt") {
            if let Some(fc) = attr_val(e, "formatCode") {
                d.num_fmt = Some(fc);
            }
            return;
        }
        let lname0 = name.to_ascii_lowercase();
        let local = lname0.rsplit(':').next().unwrap_or("");
        if *in_font && local == "name" {
            if let Some(v) = attr_val(e, "val") {
                d.font = Some(crate::style::normalize_font(&v));
            }
            return;
        }
        if *in_font && local == "b" {
            let off = attr_val(e, "val").is_some_and(|v| v == "0" || v == "false");
            if !off {
                d.bold = true;
            }
            return;
        }
        if *in_font && local == "i" {
            let off = attr_val(e, "val").is_some_and(|v| v == "0" || v == "false");
            if !off {
                d.italic = true;
            }
            return;
        }
        if *in_border
            && matches!(local, "diagonal" | "vertical" | "horizontal" | "start" | "end")
        {
            *skip_color = true;
            return;
        }
        if let Some(idx) = side_index(local) {
            if let Some(style) = attr_val(e, "style") {
                if !style.is_empty() && style != "none" {
                    let color = d
                        .border
                        .as_ref()
                        .and_then(|b| b.sides[idx].clone())
                        .map(|(_, c)| c)
                        .unwrap_or([0, 0, 0]);
                    d.border.get_or_insert_with(Default::default).sides[idx] = Some((style, color));
                    if !empty {
                        *side = Some(idx);
                    }
                }
            }
            return;
        }
        if lname0.ends_with("color") {
            if let Some(c) = crate::style_theme::resolve_color_attrs(e, palette, indexed_palette) {
                if *in_font {
                    d.color = Some(c);
                } else if *skip_color {
                    // 对角/内部边框的颜色：不写进填充
                } else if *in_border {
                    if let Some(idx) = *side {
                        if let Some(b) = d.border.as_mut() {
                            if let Some(slot) = b.sides[idx].as_mut() {
                                slot.1 = c;
                            }
                        }
                    }
                } else if *in_fill {
                    // patternFill 内 bgColor 与 fgColor：Excel dxf solid 填充优先用 bgColor，无 bgColor 时回退 fgColor
                    if local == "bgcolor" || d.fill.is_none() {
                        d.fill = Some(c);
                    }
                }
            }
        }
    }

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => on_open(
                &e, false, palette, &indexed_palette, &mut in_dxfs, &mut cur, &mut in_font,
                &mut in_fill, &mut in_border, &mut skip_color, &mut side,
            ),
            // An empty entry still owns an index. It has no End event to
            // publish it, so consuming it like a Start would shift later IDs.
            Ok(Event::Empty(e)) if in_dxfs && e.local_name().as_ref() == "dxf" => {
                out.push(Dxf::default());
            }
            Ok(Event::Empty(e)) => on_open(
                &e, true, palette, &indexed_palette, &mut in_dxfs, &mut cur, &mut in_font,
                &mut in_fill, &mut in_border, &mut skip_color, &mut side,
            ),
            Ok(Event::End(e)) => {
                let name = e.name().as_ref().to_string();
                let name = name.as_str();
                let local = name.rsplit(':').next().unwrap_or("");
                if name.ends_with("font") {
                    in_font = false;
                } else if name == "fill" || name.ends_with(":fill") {
                    in_fill = false;
                } else if name == "border" || name.ends_with(":border") {
                    in_border = false;
                    skip_color = false;
                } else if matches!(local, "diagonal" | "vertical" | "horizontal" | "start" | "end") {
                    skip_color = false;
                } else if side_index(&local.to_ascii_lowercase()).is_some() {
                    side = None;
                } else if local == "dxf" {
                    side = None;
                    in_font = false;
                    in_fill = false;
                    in_border = false;
                    skip_color = false;
                    if let Some(d) = cur.take() {
                        out.push(d);
                    }
                } else if local == "dxfs" {
                    in_dxfs = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// 差异格式里出现未建模的边框方向（对角/内部/起止）：保存会丢，需要提示。
pub fn dxfs_unsupported(xml: &str) -> bool {
    let mut r = Reader::from_str(xml);
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                let name = name.as_ref().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "diagonal" | "vertical" | "horizontal" | "start" | "end" | "outline"
                ) && attr_val(&e, "style")
                    .map(|s| !s.is_empty() && s != "none")
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}
#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn sqref_lists() {
        assert_eq!(parse_sqref("A1:B2"), vec![(0, 0, 1, 1)]);
        assert_eq!(parse_sqref("A2:A10 C2:C10"), vec![(1, 0, 9, 0), (1, 2, 9, 2)]);
        assert_eq!(parse_sqref("B5"), vec![(4, 1, 4, 1)]);
        assert_eq!(parse_sqref("I:I"), vec![(0, 8, 1_048_575, 8)]);
        assert_eq!(parse_sqref("$H:$J"), vec![(0, 7, 1_048_575, 9)]);
        assert_eq!(parse_sqref("2:5"), vec![(1, 0, 4, 16_383)]);
        assert_eq!(
            parse_sqref("I:I A1:B2 $1:$1"),
            vec![(0, 8, 1_048_575, 8), (0, 0, 1, 1), (0, 0, 0, 16_383)]
        );
        assert!(parse_sqref("A:5 I 2 XFE:XFE 0:1").is_empty());
    }

    #[test]
    fn parses_cell_is_and_scale() {
        let xml = r#"
        <worksheet><conditionalFormatting sqref="A2:A10">
          <cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>100</formula></cfRule>
          <cfRule type="colorScale" priority="2">
            <colorScale>
              <cfvo type="min"/><color rgb="FFF8696B"/>
              <cfvo type="percentile" val="50"/><color rgb="FFFFEB84"/>
              <cfvo type="max"/><color rgb="FF63BE7B"/>
            </colorScale>
          </cfRule>
        </conditionalFormatting></worksheet>"#;
        let blocks = parse_cf_blocks(xml);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].ranges, vec![(1, 0, 9, 0)]);
        assert_eq!(blocks[0].rules.len(), 2);
        match &blocks[0].rules[0].kind {
            CfKind::CellIs { op, a, dxf, .. } => {
                assert_eq!(*op, CfOp::Greater);
                assert_eq!(a, "100");
                assert_eq!(*dxf, 0);
            }
            other => panic!("规则类型不对: {other:?}"),
        }
    }

    #[test]
    fn empty_dxf_slots_keep_indices_and_empty_lists_end_immediately() {
        let styles = r#"<s:styleSheet xmlns:s="urn:sheet"><s:dxfs count="3"><s:dxf/><s:dxf><s:font><s:b/></s:font></s:dxf><s:dxf/></s:dxfs></s:styleSheet>"#;
        let dxfs = parse_dxfs(styles);
        assert_eq!(dxfs.len(), 3);
        assert_eq!(dxfs[0], Dxf::default());
        assert!(dxfs[1].bold);
        assert_eq!(dxfs[2], Dxf::default());
        let empty = r#"<styleSheet><dxfs count="0"/><extLst><ext><dxf><font><b/></font></dxf></ext></extLst></styleSheet>"#;
        assert!(parse_dxfs(empty).is_empty());
    }

    #[test]
    fn parses_dxfs() {
        let xml = r#"<styleSheet><dxfs count="2">
          <dxf><font><color rgb="FF9C0006"/></font><fill><patternFill><bgColor rgb="FFFFC7CE"/></patternFill></fill></dxf>
          <dxf><font><b/><color rgb="FF006100"/></font><fill><patternFill><bgColor rgb="FFC6EFCE"/></patternFill></fill></dxf>
        </dxfs></styleSheet>"#;
        let d = parse_dxfs(xml);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].color, Some([156, 0, 6]));
        assert_eq!(d[0].fill, Some([255, 199, 206]));
        assert!(d[1].bold);
        assert_eq!(d[1].fill, Some([198, 239, 206]));
    }

    #[test]
    fn h11_parse_dxfs_unescapes_format_code_and_hardens_hex_rgb() {
        let styles = r#"<styleSheet><dxfs count="1"><dxf><numFmt numFmtId="164" formatCode="&quot;¥&quot;#,##0.00;0.00&quot;万元&quot;"/><font><name val="A&amp;B Sans"/></font></dxf></dxfs></styleSheet>"#;
        let dxfs = parse_dxfs(styles);
        assert_eq!(dxfs.len(), 1);
        assert_eq!(
            dxfs[0].num_fmt.as_deref(),
            Some("\"¥\"#,##0.00;0.00\"万元\"")
        );
        assert_eq!(dxfs[0].font.as_deref(), Some("A&B Sans"));

        // Saving via patch::dxf_xml must NOT double-escape &quot; into &amp;quot;.
        let emitted = crate::patch::dxf_xml(&dxfs[0]);
        assert!(
            emitted.contains(r#"formatCode="&quot;¥&quot;#,##0.00;0.00&quot;万元&quot;""#),
            "emitted={emitted}"
        );
        assert!(!emitted.contains("&amp;quot;"), "double-escaped dxf: {emitted}");
        let reparsed = parse_dxfs(&format!("<styleSheet><dxfs count=\"1\">{emitted}</dxfs></styleSheet>"));
        assert_eq!(reparsed[0].num_fmt, dxfs[0].num_fmt);
        assert_eq!(reparsed[0].font, dxfs[0].font);

        // Malformed multi-byte UTF-8 rgb strings (including 6-byte and 8-byte inputs) must not panic.
        assert_eq!(hex_rgb("红绿AA"), None);
        assert_eq!(hex_rgb("红绿"), None);
        assert_eq!(hex_rgb("#中文"), None);
        assert_eq!(hex_rgb("FF1A2B3C"), Some([0x1A, 0x2B, 0x3C]));
        assert_eq!(hex_rgb("#1A2B3C"), Some([0x1A, 0x2B, 0x3C]));
    }
}


#[cfg(test)]
mod wave5_cf_incremental_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};

    #[test]
    fn large_percentile_quickselect_and_incremental_dup_page_slice_update() {
        let mut sh = Sheet::new("CFWave5");
        // Block 0: 5,000 numbers (> 4,096 quickselect threshold) with Percentile(50) ColorScale
        let mut raw = Vec::with_capacity(5_000);
        for r in 0..5_000u32 {
            let v = ((r * 7919) % 10_000) as f64 * 0.25;
            sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            raw.push(v);
        }
        raw.sort_unstable_by(|a, b| a.total_cmp(b));
        let expected_p50 = percentile_inc(&raw, 0.5);

        // Block 1: 1,000 categorical text rows with CfKind::Dup
        for r in 0..1_000u32 {
            let txt = if r == 900 {
                "UNIQUE_ONE".to_string()
            } else {
                format!("CAT-{}", r % 20)
            };
            sh.set(r, 1, Cell { value: Value::Text(txt.into()), formula: None });
        }

        sh.cf.dxfs.push(Dxf { fill: Some([255, 199, 206]), ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4_999, 0)],
            rules: vec![CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (Cfvo::min(), [255, 0, 0]),
                        (Cfvo::new(CfvoKind::Percentile, 50.0), [255, 255, 0]),
                        (Cfvo::max(), [0, 255, 0]),
                    ],
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 999, 1)],
            rules: vec![CfRule {
                kind: CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });

        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        assert!(st.sorted.get(&0).is_none(), "> 4096 rows should use O(N) quickselect without retaining sorted Vec");
        let got_p50 = st.percentiles[&(0, 50.0f64.to_bits())];
        assert!((got_p50 - expected_p50).abs() < 1e-9);
        assert!(overlay_at(&sh.cf, &st, &sh, 900, 1, |_, _, _| false).fill.is_none());

        // Edit 1 cell in Block 1 (turn UNIQUE_ONE into duplicate by writing unique_one at row 10):
        // Block 0 stays untouched and Block 1 updates incrementally via PageSlice delta (case-insensitive)!
        sh.set(10, 1, Cell { value: Value::Text("unique_one".into()), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.dup_text_count(1, "UNIQUE_ONE"), 2);
        assert_eq!(st.dup_counts[&1].get("unique_one"), Some(&2));
        assert_eq!(
            overlay_at(&sh.cf, &st, &sh, 900, 1, |_, _, _| false).fill,
            Some([255, 199, 206])
        );
        assert_eq!(
            overlay_at(&sh.cf, &st, &sh, 10, 1, |_, _, _| false).fill,
            Some([255, 199, 206])
        );
    }

    #[test]
    fn rule_index_segments_cfvo_formula_and_many_shift_templates() {
        let mut sh = Sheet::new("CFSegments");
        // Threshold cells referenced by CfvoKind::Formula
        sh.set(0, 5, Cell { value: Value::Number(0.0), formula: None }); // F1 = 0
        sh.set(1, 5, Cell { value: Value::Number(100.0), formula: None }); // F2 = 100
        for r in 0..20u32 {
            for c in 0..4u32 {
                sh.set(r, c, Cell { value: Value::Number((r * 5 + c) as f64), formula: None });
            }
        }
        sh.cf.dxfs.push(Dxf { fill: Some([255, 0, 0]), ..Default::default() });
        sh.cf.dxfs.push(Dxf { fill: Some([0, 255, 0]), ..Default::default() });
        // Overlapping row ranges on disjoint columns + CfvoKind::Formula scale
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 10, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "20".into(), b: String::new(), dxf: 0 },
                stop: false,
                priority: 2,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(5, 1, 15, 2)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "30".into(), b: String::new(), dxf: 1 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 3, 19, 3)],
            rules: vec![CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=$F$1".into() }, [0, 0, 0]),
                        (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=SUM($F$1:$F$2)".into() }, [200, 200, 200]),
                    ],
                },
                stop: false,
                priority: 3,
            }],
            pivot: false,
        });

        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        // Second call with unchanged sheet must O(1) short-circuit and return false.
        assert!(!refresh_stats(&sh, &mut st));

        let idx = RuleIndex::new(&sh.cf);
        let mut formula_evals = 0usize;
        for r in 0..20u32 {
            let rr_idx = idx.row(&sh.cf, r);
            let rr_ref = RowRules::new(&sh.cf, r);
            for c in 0..4u32 {
                let got = rr_idx.overlay_at_with_eval(&st, &sh, c, |f, _, _| {
                    if f == "SUM($F$1:$F$2)" {
                        formula_evals += 1;
                        return Some(Value::Number(100.0));
                    }
                    None
                });
                let expected = rr_ref.overlay_at_with_eval(&st, &sh, c, |f, _, _| {
                    (f == "SUM($F$1:$F$2)").then_some(Value::Number(100.0))
                });
                assert_eq!(got.fill, expected.fill, "fill mismatch at ({r},{c})");
                assert_eq!(got.color, expected.color, "color mismatch at ({r},{c})");
                assert_eq!(got.bold, expected.bold, "bold mismatch at ({r},{c})");
            }
        }
        // `=$F$1` resolved via sheet lookup, and `=SUM($F$1:$F$2)` evaluated at most once per row!
        assert_eq!(formula_evals, 20);
        // Midpoint value 53 on [0..100] should interpolate close to [106, 106, 106].
        let rr_10 = idx.row(&sh.cf, 10);
        let mid = rr_10.overlay_at_with_eval(&st, &sh, 3, |f, _, _| {
            (f == "SUM($F$1:$F$2)").then_some(Value::Number(100.0))
        });
        assert_eq!(mid.fill, Some([106, 106, 106]));
        // Reusing the same RowRules with a different evaluator result must not serve stale values.
        let clamped = rr_10.overlay_at_with_eval(&st, &sh, 3, |f, _, _| {
            (f == "SUM($F$1:$F$2)").then_some(Value::Number(50.0))
        });
        assert_eq!(clamped.fill, Some([200, 200, 200]));

        // Column-dependent CfvoKind::Formula (e.g. COLUMN()) across multiple columns on the same
        // RowRules must evaluate per column rather than reusing col 0's result across the row.
        let mut sh_col = Sheet::new("ColDep");
        for c in 0..3u32 {
            sh_col.set(0, c, Cell { value: Value::Number(50.0), formula: None });
        }
        sh_col.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 2)],
            rules: vec![CfRule {
                kind: CfKind::Scale {
                    points: vec![
                        (Cfvo { kind: CfvoKind::Num, val: 0.0, formula: String::new() }, [0, 0, 0]),
                        (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=COLUMN()*50".into() }, [200, 200, 200]),
                    ],
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        let mut st_col = CfStats::default();
        assert!(refresh_stats(&sh_col, &mut st_col));
        let idx_col = RuleIndex::new(&sh_col.cf);
        let rr_col = idx_col.row(&sh_col.cf, 0);
        let c0 = rr_col.overlay_at_with_eval(&st_col, &sh_col, 0, |f, _, _| {
            (f == "COLUMN()*50").then_some(Value::Number(50.0))
        });
        let c1 = rr_col.overlay_at_with_eval(&st_col, &sh_col, 1, |f, _, _| {
            (f == "COLUMN()*50").then_some(Value::Number(100.0))
        });
        assert_eq!(c0.fill, Some([200, 200, 200]));
        assert_eq!(c1.fill, Some([100, 100, 100]));

        // Stress > 100 distinct shift_formula templates (regression for 16-entry cache thrash).
        for i in 0..120u32 {
            let f = format!("A1+$B$1+{}", i);
            assert_eq!(shift_formula(&f, 3, 2), format!("C4+$B$1+{}", i));
        }
    }

    #[test]
    fn dup_canonical_numeric_keys_and_block_formula_cfvo_precompute() {
        // 1. Canonical u64 numeric Dup/Unique keys (-0.0 == +0.0, mixed Number + Text "42" vs "042",
        //    and incremental PageSlice edit update without heap String formatting on numeric pages).
        let mut sh = Sheet::new("DupAndCfvo");
        for r in 0..600u32 {
            let v = match r {
                0 => -0.0,
                1 => 0.0,
                2 => 42.0,
                3 => 123.45,
                4 => 123.45,
                _ => (r as f64) * 10.25,
            };
            sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
        }
        // Mixed column B: Number(42.0), Text("42"), Text("042"), Number(99.5)
        sh.set(0, 1, Cell { value: Value::Number(42.0), formula: None });
        sh.set(1, 1, Cell { value: Value::Text("42".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Text("042".into()), formula: None });
        sh.set(3, 1, Cell { value: Value::Number(99.5), formula: None });

        sh.cf.dxfs.push(Dxf { fill: Some([255, 200, 200]), ..Default::default() });
        sh.cf.dxfs.push(Dxf { fill: Some([200, 255, 200]), ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 599, 0)],
            rules: vec![
                CfRule { kind: CfKind::Dup { unique: false, dxf: 0 }, stop: false, priority: 1 },
                CfRule { kind: CfKind::Dup { unique: true, dxf: 1 }, stop: false, priority: 2 },
            ],
            pivot: false,
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 3, 1)],
            rules: vec![CfRule {
                kind: CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });

        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        assert!(st.dup_counts[&0].is_empty(), "pure numeric column must not allocate text dup keys");
        assert_eq!(st.dup_num_count(0, 0.0), 2);
        assert_eq!(st.dup_num_count(0, -0.0), 2);
        assert_eq!(st.dup_num_count(0, 123.45), 2);
        assert_eq!(st.dup_num_count(0, 42.0), 1);
        // -0.0 and +0.0 are duplicates; 42.0 is unique; 123.45 is duplicate
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([255, 200, 200]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 1, 0, |_, _, _| false).fill, Some([255, 200, 200]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 2, 0, |_, _, _| false).fill, Some([200, 255, 200]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 3, 0, |_, _, _| false).fill, Some([255, 200, 200]));
        // Mixed column B: Number(42.0) and Text("42") match each other; Text("042") and Number(99.5) stay unique
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 0, 1, |_, _, _| false).fill, Some([255, 200, 200]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 1, 1, |_, _, _| false).fill, Some([255, 200, 200]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 2, 1, |_, _, _| false).fill, None);
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 3, 1, |_, _, _| false).fill, None);

        // Incremental edit on page 1 turns 42.0 into a duplicate in column A
        sh.set(300, 0, Cell { value: Value::Number(42.0), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.dup_num_count(0, 42.0), 2);
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 2, 0, |_, _, _| false).fill, Some([255, 200, 200]));

        // 2. Block-level CfvoKind::Formula pre-evaluation evaluates once per rule block across 100 cells
        let mut sh2 = Sheet::new("FormulaCfvoBlock");
        for r in 0..20u32 {
            for c in 0..5u32 {
                sh2.set(r, c, Cell { value: Value::Number((r * 5 + c) as f64), formula: None });
            }
        }
        sh2.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 19, 4)],
            rules: vec![
                CfRule {
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MIN($A$1:$E$20)".into() }, [0, 0, 0]),
                            (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MAX($A$1:$E$20)".into() }, [200, 200, 200]),
                        ],
                    },
                    stop: false,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::Bar {
                        color: [100, 150, 200],
                        neg_color: None,
                        show_value: true,
                        min: Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MIN($A$1:$E$20)".into() },
                        max: Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MAX($A$1:$E$20)*2".into() },
                    },
                    stop: false,
                    priority: 2,
                },
            ],
            pivot: false,
        });
        let mut st2 = CfStats::default();
        let mut pre_evals = 0usize;
        assert!(refresh_stats_with_eval(&sh2, &mut st2, |f, _, _| {
            pre_evals += 1;
            match f {
                "MIN($A$1:$E$20)" => Some(Value::Number(0.0)),
                "MAX($A$1:$E$20)" => Some(Value::Number(100.0)),
                "MAX($A$1:$E$20)*2" => Some(Value::Number(200.0)),
                _ => None,
            }
        }));
        assert_eq!(pre_evals, 4, "4 formula CFVO slots should be evaluated exactly once up front");

        let idx2 = RuleIndex::new(&sh2.cf);
        let mut render_evals = 0usize;
        for r in 0..20u32 {
            let rr = idx2.row(&sh2.cf, r);
            for c in 0..5u32 {
                let ov = rr.overlay_at_with_eval(&st2, &sh2, c, |_f, _, _| {
                    render_evals += 1;
                    Some(Value::Number(999.0))
                });
                let v = (r * 5 + c) as f64;
                let expected_rgb = ((v / 100.0).clamp(0.0, 1.0) * 200.0).round() as u8;
                assert_eq!(ov.fill, Some([expected_rgb, expected_rgb, expected_rgb]));
                let expected_bar = (v / 200.0).clamp(0.0, 1.0) as f32;
                assert!((ov.bar.unwrap().0 - expected_bar).abs() < 1e-5);
            }
        }
        assert_eq!(render_evals, 0, "all 100 visible cells must hit precomputed formula CFVOs");

        // Editing any cell invalidates formula_cfvos_version so stale thresholds are never served
        sh2.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let rr0 = idx2.row(&sh2.cf, 0);
        let mut live_evals = 0usize;
        let _ = rr0.overlay_at_with_eval(&st2, &sh2, 0, |f, _, _| {
            live_evals += 1;
            match f {
                "MIN($A$1:$E$20)" => Some(Value::Number(10.0)),
                "MAX($A$1:$E$20)" => Some(Value::Number(100.0)),
                "MAX($A$1:$E$20)*2" => Some(Value::Number(200.0)),
                _ => None,
            }
        });
        assert_eq!(live_evals, 4, "after sheet mutation, stale formula_cfvos must be bypassed");
    }

    #[test]
    fn formula_cfvo_non_local_and_defined_names_are_not_block_cached() {
        // Non-local, structured, workbook-level, volatile, and defined-name formulas must NOT be block-cached.
        for non_cacheable in [
            "Sheet2!$A$1*0.5",
            "'Summary'!B2+1",
            "SUM(Table1[Amount])",
            "Target*0.5",
            "目标阈值*0.5",
            "SHEET()*10",
            "SHEETS()*10",
            "COLUMN()*50",
            "ROW()*10",
            "RAND()*100",
        ] {
            assert!(
                !cfvo_formula_is_block_cacheable(non_cacheable),
                "expected non-cacheable: {non_cacheable}"
            );
        }
        // Pure same-sheet formulas (incl. scientific notation, whole-column/row ranges, strings containing `!`) remain cacheable.
        for cacheable in [
            "AVERAGE($A$1:$A$100)*0.5",
            "MAX($A:$A)*1e-2",
            "PERCENTILE.INC($A$1:$A$100, 0.9)+1.5E+2",
            "SUM($1:$10)",
            "IF(TRUE,MAX($A$1:$A$10),0)",
            "COUNTIF($A$1:$A$10,\"Sheet2!ok\")*10",
        ] {
            assert!(
                cfvo_formula_is_block_cacheable(cacheable),
                "expected cacheable: {cacheable}"
            );
        }

        // End-to-end: cross-sheet & defined-name CFVO formulas must re-evaluate live via eval_val
        // even when `sh` itself is unchanged, while same-sheet scientific-notation CFVO stays cached.
        let mut sh = Sheet::new("NonLocalCfvo");
        for r in 0..5u32 {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
        }
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![
                CfRule {
                    kind: CfKind::Scale {
                        points: vec![
                            (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=Sheet2!$A$1*0.5".into() }, [0, 0, 0]),
                            (Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=Target*0.5".into() }, [200, 200, 200]),
                        ],
                    },
                    stop: false,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::Bar {
                        color: [100, 150, 200],
                        neg_color: None,
                        show_value: true,
                        min: Cfvo { kind: CfvoKind::Num, val: 0.0, formula: String::new() },
                        max: Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MAX($A$1:$A$5)*2e0".into() },
                    },
                    stop: false,
                    priority: 2,
                },
            ],
            pivot: false,
        });

        let mut st = CfStats::default();
        let mut pre_evals = 0usize;
        assert!(refresh_stats_with_eval(&sh, &mut st, |f, _, _| {
            pre_evals += 1;
            match f {
                "MAX($A$1:$A$5)*2e0" => Some(Value::Number(100.0)),
                _ => Some(Value::Number(50.0)),
            }
        }));
        assert_eq!(pre_evals, 1, "only same-sheet MAX($A$1:$A$5)*2e0 should be block-cached");

        let idx = RuleIndex::new(&sh.cf);
        let rr = idx.row(&sh.cf, 2); // value = 30.0
        let mut live_calls = Vec::new();
        let ov1 = rr.overlay_at_with_eval(&st, &sh, 0, |f, _, _| {
            live_calls.push(f.to_string());
            match f {
                "Sheet2!$A$1*0.5" => Some(Value::Number(0.0)),
                "Target*0.5" => Some(Value::Number(60.0)),
                "MAX($A$1:$A$5)*2e0" => Some(Value::Number(999.0)),
                _ => None,
            }
        });
        // 30 / 60 = 0.5 -> [100, 100, 100]; bar uses cached 100.0 -> 30 / 100 = 0.3
        assert_eq!(ov1.fill, Some([100, 100, 100]));
        assert!((ov1.bar.unwrap().0 - 0.3).abs() < 1e-5);
        assert_eq!(live_calls, vec!["Sheet2!$A$1*0.5", "Target*0.5"]);

        // Simulate external mutation on Sheet2 / Target without mutating `sh`: live_eval reflects immediately!
        live_calls.clear();
        let ov2 = rr.overlay_at_with_eval(&st, &sh, 0, |f, _, _| {
            live_calls.push(f.to_string());
            match f {
                "Sheet2!$A$1*0.5" => Some(Value::Number(0.0)),
                "Target*0.5" => Some(Value::Number(30.0)),
                "MAX($A$1:$A$5)*2e0" => Some(Value::Number(999.0)),
                _ => None,
            }
        });
        assert_eq!(ov2.fill, Some([200, 200, 200]));
        assert!((ov2.bar.unwrap().0 - 0.3).abs() < 1e-5);
        assert_eq!(live_calls, vec!["Sheet2!$A$1*0.5", "Target*0.5"]);
    }

    #[test]
    fn icon_mark_from_set_distinguishes_arrows_gray_and_signs() {
        assert_eq!(IconMark::from_set("3Arrows"), Some((IconStyle::Arrows, 3)));
        assert_eq!(IconMark::from_set("4Arrows"), Some((IconStyle::Arrows, 4)));
        assert_eq!(IconMark::from_set("5Arrows"), Some((IconStyle::Arrows, 5)));
        assert_eq!(IconMark::from_set("3ArrowsGray"), Some((IconStyle::ArrowsGray, 3)));
        assert_eq!(IconMark::from_set("4ArrowsGray"), Some((IconStyle::ArrowsGray, 4)));
        assert_eq!(IconMark::from_set("5ArrowsGray"), Some((IconStyle::ArrowsGray, 5)));
        assert_eq!(IconMark::from_set("3Signs"), Some((IconStyle::Signs, 3)));
        assert_eq!(IconMark::from_set("3Symbols"), Some((IconStyle::Symbols, 3)));
        assert_eq!(IconMark::from_set("3Symbols2"), Some((IconStyle::Symbols, 3)));
        assert_eq!(IconMark::from_set("4TrafficLights"), Some((IconStyle::TrafficLights, 4)));
        assert_eq!(IconMark::from_set("5Boxes"), Some((IconStyle::Boxes, 5)));
    }

    #[test]
    fn dup_case_insensitive_and_whole_column_dynamic_growth() {
        let mut sh = Sheet::new("DupWholeCol");
        sh.cf.dxfs.push(Dxf { fill: Some([255, 199, 206]), ..Default::default() });
        sh.cf.dxfs.push(Dxf { fill: Some([198, 239, 206]), ..Default::default() });
        // Block 0: whole column A (`A:A`), Dup + Unique rules on an initially empty sheet.
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 1_048_575, 0)],
            rules: vec![
                CfRule { kind: CfKind::Dup { unique: false, dxf: 0 }, stop: false, priority: 1 },
                CfRule { kind: CfKind::Dup { unique: true, dxf: 1 }, stop: false, priority: 2 },
            ],
            pivot: false,
        });
        // Block 1: overlapping ranges on column C (`C1:C11` + `C6:C16`) to exercise non-disjoint fallback.
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 2, 10, 2), (5, 2, 15, 2)],
            rules: vec![CfRule {
                kind: CfKind::Dup { unique: false, dxf: 0 },
                stop: false,
                priority: 3,
            }],
            pivot: false,
        });

        // 1) Initially empty sheet: stats initialize cleanly without error.
        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        assert!(st.dup_counts[&0].is_empty());

        // 2) Add unique values on page 0 -> only Unique rule hits.
        sh.set(0, 0, Cell { value: Value::Text("Alice".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("Bob".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("ÉCOLE".into()), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([198, 239, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 1, 0, |_, _, _| false).fill, Some([198, 239, 206]));

        // 3) Type case-differing duplicates far below (page 2, row 500 & 600): incremental PageSlice
        // delta must pick up the new pages and match case-insensitively (ASCII + Unicode).
        sh.set(500, 0, Cell { value: Value::Text("alice".into()), formula: None });
        sh.set(600, 0, Cell { value: Value::Text("école".into()), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.dup_text_count(0, "ALICE"), 2);
        assert_eq!(st.dup_text_count(0, "École"), 2);
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 500, 0, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 2, 0, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 600, 0, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 1, 0, |_, _, _| false).fill, Some([198, 239, 206]));

        // 4) Unpopulated CfStats fallback (`!has_stats`) must match the exact same case-insensitive result.
        let empty_stats = CfStats::default();
        assert_eq!(
            overlay_at(&sh.cf, &empty_stats, &sh, 0, 0, |_, _, _| false).fill,
            Some([255, 199, 206])
        );
        assert_eq!(
            overlay_at(&sh.cf, &empty_stats, &sh, 500, 0, |_, _, _| false).fill,
            Some([255, 199, 206])
        );
        assert_eq!(
            overlay_at(&sh.cf, &empty_stats, &sh, 1, 0, |_, _, _| false).fill,
            Some([198, 239, 206])
        );

        // 5) Overlapping-range block: "Mix" + "mix" match case-insensitively, while "Only" inside the
        // overlap (row 7) is NOT double-counted as a duplicate.
        sh.set(2, 2, Cell { value: Value::Text("Mix".into()), formula: None });
        sh.set(7, 2, Cell { value: Value::Text("Only".into()), formula: None });
        sh.set(12, 2, Cell { value: Value::Text("mix".into()), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 2, 2, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 12, 2, |_, _, _| false).fill, Some([255, 199, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 7, 2, |_, _, _| false).fill, None);

        // 6) Editing row 500 back to a unique value clears duplicate highlight on both row 0 and row 500.
        sh.set(500, 0, Cell { value: Value::Text("Charlie".into()), formula: None });
        assert!(refresh_stats(&sh, &mut st));
        assert_eq!(st.dup_text_count(0, "alice"), 1);
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 0, 0, |_, _, _| false).fill, Some([198, 239, 206]));
        assert_eq!(overlay_at(&sh.cf, &st, &sh, 500, 0, |_, _, _| false).fill, Some([198, 239, 206]));
    }

    #[test]
    fn dup_fallback_gate_skips_unprimed_scan_and_arc_clone_for_render_shares_maps() {
        let mut sh = Sheet::new("DupGate");
        for r in 0..20u32 {
            sh.set(
                r,
                0,
                crate::model::Cell {
                    value: Value::Text(if r % 2 == 0 {
                        "DUP".into()
                    } else {
                        format!("U{r}").into()
                    }),
                    formula: None,
                },
            );
        }
        sh.cf.dxfs.push(Dxf { fill: Some([255, 200, 200]), ..Default::default() });
        let dxf = 0usize;
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 19, 0)],
            rules: vec![CfRule { priority: 1, stop: false, kind: CfKind::Dup { unique: false, dxf } }],
            pivot: false,
        });
        let idx = RuleIndex::new(&sh.cf);
        let rr = idx.row(&sh.cf, 0);
        let empty_stats = CfStats::default();
        // 缺失统计且关闭暴力回退时，不得扫描整表，直接返回空叠加
        let gated = rr.overlay_at_with_eval_gated(&empty_stats, &sh, 0, |_, _, _| None, false);
        assert!(gated.is_empty(), "allow_dup_fallback=false must skip brute-force Dup scan");
        // 允许回退时仍按既有行为命中
        let fallback = rr.overlay_at_with_eval_gated(&empty_stats, &sh, 0, |_, _, _| None, true);
        assert_eq!(fallback.fill, Some([255, 200, 200]));
        // 统计就绪后即便 allow_dup_fallback=false 也能 O(1) 命中，且 clone_for_render 以 Arc::ptr_eq 共享
        let mut st = CfStats::default();
        assert!(refresh_stats(&sh, &mut st));
        st.bump_visual_rev();
        let snap = st.clone_for_render();
        assert_eq!(snap.visual_rev(), st.visual_rev());
        assert!(std::sync::Arc::ptr_eq(&st.dup_counts[&0], &snap.dup_counts[&0]));
        assert!(st.visual_eq(&snap));
        let ready = rr.overlay_at_with_eval_gated(&snap, &sh, 0, |_, _, _| None, false);
        assert_eq!(ready.fill, Some([255, 200, 200]));
    }

    #[test]
    fn refresh_stats_with_eval_opts_force_updates_formula_cfvos_without_sheet_mutation() {
        let mut sh = Sheet::new("ForceCfvo");
        for r in 0..5u32 {
            sh.set(r, 0, crate::model::Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
        }
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Bar {
                    color: [80, 140, 220],
                    neg_color: None,
                    min: Cfvo { kind: CfvoKind::Num, val: 0.0, formula: String::new() },
                    max: Cfvo { kind: CfvoKind::Formula, val: 0.0, formula: "=MAX($A$1:$A$5)*2".into() },
                    show_value: true,
                },
            }],
            pivot: false,
        });
        let mut st = CfStats::default();
        assert!(refresh_stats_with_eval_opts(&sh, &mut st, |_, _, _| Some(Value::Number(100.0)), false));
        let mut called = 0usize;
        assert!(!refresh_stats_with_eval_opts(&sh, &mut st, |_, _, _| { called += 1; Some(Value::Number(200.0)) }, false));
        assert_eq!(called, 0);
        assert!(refresh_stats_with_eval_opts(&sh, &mut st, |_, _, _| { called += 1; Some(Value::Number(200.0)) }, true));
        assert_eq!(called, 1);
        let idx = RuleIndex::new(&sh.cf);
        let ov = idx.row(&sh.cf, 4).overlay_at_with_eval(&st, &sh, 0, |_, _, _| panic!("must hit refreshed formula_cfvos cache"));
        assert!((ov.bar.unwrap().0 - 0.25).abs() < 1e-5, "50 / 200 = 0.25");
    }

    #[test]
    fn shift_formula_preserves_utf8_identifiers_and_quoted_sheet_names() {
        assert_eq!(
            shift_formula("INDIRECT(\"_LD1_2_\"&A2)", 3, 0),
            "INDIRECT(\"_LD1_2_\"&A5)"
        );
        assert_eq!(
            shift_formula("北京A1+A1区+B2", 2, 1),
            "北京A1+A1区+C4"
        );
        assert_eq!(
            shift_formula("'联动表A1'!$B$2+A2", 4, 0),
            "'联动表A1'!$B$2+A6"
        );
    }

    #[test]
    fn cfvo_formula_subtotal_aggregate_getpivotdata_are_not_block_cached_across_manual_row_hide() {
        assert!(!cfvo_formula_is_block_cacheable("SUBTOTAL(109, A1:A5)"));
        assert!(!cfvo_formula_is_block_cacheable("AGGREGATE(9, 5, A1:A5)"));
        assert!(!cfvo_formula_is_block_cacheable(
            r#"GETPIVOTDATA("Sales", $E$1, "Region", "North")"#
        ));
        assert!(!cfvo_formula_is_block_cacheable("_xlfn.SUBTOTAL(109, A1:A5)"));
        // Plain single-sheet range formula remains cacheable.
        assert!(cfvo_formula_is_block_cacheable("SUM(A1:A5)"));

        let mut wb = crate::Workbook::new_blank();
        for r in 0..5u32 {
            wb.sheets[0].set(
                r,
                0,
                crate::model::Cell {
                    value: Value::Number((r + 1) as f64 * 10.0), // 10, 20, 30, 40, 50 (sum=150)
                    formula: None,
                },
            );
        }
        let max_cfvo = Cfvo {
            kind: CfvoKind::Formula,
            val: 0.0,
            formula: "=SUBTOTAL(109, A1:A5)".into(),
        };
        wb.sheets[0].cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 4, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Bar {
                    color: [80, 140, 220],
                    neg_color: None,
                    min: Cfvo {
                        kind: CfvoKind::Num,
                        val: 0.0,
                        formula: String::new(),
                    },
                    max: max_cfvo.clone(),
                    show_value: true,
                },
            }],
            pivot: false,
        });

        let eval_cfvo = |wb: &crate::Workbook, f: &str| -> Option<Value> {
            let node = crate::formula::parse(f).ok()?;
            let mut calc = crate::formula::Calc::new(wb);
            match calc.eval_node(&node, 0) {
                crate::formula::FValue::Number(n) => Some(Value::Number(n)),
                _ => None,
            }
        };

        let mut stats = CfStats::default();
        assert!(refresh_stats_with_eval(
            &wb.sheets[0],
            &mut stats,
            |f, _, _| eval_cfvo(&wb, f),
        ));
        assert!(
            stats.formula_cfvos.is_empty(),
            "SUBTOTAL CFVO formula must NOT be cached in stats.formula_cfvos"
        );
        let initial = resolve_cfvo_with_eval(
            &max_cfvo,
            0,
            0,
            1,
            10.0,
            50.0,
            &[10.0, 20.0, 30.0, 40.0, 50.0],
            &stats,
            &wb.sheets[0],
            &mut |f, _, _| eval_cfvo(&wb, f),
        );
        assert_eq!(initial, 150.0);

        // Manually hide row 5 (0-based row 4, value 50) WITHOUT bumping sheet.cell_version().
        let ver_before = wb.sheets[0].cell_version().clone();
        wb.sheets[0].hidden_rows_user.insert(4);
        assert_eq!(
            wb.sheets[0].cell_version(),
            &ver_before,
            "manual row hide does not bump cell_version()"
        );

        let after_hide = resolve_cfvo_with_eval(
            &max_cfvo,
            0,
            0,
            1,
            10.0,
            50.0,
            &[10.0, 20.0, 30.0, 40.0, 50.0],
            &stats,
            &wb.sheets[0],
            &mut |f, _, _| eval_cfvo(&wb, f),
        );
        assert_eq!(
            after_hide, 100.0,
            "SUBTOTAL(109, A1:A5) must return 100 after manual row hide, not stale 150"
        );

        // Also verify rendered DataBar overlay reflects 40/100 = 0.40 on A4 (row 3).
        let idx = RuleIndex::new(&wb.sheets[0].cf);
        let ov = idx.row(&wb.sheets[0].cf, 3).overlay_at_with_eval(
            &stats,
            &wb.sheets[0],
            0,
            |f, _, _| eval_cfvo(&wb, f),
        );
        assert!((ov.bar.unwrap().0 - 0.4).abs() < 1e-5, "40 / 100 = 0.40, got {:?}", ov.bar);
    }

    #[test]
    fn m9_time_period_supports_date1904_including_serial_zero_and_week_month_boundaries() {
        use crate::model::DateSystem;

        // 1904-01-01 is serial 0 (Friday) in D1904; 1904-01-02 is serial 1 (Saturday); 1904-01-03 is serial 2 (Sunday).
        assert!(TimePeriod::Today.matches_serial_in(0.0, 0, DateSystem::D1904));
        assert!(!TimePeriod::Today.matches_serial_in(0.0, 0, DateSystem::D1900));
        assert!(TimePeriod::Yesterday.matches_serial_in(0.0, 1, DateSystem::D1904));
        assert!(TimePeriod::ThisWeek.matches_serial_in(0.0, 1, DateSystem::D1904));
        assert!(
            !TimePeriod::ThisWeek.matches_serial_in(0.0, 2, DateSystem::D1904),
            "1904-01-03 is Sunday (next week), so Friday serial 0 must be LastWeek, not ThisWeek"
        );
        assert!(TimePeriod::LastWeek.matches_serial_in(0.0, 2, DateSystem::D1904));

        // 2023-01-01 (Sunday) is 44927 in D1900 and 43465 (44927 - 1462) in D1904.
        let sun_2023_01_01 = 43465i64;
        assert!(TimePeriod::ThisWeek.matches_serial_in(43465.0, sun_2023_01_01, DateSystem::D1904));
        assert!(TimePeriod::ThisWeek.matches_serial_in(43471.0, sun_2023_01_01, DateSystem::D1904));
        assert!(!TimePeriod::ThisWeek.matches_serial_in(43464.0, sun_2023_01_01, DateSystem::D1904));
        assert!(TimePeriod::LastWeek.matches_serial_in(43464.0, sun_2023_01_01, DateSystem::D1904));
        assert!(TimePeriod::NextWeek.matches_serial_in(43472.0, sun_2023_01_01, DateSystem::D1904));
        // Month boundaries: 2023-01-01 (43465), 2022-12-31 (43464), 2023-02-01 (43496).
        assert!(TimePeriod::ThisMonth.matches_serial_in(43495.0, sun_2023_01_01, DateSystem::D1904));
        assert!(!TimePeriod::ThisMonth.matches_serial_in(43496.0, sun_2023_01_01, DateSystem::D1904));
        assert!(TimePeriod::LastMonth.matches_serial_in(43464.0, sun_2023_01_01, DateSystem::D1904));
        assert!(TimePeriod::NextMonth.matches_serial_in(43496.0, sun_2023_01_01, DateSystem::D1904));

        // End-to-end overlay_at_with_eval_on_day_in with TimePeriod::Today on serial 0.0 (1904-01-01).
        let mut sh = Sheet::new("D1904Cf");
        sh.set(0, 0, crate::model::Cell { value: Value::Number(0.0), formula: None });
        sh.cf.dxfs.push(Dxf { fill: Some([10, 20, 30]), ..Default::default() });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::TimePeriod {
                    period: TimePeriod::Today,
                    dxf: 0,
                },
            }],
            pivot: false,
        });
        let st = CfStats::default();
        let ov_1904 = overlay_at_with_eval_on_day_in(
            &sh.cf,
            &st,
            &sh,
            0,
            0,
            |_, _, _| None,
            0,
            DateSystem::D1904,
        );
        assert_eq!(ov_1904.fill, Some([10, 20, 30]));
        let ov_1900 = overlay_at_with_eval_on_day_in(
            &sh.cf,
            &st,
            &sh,
            0,
            0,
            |_, _, _| None,
            0,
            DateSystem::D1900,
        );
        assert!(ov_1900.fill.is_none());
    }

    #[test]
    fn refresh_stats_cancellable_preserves_prior_stats_on_cancel_and_completes_when_uncancelled() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut sheet = Sheet::new("CancelCf");
        for r in 0..600u32 {
            sheet.set(
                r,
                0,
                crate::model::Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
            sheet.set(
                r,
                1,
                crate::model::Cell {
                    value: Value::Text(format!("tag-{}", r % 10).into()),
                    formula: None,
                },
            );
        }
        sheet.cf.dxfs.push(Dxf {
            fill: Some([255, 200, 200]),
            ..Default::default()
        });
        sheet.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 599, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Bar {
                    color: [99, 142, 198],
                    neg_color: None,
                    min: Cfvo {
                        kind: CfvoKind::Formula,
                        val: 0.0,
                        formula: "=SUM(A1:A2)".into(),
                    },
                    max: Cfvo::max(),
                    show_value: true,
                },
            }],
            pivot: false,
        });
        sheet.cf.blocks.push(CfBlock {
            ranges: vec![(0, 1, 599, 1)],
            rules: vec![CfRule {
                priority: 2,
                stop: false,
                kind: CfKind::Dup {
                    unique: false,
                    dxf: 0,
                },
            }],
            pivot: false,
        });

        let cancel = AtomicBool::new(false);
        let mut stats = CfStats::default();
        let initial = refresh_stats_with_eval_opts_cancellable(
            &sheet,
            &mut stats,
            |_, _, _| Some(Value::Number(3.0)),
            false,
            &cancel,
        );
        assert_eq!(initial, Some(true));
        let baseline = stats.clone_for_render();
        assert_eq!(baseline.ranges.get(&0), Some(&(1.0, 600.0)));
        assert_eq!(baseline.dup_text_count(1, "tag-0"), 60);
        assert_eq!(
            baseline.formula_cfvos.get(&(0, 0, 0)).map(|(_, v)| *v),
            Some(Some(3.0))
        );

        // Mutate both blocks and cancel before scanning: stats must stay bit-for-bit intact.
        sheet.set(
            599,
            0,
            crate::model::Cell {
                value: Value::Number(999.0),
                formula: None,
            },
        );
        sheet.set(
            599,
            1,
            crate::model::Cell {
                value: Value::Text("unique-tail".into()),
                formula: None,
            },
        );
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(refresh_stats_cancellable(&sheet, &mut stats, &cancel), None);
        assert!(
            stats.visual_eq(&baseline),
            "pre-cancelled refresh must not mutate prior CfStats"
        );

        // Cancel halfway through formula CFVO evaluation after numeric/dup scans planned:
        // neither numeric ranges, dup counts, nor formula_cfvos may be partially overwritten.
        cancel.store(false, Ordering::Relaxed);
        let mid_cancel = refresh_stats_with_eval_opts_cancellable(
            &sheet,
            &mut stats,
            |_, _, _| {
                cancel.store(true, Ordering::Relaxed);
                Some(Value::Number(999.0))
            },
            true,
            &cancel,
        );
        assert_eq!(mid_cancel, None);
        assert!(
            stats.visual_eq(&baseline),
            "mid-eval cancelled refresh must leave prior ranges, dups, and formula_cfvos intact"
        );

        // Subsequent uncancelled refresh must observe the mutated version and produce exact results.
        cancel.store(false, Ordering::Relaxed);
        let resumed = refresh_stats_with_eval_opts_cancellable(
            &sheet,
            &mut stats,
            |_, _, _| Some(Value::Number(5.0)),
            false,
            &cancel,
        );
        assert_eq!(resumed, Some(true));
        assert_eq!(stats.ranges.get(&0), Some(&(1.0, 999.0)));
        assert_eq!(stats.dup_text_count(1, "unique-tail"), 1);
        assert_eq!(stats.dup_text_count(1, "tag-9"), 59);
        assert_eq!(
            stats.formula_cfvos.get(&(0, 0, 0)).map(|(_, v)| *v),
            Some(Some(5.0))
        );
    }
}

#[cfg(test)]
#[test]
fn compute_then_refresh_rechecks_averages_counts_and_overlay() {
    use crate::{Cell, Sheet, Value};
    let n = |v: f64| Cell {
        value: Value::Number(v),
        formula: None,
    };
    for full in [false, true] {
        let mut s = Sheet::new("S");
        s.cf.dxfs.push(Dxf {
            fill: Some([180, 40, 90]),
            ..Default::default()
        });
        s.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 1, 0)],
            pivot: false,
            rules: vec![
                CfRule {
                    kind: CfKind::Dup {
                        unique: false,
                        dxf: 0,
                    },
                    priority: 1,
                    stop: false,
                },
                CfRule {
                    kind: CfKind::Avg {
                        above: true,
                        dxf: 0,
                    },
                    priority: 2,
                    stop: false,
                },
            ],
        });
        s.set(0, 0, n(1.));
        s.set(1, 0, n(1.));
        let mut st = CfStats::default();
        if full {
            compute_stats(&s.cf, &s, &mut st);
        } else {
            refresh_stats(&s, &mut st);
        }
        let fill =
            |s: &Sheet, stats: &CfStats| overlay_at(&s.cf, stats, s, 0, 0, |_, _, _| false).fill;
        assert_eq!(st.dup_num_count(0, 1.), 2);
        assert_eq!(fill(&s, &st), Some([180, 40, 90]));
        for amount in [5., 1., 9.] {
            s.set(1, 0, n(amount));
            assert!(refresh_stats(&s, &mut st));
            let mut fresh = CfStats::default();
            compute_stats(&s.cf, &s, &mut fresh);
            assert_eq!(st.ranges.get(&0), Some(&(1., amount)), "{full}");
            assert_eq!(st.averages.get(&0).copied(), Some((amount + 1.) / 2.));
            assert_eq!(st.dup_num_count(0, 1.), if amount == 1. { 2 } else { 1 });
            assert_eq!(
                fill(&s, &st),
                if amount == 1. {
                    Some([180, 40, 90])
                } else {
                    None
                }
            );
            assert!(fresh.visual_eq(&st));
            assert!(!refresh_stats(&s, &mut st), "re-reading the same page is free");
            assert!(!st.slice_cache.is_empty() && !st.dup_slice_cache.is_empty());
        }
    }
}
